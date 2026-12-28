//! Posting to the company's ledger, and connecting one. The token is
//! sealed with PAYVY_SECRETS_KEY and never appears in a result, an event
//! or a log. A VisiBooks connection is built from its row (origin, entity,
//! unsealed key) at post time, per company; other providers use whatever
//! [`payvy_ledger::Ledger`] the server was given (tests pass a fake).

use payvy_domain::bills::State;
use payvy_ledger::{
    self, Books, DraftLine, LedgerError, LinkStatus, LinkView, Plan, PostedOutcome, PrepareError,
    Provider,
};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use super::{CommandError, Cx};
use payvy_store::{self as store};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BillId {
    bill_id: Uuid,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PaymentId {
    payment_id: Uuid,
}

pub async fn post_bill(cx: &mut Cx<'_>, input: BillId) -> Result<Value, CommandError> {
    // A re-post after a void, in payment mode, belongs on the payment
    // date like the original post — not back on the invoice date.
    let connection = connection_read(cx).await;
    let post_date = match &connection {
        Ok(c) if c.post_when == "payment" => store::get_bill_read(&mut cx.tx, input.bill_id)
            .await
            .ok()
            .flatten()
            .and_then(|b| b.paid_on),
        _ => None,
    };
    post_bill_at(cx, input.bill_id, post_date).await
}

async fn post_bill_at(
    cx: &mut Cx<'_>,
    bill_id: Uuid,
    post_date: Option<chrono::NaiveDate>,
) -> Result<Value, CommandError> {
    store::lock_ledger_postings(&mut cx.tx, bill_id).await?;
    let input = BillId { bill_id };
    let connection = connection_read(cx).await?;
    let adapter = adapter_for(cx, &connection).await?;
    let bill = store::get_bill_read(&mut cx.tx, input.bill_id)
        .await?
        .ok_or(CommandError::NotFound("bill"))?;
    if matches!(bill.state, State::Rejected | State::Void) {
        return Err(CommandError::Invalid(
            "a rejected or void bill is not posted to the ledger".into(),
        ));
    }
    let vendor = vendor_external(
        store::ledger_link_read(&mut cx.tx, connection.id, "vendor", bill.vendor_id).await?,
    );
    let records = store::ledger_records(&mut cx.tx, connection.id).await?;
    let books = books_for(&connection, &records, &vendor);
    let lines = store::bill_lines(&mut cx.tx, bill.id).await?;
    // The service period the bill covers, from the first allocated PO
    // that names one.
    let mut service_period = None;
    let mut site_ids = Vec::new();
    for a in store::purchase_orders::allocations_for_bill(&mut cx.tx, bill.id).await? {
        let po = store::purchase_orders::get_po(&mut cx.tx, a.po_id).await?;
        site_ids.push(po.as_ref().and_then(|p| p.site_id));
        if service_period.is_none() {
            service_period = po.and_then(|p| p.period_start.zip(p.period_end));
        }
    }
    let site = payvy_domain::sites::bill_site(site_ids);
    let site_segment_ids = match site {
        Some(id) => store::sites::get(&mut cx.tx, id)
            .await?
            .filter(|s| s.ledger_connection_id == Some(connection.id))
            .map(|s| s.ledger_segment_ids)
            .unwrap_or_default(),
        None => Vec::new(),
    };
    let adjustment =
        store::ledger_link_read(&mut cx.tx, connection.id, "credit_adjustment", bill.id).await?;
    // A second settlement changes the date of its own postings. The invoice
    // in these books retains the issue date of its original posting.
    let post_date = if adjustment.is_some() {
        store::original_bill_post_date(&mut cx.tx, connection.id, bill.id)
            .await?
            .unwrap_or(post_date)
    } else {
        post_date
    };
    let draft = payvy_ledger::BillDraft {
        site_segment_ids,
        bill_id: bill.id,
        service_period,
        post_date,
        vendor_external_id: vendor,
        invoice_number: bill.invoice_number.clone(),
        invoice_date: bill.invoice_date,
        due_date: bill.due_date,
        memo: bill.memo.unwrap_or_default(),
        amount_cents: bill.amount_cents,
        currency: bill.currency.clone(),
        lines: lines
            .into_iter()
            .map(|line| DraftLine {
                account_id: line.account.unwrap_or_default(),
                amount_cents: line.amount_cents,
                memo: line.description,
                department_id: None,
                class_id: None,
                location_id: None,
            })
            .collect(),
    };
    let existing = store::ledger_link_read(&mut cx.tx, connection.id, "bill", bill.id).await?;
    let view = existing.as_ref().map(view_of).transpose()?;
    let key = payvy_ledger::bill_key(bill.id);
    if cx.preview {
        return plan_value(payvy_ledger::plan_bill(&books, &draft, view.as_ref()));
    }
    let submitted = {
        let ledger = adapter.get();
        payvy_ledger::submit_bill(ledger, &books, &draft, view.as_ref()).await
    };
    let outcome = match submitted {
        Ok(outcome) => outcome,
        Err(error) => return record_failure(cx, connection.id, "bill", bill.id, &key, error).await,
    };
    // Point the ledger's bill at its document in Payvy. Idempotent and
    // not part of the post's hash; a failure is said, never hidden. It
    // runs before the link row is written, so no row lock is held
    // across this call.
    let document_link = if outcome.replay {
        "replay"
    } else if !adapter.get().capabilities().supports_document_link {
        "skipped"
    } else {
        match cx.auth() {
            Some(auth) => {
                let url = format!(
                    "{}/bills/{}",
                    auth.public_url.trim_end_matches('/'),
                    bill.id
                );
                match adapter
                    .get()
                    .set_document_link(&outcome.posted.external_key, &url)
                    .await
                {
                    Ok(()) => "set",
                    Err(e) => {
                        tracing::warn!(bill = %bill.id, "ledger document link failed: {e}");
                        "failed"
                    }
                }
            }
            None => "skipped",
        }
    };
    let file_attachment = if !adapter.get().capabilities().supports_file_attachment {
        "skipped"
    } else if store::get_ledger_file(&mut cx.tx, connection.id, bill.id)
        .await?
        .is_some()
    {
        "replay"
    } else if let Ok(storage) = cx.storage() {
        let docs = store::bill_documents(&mut cx.tx, bill.id).await?;
        if let Some(doc) = docs.first() {
            const MAX_ATTACH_BYTES: usize = 20 * 1024 * 1024;
            match storage.get_capped(&doc.storage_key, MAX_ATTACH_BYTES).await {
                Ok(bytes) => match adapter
                    .get()
                    .attach_file(&outcome.posted.external_id, &doc.filename, &bytes)
                    .await
                {
                    Ok(external_file_id) => {
                        store::put_ledger_file(
                            &mut cx.tx,
                            cx.org,
                            connection.id,
                            bill.id,
                            &external_file_id,
                            &doc.filename,
                        )
                        .await?;
                        "attached"
                    }
                    Err(e) => {
                        tracing::warn!(bill = %bill.id, "ledger file attachment failed: {e}");
                        "failed"
                    }
                },
                Err(e) => {
                    tracing::warn!(bill = %bill.id, "ledger attachment storage read failed: {e}");
                    "failed"
                }
            }
        } else {
            "skipped"
        }
    } else {
        "skipped"
    };
    if !outcome.replay {
        store::put_ledger_link(
            &mut cx.tx,
            cx.org,
            &store::PutLedgerLink {
                connection_id: connection.id,
                entity: "bill",
                payvy_id: bill.id,
                external_id: Some(&outcome.posted.external_id),
                external_key: &outcome.posted.external_key,
                status: "posted",
                error_code: None,
                error_detail: None,
                request_hash: Some(&outcome.hash),
                posted_at: Some(cx.now),
            },
        )
        .await?;
    }
    cx.emit(
        "ledger.bill_posted",
        bill.id,
        json!({
            "bill_id": bill.id,
            "external_id": outcome.posted.external_id,
            "external_key": outcome.posted.external_key,
            "replay": outcome.replay,
            "document_link": document_link,
            "file_attachment": file_attachment,
            "ledger_connection_id": connection.id,
            "post_date": post_date,
        }),
    )
    .await?;
    let mut out = posted_json(&outcome);
    out["document_link"] = json!(document_link);
    out["file_attachment"] = json!(file_attachment);
    if bill.state == State::Paid
        && !unsupported_adjustment(adjustment.as_ref())
        && !store::credits::live_application_ids(&mut cx.tx, bill.id)
            .await?
            .is_empty()
    {
        enqueue(cx, "post_credit_adjustment", Some(bill.id), None, json!({})).await?;
    }
    Ok(out)
}

fn adjustment_key(bill: Uuid, settlement: i64) -> String {
    format!("payvy:bill-credit:{bill}:{settlement}")
}

fn unsupported_adjustment(link: Option<&store::LedgerLink>) -> bool {
    link.is_some_and(|l| {
        l.status == "error"
            && l.error_code.as_deref() == Some(payvy_ledger::Code::Unsupported.as_str())
    })
}

/// Post only the applied memo amounts. Disputes stay outstanding in the ledger.
async fn post_credit_adjustment(
    cx: &mut Cx<'_>,
    bill_id: Uuid,
) -> Result<JobOutcome, CommandError> {
    store::lock_ledger_postings(&mut cx.tx, bill_id).await?;
    let Some(paid) = store::credits::paid_applications(&mut cx.tx, bill_id).await? else {
        return Ok(JobOutcome::Done);
    };
    if paid.credits.is_empty() {
        return Ok(JobOutcome::Done);
    }
    let connection = connection_read(cx).await?;
    let bill_link = store::ledger_link_read(&mut cx.tx, connection.id, "bill", bill_id).await?;
    let Some(external) = bill_link
        .filter(|link| link.status == "posted")
        .and_then(|link| link.external_id)
    else {
        // The bill was voided or the company changed books. A fresh bill
        // post on the new connection will queue its own adjustment.
        return Ok(JobOutcome::Done);
    };
    let body = payvy_ledger::CreditAdjustment {
        external_key: adjustment_key(bill_id, paid.settlement),
        bill_external_id: external,
        paid_on: paid.paid_on,
        credits: paid
            .credits
            .into_iter()
            .map(|c| payvy_ledger::CreditLine {
                credit_id: c.credit_id,
                credit_number: c.credit_number,
                amount_cents: c.amount_cents,
            })
            .collect(),
    };
    let existing =
        store::ledger_link_read(&mut cx.tx, connection.id, "credit_adjustment", bill_id).await?;
    if unsupported_adjustment(existing.as_ref()) {
        return Ok(JobOutcome::Done);
    }
    if existing
        .as_ref()
        .is_some_and(|link| link.status == "posted" && link.external_key != body.external_key)
    {
        // The return job owns the old receipt, even if the bill has already been paid again.
        return Ok(JobOutcome::Defer);
    }
    let view = existing
        .as_ref()
        .filter(|link| link.external_key == body.external_key)
        .map(view_of)
        .transpose()?;
    // Enforce currency equality and closing date locally before any outbound write
    // when this is not a replay of an already-posted adjustment.
    let is_replay = view.as_ref().is_some_and(|v| {
        v.status == LinkStatus::Posted
            && v.request_hash.as_deref() == Some(payvy_ledger::body_hash(&body).as_str())
    });
    if !is_replay && let Some(bill) = store::get_bill_read(&mut cx.tx, bill_id).await? {
        if bill.currency != connection.currency {
            let err = LedgerError::new(
                payvy_ledger::Code::Currency,
                format!(
                    "this bill is in {} and the books are in {}; Payvy does not convert currencies",
                    bill.currency, connection.currency
                ),
            );
            return record_failure(
                cx,
                connection.id,
                "credit_adjustment",
                bill_id,
                &body.external_key,
                PrepareError::Ledger(err),
            )
            .await;
        }
        let vendor = vendor_external(
            store::ledger_link_read(&mut cx.tx, connection.id, "vendor", bill.vendor_id).await?,
        );
        let records = store::ledger_records(&mut cx.tx, connection.id).await?;
        let books = books_for(&connection, &records, &vendor);
        if payvy_ledger::is_period_closed(&books, body.paid_on) {
            let err = LedgerError::new(
                payvy_ledger::Code::PeriodClosed,
                format!(
                    "the credit adjustment date {} is in a closed accounting period",
                    body.paid_on
                ),
            );
            return record_failure(
                cx,
                connection.id,
                "credit_adjustment",
                bill_id,
                &body.external_key,
                PrepareError::Ledger(err),
            )
            .await;
        }
    }
    let adapter = adapter_for(cx, &connection).await?;
    let outcome =
        match payvy_ledger::submit_credit_adjustment(adapter.get(), &body, view.as_ref()).await {
            Ok(outcome) => outcome,
            Err(error) if error.code == payvy_ledger::Code::Unsupported => {
                record_ledger_error(
                    cx,
                    connection.id,
                    "credit_adjustment",
                    bill_id,
                    &body.external_key,
                    &error,
                )
                .await?;
                return Ok(JobOutcome::Done);
            }
            Err(error) => {
                return record_failure(
                    cx,
                    connection.id,
                    "credit_adjustment",
                    bill_id,
                    &body.external_key,
                    PrepareError::Ledger(error),
                )
                .await;
            }
        };
    if !outcome.replay {
        store::put_ledger_link(
            &mut cx.tx,
            cx.org,
            &store::PutLedgerLink {
                connection_id: connection.id,
                entity: "credit_adjustment",
                payvy_id: bill_id,
                external_id: Some(&outcome.posted.external_id),
                external_key: &body.external_key,
                status: "posted",
                error_code: None,
                error_detail: None,
                request_hash: Some(&outcome.hash),
                posted_at: Some(cx.now),
            },
        )
        .await?;
        cx.emit("ledger.credit_adjustment_posted", bill_id,
            json!({"bill_id":bill_id, "credits":body.credits,"external_id":outcome.posted.external_id})).await?;
    }
    Ok(JobOutcome::Done)
}

pub async fn post_payment(cx: &mut Cx<'_>, input: PaymentId) -> Result<Value, CommandError> {
    let connection = connection_read(cx).await?;
    let adapter = adapter_for(cx, &connection).await?;
    let payment = store::get_payment(&mut cx.tx, input.payment_id)
        .await?
        .ok_or(CommandError::NotFound("payment"))?;
    if payment.status != "sent" {
        return Err(CommandError::Invalid(
            "only a sent payment is posted to the ledger".into(),
        ));
    }
    let bill = store::get_bill_read(&mut cx.tx, payment.bill_id)
        .await?
        .ok_or(CommandError::NotFound("bill"))?;
    let vendor = vendor_external(
        store::ledger_link_read(&mut cx.tx, connection.id, "vendor", bill.vendor_id).await?,
    );
    let records = store::ledger_records(&mut cx.tx, connection.id).await?;
    let books = books_for(&connection, &records, &vendor);
    let bill_link = store::ledger_link_read(&mut cx.tx, connection.id, "bill", bill.id).await?;
    let bill_external_id = bill_link
        .filter(|link| link.status == "posted")
        .and_then(|link| link.external_id)
        .unwrap_or_default();
    let draft = payvy_ledger::PaymentDraft {
        payment_id: payment.id,
        amount_cents: payment.amount_cents,
        currency: bill.currency.clone(),
        tran_date: cx.date_of(payment.updated_at),
        // The poller can fill transaction_id after this post. It stays out of
        // the memo so a later post is still the same payment.
        memo: payment.method.clone(),
        bank_account_id: mapped_account(&connection.bank_account_map, payment.connection_id),
        bill_external_id,
        vendor_external_id: vendor,
    };
    let existing =
        store::ledger_link_read(&mut cx.tx, connection.id, "payment", payment.id).await?;
    let view = existing.as_ref().map(view_of).transpose()?;
    let key = payvy_ledger::payment_key(payment.id);
    if cx.preview {
        return plan_value(payvy_ledger::plan_payment(&books, &draft, view.as_ref()));
    }
    let submitted = {
        let ledger = adapter.get();
        payvy_ledger::submit_payment(ledger, &books, &draft, view.as_ref()).await
    };
    let outcome = match submitted {
        Ok(outcome) => outcome,
        Err(error) => {
            return record_failure(cx, connection.id, "payment", payment.id, &key, error).await;
        }
    };
    if !outcome.replay {
        store::put_ledger_link(
            &mut cx.tx,
            cx.org,
            &store::PutLedgerLink {
                connection_id: connection.id,
                entity: "payment",
                payvy_id: payment.id,
                external_id: Some(&outcome.posted.external_id),
                external_key: &outcome.posted.external_key,
                status: "posted",
                error_code: None,
                error_detail: None,
                request_hash: Some(&outcome.hash),
                posted_at: Some(cx.now),
            },
        )
        .await?;
    }
    cx.emit(
        "ledger.payment_posted",
        payment.id,
        json!({
            "payment_id": payment.id,
            "bill_id": payment.bill_id,
            "external_id": outcome.posted.external_id,
            "external_key": outcome.posted.external_key,
            "replay": outcome.replay,
        }),
    )
    .await?;
    Ok(posted_json(&outcome))
}

pub async fn void(cx: &mut Cx<'_>, input: BillId) -> Result<Value, CommandError> {
    store::lock_ledger_postings(&mut cx.tx, input.bill_id).await?;
    let connection = connection_read(cx).await?;
    let adapter = adapter_for(cx, &connection).await?;
    let bill = store::get_bill_read(&mut cx.tx, input.bill_id)
        .await?
        .ok_or(CommandError::NotFound("bill"))?;
    let bill_link = store::ledger_link_read(&mut cx.tx, connection.id, "bill", bill.id).await?;
    let bill_view = bill_link.as_ref().map(view_of).transpose()?;
    let payments = store::bill_payments(&mut cx.tx, bill.id).await?;
    // Include every still-posted payment: bank payments (oldest first),
    // outside `bill.mark_paid` legs (keyed by `bill.id`), and credited outside
    // card settlements.
    let mut payment_candidates: Vec<Uuid> = payments.iter().rev().map(|p| p.id).collect();
    if !payment_candidates.contains(&bill.id) {
        payment_candidates.push(bill.id);
    }
    if let Some(settled) = store::credit_settlement(&mut cx.tx, bill.id).await?
        && !payment_candidates.contains(&settled.payment_id)
    {
        payment_candidates.push(settled.payment_id);
    }
    let mut posted_payments: Vec<(Uuid, String)> = Vec::new();
    for payment_id in payment_candidates {
        let Some(link) =
            store::ledger_link_read(&mut cx.tx, connection.id, "payment", payment_id).await?
        else {
            continue;
        };
        if link.status != "posted" {
            continue;
        }
        let external = link
            .external_id
            .filter(|id| !id.is_empty())
            .ok_or_else(|| CommandError::Ledger {
                code: "conflict",
                detail: "the posted payment has no ledger id".into(),
            })?;
        posted_payments.push((payment_id, external));
    }
    match bill_view.as_ref().map(|link| link.status) {
        Some(LinkStatus::Voided) => Err(CommandError::Ledger {
            code: "conflict",
            detail: "This was voided in the ledger and is not posted again".into(),
        }),
        Some(LinkStatus::Posted) => {
            let bill_external = bill_view
                .as_ref()
                .and_then(|link| link.external_id.clone())
                .filter(|id| !id.is_empty())
                .ok_or_else(|| CommandError::Ledger {
                    code: "conflict",
                    detail: "the posted bill has no ledger id".into(),
                })?;
            if cx.preview {
                return Ok(json!({
                    "status": "ready",
                    "external_key": payvy_ledger::bill_key(bill.id),
                    "payments_to_void": posted_payments.len(),
                }));
            }
            let payment_ids: Vec<&str> =
                posted_payments.iter().map(|(_, id)| id.as_str()).collect();
            // Providers whose capabilities declare `reverse_credit_before_void`
            // must reverse any posted credit adjustment before voiding/deleting
            // the bill.
            let caps = adapter.get().capabilities();
            let posted_credit_external = if caps.reverse_credit_before_void {
                store::ledger_link_read(&mut cx.tx, connection.id, "credit_adjustment", bill.id)
                    .await?
                    .filter(|link| link.status == "posted")
                    .and_then(|link| link.external_id)
                    .filter(|id| !id.is_empty())
            } else {
                None
            };
            let voided = if let Some(credit_ext) = posted_credit_external.as_deref() {
                let ledger = adapter.get();
                match payvy_ledger::reverse_credit_settlement(ledger, credit_ext, None).await {
                    Ok(_) => {}
                    Err(failure) => {
                        store::note_ledger_link_error(
                            &mut cx.tx,
                            connection.id,
                            "credit_adjustment",
                            bill.id,
                            failure.error.code.as_str(),
                            &failure.error.detail,
                        )
                        .await?;
                        cx.emit(
                            "ledger.void_failed",
                            bill.id,
                            json!({
                                "bill_id": bill.id,
                                "error_code": failure.error.code.as_str(),
                                "error_detail": failure.error.detail,
                                "payments_voided": 0,
                            }),
                        )
                        .await?;
                        return Err(ledger_error(failure.error));
                    }
                }
                store::mark_ledger_link_voided(
                    &mut cx.tx,
                    connection.id,
                    "credit_adjustment",
                    bill.id,
                )
                .await?;
                payvy_ledger::void_posted(ledger, &bill_external, &payment_ids).await
            } else {
                let ledger = adapter.get();
                payvy_ledger::void_posted(ledger, &bill_external, &payment_ids).await
            };
            match voided {
                Ok(payments_voided) => {
                    for (payment_id, _) in &posted_payments {
                        store::mark_ledger_link_voided(
                            &mut cx.tx,
                            connection.id,
                            "payment",
                            *payment_id,
                        )
                        .await?;
                    }
                    store::mark_ledger_link_voided(&mut cx.tx, connection.id, "bill", bill.id)
                        .await?;
                    if store::ledger_link_read(
                        &mut cx.tx,
                        connection.id,
                        "credit_adjustment",
                        bill.id,
                    )
                    .await?
                    .is_some_and(|link| link.status == "posted")
                    {
                        store::mark_ledger_link_voided(
                            &mut cx.tx,
                            connection.id,
                            "credit_adjustment",
                            bill.id,
                        )
                        .await?;
                    }
                    cx.emit(
                        "ledger.voided",
                        bill.id,
                        json!({
                            "bill_id": bill.id,
                            "payments_voided": payments_voided,
                        }),
                    )
                    .await?;
                    Ok(json!({ "status": "voided", "payments_voided": payments_voided }))
                }
                Err(failure) => {
                    let n = failure.payments_voided;
                    for (payment_id, _) in posted_payments.iter().take(n) {
                        store::mark_ledger_link_voided(
                            &mut cx.tx,
                            connection.id,
                            "payment",
                            *payment_id,
                        )
                        .await?;
                    }
                    if n < posted_payments.len() {
                        let (payment_id, _) = posted_payments[n];
                        store::note_ledger_link_error(
                            &mut cx.tx,
                            connection.id,
                            "payment",
                            payment_id,
                            failure.error.code.as_str(),
                            &failure.error.detail,
                        )
                        .await?;
                    } else {
                        store::note_ledger_link_error(
                            &mut cx.tx,
                            connection.id,
                            "bill",
                            bill.id,
                            failure.error.code.as_str(),
                            &failure.error.detail,
                        )
                        .await?;
                    }
                    cx.emit(
                        "ledger.void_failed",
                        bill.id,
                        json!({
                            "bill_id": bill.id,
                            "error_code": failure.error.code.as_str(),
                            "error_detail": failure.error.detail,
                            "payments_voided": n,
                        }),
                    )
                    .await?;
                    Err(ledger_error(failure.error))
                }
            }
        }
        _ => {
            if cx.preview {
                return Err(CommandError::Ledger {
                    code: "bill_not_posted",
                    detail: "the bill is not in the ledger yet".into(),
                });
            }
            record_failure(
                cx,
                connection.id,
                "bill",
                bill.id,
                &payvy_ledger::bill_key(bill.id),
                PrepareError::Ledger(LedgerError::new(
                    payvy_ledger::Code::BillNotPosted,
                    "the bill is not in the ledger yet",
                )),
            )
            .await
        }
    }
}

fn plan_value(plan: Result<Plan, PrepareError>) -> Result<Value, CommandError> {
    match plan {
        Ok(Plan::Replay(outcome)) => Ok(posted_json(&outcome)),
        Ok(Plan::Ready { external_key, .. }) => {
            Ok(json!({ "status": "ready", "external_key": external_key }))
        }
        Err(error) => Err(prepare_error(error)),
    }
}

fn posted_json(outcome: &PostedOutcome) -> Value {
    json!({
        "status": "posted",
        "external_id": outcome.posted.external_id,
        "external_key": outcome.posted.external_key,
        "replay": outcome.replay,
    })
}

/// Saves the refusal on the link when the post is not already settled, then
/// returns it. The dispatcher commits that row.
async fn record_failure<T>(
    cx: &mut Cx<'_>,
    connection_id: Uuid,
    entity: &str,
    payvy_id: Uuid,
    external_key: &str,
    error: PrepareError,
) -> Result<T, CommandError> {
    let error = match error {
        PrepareError::Invalid(message) => return Err(CommandError::Invalid(message)),
        PrepareError::Ledger(error) => error,
    };
    record_ledger_error(cx, connection_id, entity, payvy_id, external_key, &error).await?;
    Err(ledger_error(error))
}

async fn record_ledger_error(
    cx: &mut Cx<'_>,
    connection_id: Uuid,
    entity: &str,
    payvy_id: Uuid,
    external_key: &str,
    error: &LedgerError,
) -> Result<(), CommandError> {
    if error.write_link {
        store::put_ledger_link(
            &mut cx.tx,
            cx.org,
            &store::PutLedgerLink {
                connection_id,
                entity,
                payvy_id,
                external_id: None,
                external_key,
                status: "error",
                error_code: Some(error.code.as_str()),
                error_detail: Some(&error.detail),
                request_hash: error.request_hash.as_deref(),
                posted_at: None,
            },
        )
        .await?;
    }
    let kind = match entity {
        "payment" => "ledger.payment_failed",
        "credit_adjustment" if error.code == payvy_ledger::Code::Unsupported => {
            "ledger.credit_adjustment_not_supported"
        }
        "credit_adjustment" => "ledger.credit_adjustment_failed",
        _ => "ledger.bill_failed",
    };
    let mut payload = json!({
        "error_code": error.code.as_str(),
        "error_detail": error.detail,
    });
    payload[if entity == "payment" {
        "payment_id"
    } else {
        "bill_id"
    }] = json!(payvy_id);
    cx.emit(kind, payvy_id, payload).await
}

fn prepare_error(error: PrepareError) -> CommandError {
    match error {
        PrepareError::Invalid(message) => CommandError::Invalid(message),
        PrepareError::Ledger(error) => ledger_error(error),
    }
}

fn ledger_error(error: LedgerError) -> CommandError {
    CommandError::Ledger {
        code: error.code.as_str(),
        detail: error.detail,
    }
}

/// The adapter for this connection: VisiBooks is built from the row
/// (origin, entity, unsealed key); anything else uses the server's
/// configured adapter, which production leaves unset for now.
enum Adapter<'a> {
    Static(&'a (dyn payvy_ledger::Ledger + Send + Sync)),
    Built(Box<dyn payvy_ledger::Ledger + Send + Sync>),
}

impl Adapter<'_> {
    fn get(&self) -> &(dyn payvy_ledger::Ledger + Send + Sync) {
        match self {
            Adapter::Static(l) => *l,
            Adapter::Built(l) => l.as_ref(),
        }
    }
}

fn provider_of(connection: &store::LedgerConnection) -> Result<Provider, CommandError> {
    Provider::parse(&connection.provider).ok_or_else(|| {
        CommandError::Internal(anyhow::anyhow!(
            "unknown ledger provider {}",
            connection.provider
        ))
    })
}

fn provider_configured(cx: &Cx<'_>, provider: Provider) -> bool {
    match provider {
        Provider::Visibooks | Provider::OpenHttp => true,
        Provider::Qbo | Provider::Xero | Provider::Netsuite => {
            cx.ledger_oauth.is_configured(provider)
        }
    }
}

fn capabilities_for(connection: &store::LedgerConnection) -> Option<payvy_ledger::Capabilities> {
    let provider = Provider::parse(&connection.provider)?;
    if provider == Provider::OpenHttp
        && let Some(raw) = &connection.remote_capabilities
        && let Ok(features) = serde_json::from_value::<payvy_ledger::OpenHttpFeatures>(raw.clone())
    {
        return Some(features.to_capabilities());
    }
    Some(provider.capabilities())
}

fn available_providers(cx: &Cx<'_>) -> Value {
    let items: Vec<Value> = Provider::ALL
        .into_iter()
        .map(|p| {
            let caps = p.capabilities();
            json!({
                "provider": p.as_str(),
                "display_name": p.display_name(),
                "configured": provider_configured(cx, p),
                "capabilities": caps,
            })
        })
        .collect();
    Value::Array(items)
}

async fn adapter_for<'s>(
    cx: &Cx<'s>,
    connection: &store::LedgerConnection,
) -> Result<Adapter<'s>, CommandError> {
    let provider = provider_of(connection)?;
    match provider {
        Provider::Visibooks => {
            let origin = connection
                .origin
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| {
                    CommandError::NotConfigured(
                        "the VisiBooks connection has no origin; an admin sets it in Settings → Ledger",
                    )
                })?;
            let addr = resolve_origin(origin).await?;
            let bank = cx.bank()?;
            let token = bank.sealer.open(
                cx.org,
                &payvy_ledger::seal_purpose(provider.as_str()),
                &connection.token_sealed,
            )?;
            let adapter = visibooks_at_pinned(origin, &connection.account_id, &token, addr)?;
            Ok(Adapter::Built(Box::new(adapter)))
        }
        Provider::OpenHttp => {
            let origin = connection
                .origin
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| {
                    CommandError::NotConfigured(
                        "the Open HTTP Ledger connection has no origin; an admin sets it in Settings → Ledger",
                    )
                })?;
            let addr = resolve_origin(origin).await?;
            let bank = cx.bank()?;
            let token = bank.sealer.open(
                cx.org,
                &payvy_ledger::seal_purpose(provider.as_str()),
                &connection.token_sealed,
            )?;
            let features = connection.remote_capabilities.as_ref().and_then(|v| {
                serde_json::from_value::<payvy_ledger::OpenHttpFeatures>(v.clone()).ok()
            });
            let adapter =
                open_http_at_pinned(origin, &connection.account_id, &token, features, addr)?;
            Ok(Adapter::Built(Box::new(adapter)))
        }
        Provider::Qbo | Provider::Xero => {
            if connection.auth_kind == "authorization_code"
                && let Some(oauth) = cx.ledger_oauth.get(provider)
            {
                let token = super::ledger_oauth::access_token_for(cx, connection).await?;
                let adapter = oauth
                    .build_ledger(&token, &connection.account_id)
                    .map_err(ledger_error)?;
                return Ok(Adapter::Built(adapter));
            }
            if let Ok(static_adapter) = cx.ledger() {
                return Ok(Adapter::Static(static_adapter));
            }
            Err(CommandError::NotConfigured(
                "this ledger provider is not configured on this server yet",
            ))
        }
        Provider::Netsuite => {
            if let Ok(static_adapter) = cx.ledger() {
                return Ok(Adapter::Static(static_adapter));
            }
            Err(CommandError::NotConfigured(
                "this ledger provider is not configured on this server yet",
            ))
        }
    }
}

/// The connection for posting: read without locking its row, so no
/// lock is held across the ledger call that follows. Two posts of the
/// same bill racing is safe: the ledger call carries the bill's
/// idempotency key, and the second is a replay of the first.
/// A configured adapter without a connection (tests) still says
/// "connect one"; no adapter at all says it isn't configured.
/// Authoritative auth-state check: for OAuth connections,
/// `ledger_oauth_tokens.needs_reauth` is the source of truth because mirroring
/// `needs_auth` onto `ledger_connections` uses `SKIP LOCKED` and can be skipped
/// if an outer command held the connection row.
async fn is_needs_auth(
    cx: &mut Cx<'_>,
    connection: &store::LedgerConnection,
) -> Result<bool, CommandError> {
    if connection.status == "needs_auth" {
        return Ok(true);
    }
    if connection.auth_kind == "authorization_code" {
        let tokens = store::ledger_oauth::get_oauth_tokens(&mut cx.tx, connection.id).await?;
        return Ok(tokens.is_some_and(|t| t.needs_reauth));
    }
    Ok(false)
}

async fn connection_read(cx: &mut Cx<'_>) -> Result<store::LedgerConnection, CommandError> {
    match store::live_ledger_connection_read(&mut cx.tx).await? {
        Some(c) if is_needs_auth(cx, &c).await? => Err(CommandError::Ledger {
            code: "needs_auth",
            detail: "Reconnect the ledger in Settings → Ledger before posting.".into(),
        }),
        Some(c) => Ok(c),
        None if cx.ledger().is_ok() => Err(CommandError::Ledger {
            code: "needs_auth",
            detail: "Connect a ledger before posting.".into(),
        }),
        None => Err(CommandError::NotConfigured("no ledger is configured")),
    }
}

fn vendor_external(link: Option<store::LedgerLink>) -> String {
    link.filter(|link| link.status == "linked" || link.status == "posted")
        .and_then(|link| link.external_id)
        .unwrap_or_default()
}

fn view_of(link: &store::LedgerLink) -> Result<LinkView, CommandError> {
    let status = LinkStatus::parse(&link.status).ok_or_else(|| {
        CommandError::Internal(anyhow::anyhow!(
            "unknown ledger link status {}",
            link.status
        ))
    })?;
    Ok(LinkView {
        status,
        external_id: link.external_id.clone(),
        external_key: link.external_key.clone(),
        request_hash: link.request_hash.clone(),
    })
}

fn books_for(
    connection: &store::LedgerConnection,
    records: &[store::LedgerRecord],
    vendor_external_id: &str,
) -> Books {
    let mut accounts = Vec::new();
    let mut periods = Vec::new();
    let mut vendor_currency = None;
    let mut vendor_default_account = None;
    let mut segments = Vec::new();
    for record in records {
        match record.kind.as_str() {
            "account" => accounts.push(payvy_ledger::account_rec(
                record.external_id.clone(),
                record.inactive,
                &record.detail,
            )),
            "period" => {
                if let Some(period) = payvy_ledger::period_rec(record.inactive, &record.detail) {
                    periods.push(period);
                }
            }
            "vendor" if record.external_id == vendor_external_id => {
                vendor_currency = payvy_ledger::vendor_currency(&record.detail);
                vendor_default_account = payvy_ledger::vendor_default_account(&record.detail);
            }
            "segment" => {
                if let Some(segment) = payvy_ledger::segment_rec(
                    record.external_id.clone(),
                    record.inactive,
                    &record.detail,
                ) {
                    segments.push(segment);
                }
            }
            _ => {}
        }
    }
    Books {
        currency: connection.currency.clone(),
        // The entity is the subsidiary for VisiBooks; older rows may
        // not have it denormalized yet.
        subsidiary_id: connection
            .subsidiary_id
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| connection.account_id.clone()),
        ap_account_id: connection.ap_account_id.clone(),
        defaults: payvy_ledger::Defaults::from_json(&connection.defaults),
        accounts,
        periods,
        vendor_currency,
        segments,
        vendor_default_account,
    }
}

fn mapped_account(map: &Value, bank_id: Uuid) -> String {
    map.get(bank_id.to_string())
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|account| !account.is_empty())
        .unwrap_or("")
        .to_owned()
}

// ── Connection settings (Settings → Ledger) ──────────────────────────────

pub(super) fn connection_view(
    cx: &Cx<'_>,
    connection: Option<&store::LedgerConnection>,
    oauth_tokens: Option<&store::ledger_oauth::OAuthTokenRow>,
) -> Value {
    match connection {
        Some(c) => {
            let capabilities = capabilities_for(c);
            let is_oauth = c.auth_kind == "authorization_code";
            let health =
                is_oauth.then(|| super::ledger_oauth::health_view(c, oauth_tokens, cx.now));
            let effective_status = if is_oauth && oauth_tokens.is_some_and(|t| t.needs_reauth) {
                "needs_auth"
            } else {
                c.status.as_str()
            };
            json!({
                "connected": true,
                "connection_id": c.id,
                "provider": c.provider,
                "capabilities": capabilities,
                "available_providers": available_providers(cx),
                "origin": c.origin,
                "entity": c.account_id,
                "entity_name": c.entity_name,
                "currency": c.currency,
                "environment": c.environment,
                "post_when": c.post_when,
                "ap_account_id": c.ap_account_id,
                "defaults": c.defaults,
                "bank_account_map": c.bank_account_map,
                "status": effective_status,
                "health": health,
                "catalog_synced_at": c.catalog_synced_at,
            })
        }
        None => json!({
            "connected": false,
            "available_providers": available_providers(cx),
        }),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {}

/// Compute drift warnings when a synced account referenced by `ap_account_id`,
/// `defaults`, or `bank_account_map` — or a linked vendor — becomes inactive or
/// archived in the remote books. Returns an empty list until the catalog has
/// been synced at least once.
fn compute_drift_warnings(
    connection: &store::LedgerConnection,
    records: &[store::LedgerRecord],
    vendor_links: &[store::LedgerLink],
    vendor_names: &[(Uuid, String)],
    banks: &[store::BankConnection],
) -> Vec<Value> {
    if connection.catalog_synced_at.is_none() {
        return Vec::new();
    }
    let provider_label = Provider::parse(&connection.provider)
        .map(Provider::display_name)
        .unwrap_or(connection.provider.as_str());
    let caps = capabilities_for(connection);
    let mut warnings = Vec::new();

    let find_account = |id: &str| {
        records
            .iter()
            .find(|r| r.kind == "account" && r.external_id == id)
    };
    let find_segment = |id: &str| {
        records
            .iter()
            .find(|r| r.kind == "segment" && r.external_id == id)
    };
    let find_vendor = |id: &str| {
        records
            .iter()
            .find(|r| r.kind == "vendor" && r.external_id == id)
    };

    // 1. Accounts payable account.
    if caps.as_ref().is_none_or(|cap| cap.supports_ap_account)
        && let Some(ap_id) = connection
            .ap_account_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    {
        match find_account(ap_id) {
            Some(rec) if rec.inactive => warnings.push(json!({
                "kind": "ap_account",
                "external_id": ap_id,
                "name": rec.name,
                "reason": "inactive",
                "message": format!(
                    "Accounts payable account {} ({ap_id}) is inactive in {provider_label}; choose an active account.",
                    rec.name
                ),
            })),
            None => warnings.push(json!({
                "kind": "ap_account",
                "external_id": ap_id,
                "name": Value::Null,
                "reason": "missing",
                "message": format!(
                    "Accounts payable account {ap_id} isn't in the synced {provider_label} catalog; choose an active account."
                ),
            })),
            Some(_) => {}
        }
    }

    // 2. Default expense account and default coding segments.
    if let Some(obj) = connection.defaults.as_object() {
        if let Some(exp_id) = obj
            .get("expense_account_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            match find_account(exp_id) {
                Some(rec) if rec.inactive => warnings.push(json!({
                    "kind": "default_expense_account",
                    "external_id": exp_id,
                    "name": rec.name,
                    "reason": "inactive",
                    "message": format!(
                        "Default expense account {} ({exp_id}) is inactive in {provider_label}; choose an active account.",
                        rec.name
                    ),
                })),
                None => warnings.push(json!({
                    "kind": "default_expense_account",
                    "external_id": exp_id,
                    "name": Value::Null,
                    "reason": "missing",
                    "message": format!(
                        "Default expense account {exp_id} isn't in the synced {provider_label} catalog; choose an active account."
                    ),
                })),
                Some(_) => {}
            }
        }
        for (field, label) in [
            ("department_id", "department"),
            ("class_id", "class"),
            ("location_id", "location"),
        ] {
            if let Some(seg_id) = obj
                .get(field)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                match find_segment(seg_id) {
                    Some(seg) => {
                        let accepts = seg
                            .detail
                            .get("accepts_postings")
                            .and_then(Value::as_bool)
                            .unwrap_or(true);
                        if seg.inactive || !accepts {
                            warnings.push(json!({
                                "kind": "default_segment",
                                "field": field,
                                "external_id": seg_id,
                                "name": seg.name,
                                "reason": "inactive",
                                "message": format!(
                                    "Default {label} {} ({seg_id}) is inactive in {provider_label}; update your coding defaults.",
                                    seg.name
                                ),
                            }));
                        }
                    }
                    None => warnings.push(json!({
                        "kind": "default_segment",
                        "field": field,
                        "external_id": seg_id,
                        "name": Value::Null,
                        "reason": "missing",
                        "message": format!(
                            "Default {label} {seg_id} isn't in the synced {provider_label} catalog; update your coding defaults."
                        ),
                    })),
                }
            }
        }
    }

    // 3. Bank account mappings (sorted deterministically by key).
    if let Some(map) = connection.bank_account_map.as_object() {
        let mut entries: Vec<(&String, &str)> = map
            .iter()
            .filter_map(|(k, v)| {
                v.as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|acct| (k, acct))
            })
            .collect();
        entries.sort_by_key(|(a, _)| *a);
        for (bank_key, acct_id) in entries {
            let bank_label = banks
                .iter()
                .find(|b| b.id.to_string() == *bank_key)
                .map(|b| format!("{} ({})", b.account_name, b.provider))
                .unwrap_or_else(|| bank_key.clone());
            match find_account(acct_id) {
                Some(rec) if rec.inactive => warnings.push(json!({
                    "kind": "bank_account_map",
                    "bank_key": bank_key,
                    "bank_label": bank_label,
                    "external_id": acct_id,
                    "name": rec.name,
                    "reason": "inactive",
                    "message": format!(
                        "Mapped payment account {} ({acct_id}) for {bank_label} is inactive in {provider_label}; remap it before posting payments.",
                        rec.name
                    ),
                })),
                None => warnings.push(json!({
                    "kind": "bank_account_map",
                    "bank_key": bank_key,
                    "bank_label": bank_label,
                    "external_id": acct_id,
                    "name": Value::Null,
                    "reason": "missing",
                    "message": format!(
                        "Mapped payment account {acct_id} for {bank_label} isn't in the synced {provider_label} catalog; remap it before posting payments."
                    ),
                })),
                Some(_) => {}
            }
        }
    }

    // 4. Linked vendors whose remote ledger vendor is archived or missing.
    let mut live_links: Vec<&store::LedgerLink> = vendor_links
        .iter()
        .filter(|l| l.status == "linked" || l.status == "posted")
        .collect();
    live_links.sort_by_key(|l| l.payvy_id);
    for link in live_links {
        let Some(ext_id) = link
            .external_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let vendor_name = vendor_names
            .iter()
            .find(|(id, _)| *id == link.payvy_id)
            .map(|(_, name)| name.as_str())
            .unwrap_or("Unknown vendor");
        match find_vendor(ext_id) {
            Some(rec) if rec.inactive => warnings.push(json!({
                "kind": "linked_vendor",
                "vendor_id": link.payvy_id,
                "vendor_name": vendor_name,
                "external_id": ext_id,
                "name": rec.name,
                "reason": "archived",
                "message": format!(
                    "Vendor {vendor_name} is linked to {} ({ext_id}), which is archived in {provider_label}.",
                    rec.name
                ),
            })),
            None => warnings.push(json!({
                "kind": "linked_vendor",
                "vendor_id": link.payvy_id,
                "vendor_name": vendor_name,
                "external_id": ext_id,
                "name": Value::Null,
                "reason": "missing",
                "message": format!(
                    "Vendor {vendor_name} is linked to {ext_id}, which isn't in the synced {provider_label} catalog."
                ),
            })),
            Some(_) => {}
        }
    }

    warnings
}

pub async fn settings(cx: &mut Cx<'_>, _input: Settings) -> Result<Value, CommandError> {
    let connection = store::live_ledger_connection_read(&mut cx.tx).await?;
    let oauth_tokens = match &connection {
        Some(c) if c.auth_kind == "authorization_code" => {
            store::ledger_oauth::get_oauth_tokens(&mut cx.tx, c.id).await?
        }
        _ => None,
    };
    let mut view = connection_view(cx, connection.as_ref(), oauth_tokens.as_ref());
    // The synced accounts and drift warnings, so Settings can offer active
    // accounts by name and flag any archived/inactive mappings.
    if let Some(c) = &connection {
        let records = store::ledger_records(&mut cx.tx, c.id).await?;
        let accounts: Vec<Value> = records
            .iter()
            .filter(|r| r.kind == "account")
            .map(|r| {
                json!({
                    "id": r.external_id,
                    "name": r.name,
                    "account_type": r.detail.get("account_type").or_else(|| r.detail.get("type")),
                    "sub_type": r.detail.get("sub_type"),
                    "inactive": r.inactive,
                })
            })
            .collect();
        let vendor_links = store::ledger_vendor_links(&mut cx.tx, c.id).await?;
        let vendor_names = store::vendor_names(&mut cx.tx).await?;
        let banks = store::live_connections(&mut cx.tx).await?;
        let drift_warnings =
            compute_drift_warnings(c, &records, &vendor_links, &vendor_names, &banks);
        view["accounts"] = json!(accounts);
        view["drift_warnings"] = json!(drift_warnings);
    }
    Ok(view)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Connect {
    provider: Option<String>,
    origin: String,
    entity: String,
    api_key: String,
    post_when: Option<String>,
    replacing_connection_id: Option<Uuid>,
}

fn is_debug_loopback_origin(origin: &str) -> bool {
    cfg!(debug_assertions)
        && reqwest::Url::parse(origin)
            .ok()
            .and_then(|u| u.host_str().map(str::to_owned))
            .is_some_and(|h| {
                h == "127.0.0.1"
                    || h == "::1"
                    || h == "[::1]"
                    || h.eq_ignore_ascii_case("localhost")
            })
}

/// Build the VisiBooks adapter pinned to a pre-checked `SocketAddr`: loopback
/// over HTTP is the development allowance, everything else must be HTTPS.
fn visibooks_at_pinned(
    origin: &str,
    entity: &str,
    token: &str,
    addr: std::net::SocketAddr,
) -> Result<payvy_ledger::VisiBooks, CommandError> {
    let built = if is_debug_loopback_origin(origin) {
        payvy_ledger::VisiBooks::new_local_pinned(origin, entity, token, addr)
    } else {
        payvy_ledger::VisiBooks::new_pinned(origin, entity, token, addr)
    };
    built.map_err(|e| CommandError::Invalid(e.to_string()))
}

/// Build the Open HTTP Ledger adapter pinned to a pre-checked `SocketAddr`:
/// loopback over HTTP is the development allowance, everything else must be HTTPS.
fn open_http_at_pinned(
    origin: &str,
    entity: &str,
    token: &str,
    features: Option<payvy_ledger::OpenHttpFeatures>,
    addr: std::net::SocketAddr,
) -> Result<payvy_ledger::OpenHttp, CommandError> {
    let built = if is_debug_loopback_origin(origin) {
        payvy_ledger::OpenHttp::new_local_pinned(origin, entity, token, addr)
    } else {
        payvy_ledger::OpenHttp::new_pinned(origin, entity, token, addr)
    };
    let adapter = built.map_err(|e| CommandError::Invalid(e.to_string()))?;
    Ok(match features {
        Some(f) => adapter.with_features(f),
        None => adapter,
    })
}

/// One rule for every address the server may call out to.
fn refused_ip(ip: std::net::IpAddr) -> bool {
    payvy_domain::webhooks::refused_ip(ip)
}

/// Check every resolved address for `host` and return the first address to pin.
/// Fails closed if `addrs` is empty or if any resolved IP is private, link-local,
/// unspecified, or (outside debug builds) loopback.
fn check_resolved_addresses(
    host: &str,
    addrs: Vec<std::net::SocketAddr>,
    allow_loopback: bool,
) -> Result<std::net::SocketAddr, CommandError> {
    if addrs.is_empty() {
        return Err(CommandError::Invalid(format!(
            "the origin host {host} could not be resolved"
        )));
    }
    for address in &addrs {
        let ip = address.ip();
        if refused_ip(ip) || (payvy_domain::webhooks::loopback_ip(ip) && !allow_loopback) {
            return Err(CommandError::Invalid(format!(
                "the origin host {host} resolves to a private or loopback address; refusing to call it"
            )));
        }
    }
    Ok(addrs[0])
}

/// Resolve and SSRF-check a ledger origin once, returning the exact `SocketAddr`
/// the adapter must pin with `.resolve(host, addr)` so DNS rebinding cannot
/// redirect the call inward. Fails closed on DNS lookup errors or refused IPs.
async fn resolve_origin(origin: &str) -> Result<std::net::SocketAddr, CommandError> {
    let url = reqwest::Url::parse(origin)
        .map_err(|_| CommandError::Invalid("the origin is not a valid URL".into()))?;
    let host = url
        .host_str()
        .ok_or_else(|| CommandError::Invalid("the origin has no host".into()))?;
    let port = url.port_or_known_default().unwrap_or(443);
    let bare_host = host.trim_start_matches('[').trim_end_matches(']');
    if let Ok(ip) = bare_host.parse::<std::net::IpAddr>() {
        if payvy_domain::webhooks::loopback_ip(ip) {
            return if cfg!(debug_assertions) {
                Ok(std::net::SocketAddr::new(ip, port))
            } else {
                Err(CommandError::Invalid(
                    "a loopback origin is only allowed in development builds".into(),
                ))
            };
        }
        if refused_ip(ip) {
            return Err(CommandError::Invalid(format!(
                "the origin host {host} is a private or link-local address; refusing to call it"
            )));
        }
        return Ok(std::net::SocketAddr::new(ip, port));
    }
    if bare_host.eq_ignore_ascii_case("localhost") && !cfg!(debug_assertions) {
        return Err(CommandError::Invalid(
            "a loopback origin is only allowed in development builds".into(),
        ));
    }
    // Fail closed if DNS lookup fails or returns no addresses.
    let addrs: Vec<std::net::SocketAddr> = tokio::net::lookup_host((bare_host, port))
        .await
        .map_err(|_| {
            CommandError::Invalid(format!("the origin host {host} could not be resolved"))
        })?
        .collect();
    check_resolved_addresses(host, addrs, cfg!(debug_assertions))
}

fn valid_post_when(value: Option<&str>) -> Result<String, CommandError> {
    match value.unwrap_or("approval") {
        "approval" | "payment" => Ok(value.unwrap_or("approval").to_owned()),
        other => Err(CommandError::Invalid(format!(
            "post_when is approval or payment, not {other}"
        ))),
    }
}

/// Connect an API-key ledger (`visibooks` or `open_http`) for this company
/// (Admin, person only). The API key is sealed at once and never read back;
/// reconnecting the same provider, origin, and entity updates the same
/// connection row, so its links stand.
pub async fn connect(cx: &mut Cx<'_>, input: Connect) -> Result<Value, CommandError> {
    let provider = match input.provider.as_deref().unwrap_or("visibooks") {
        "visibooks" => Provider::Visibooks,
        "open_http" => Provider::OpenHttp,
        other => {
            return Err(CommandError::Invalid(format!(
                "ledger.connect supports visibooks or open_http, not {other}"
            )));
        }
    };
    let origin = input.origin.trim().trim_end_matches('/').to_owned();
    // Plain HTTP only to a literal loopback host, and only in
    // development builds; a prefix match would let
    // `http://127.0.0.1.evil.example` through.
    let parsed = reqwest::Url::parse(&origin)
        .map_err(|_| CommandError::Invalid("the origin is not a valid URL".into()))?;
    let http_loopback = parsed.scheme() == "http" && is_debug_loopback_origin(&origin);
    if !(parsed.scheme() == "https" || http_loopback) {
        return Err(CommandError::Invalid(
            "the origin must be an https URL (http is allowed only for loopback in development)"
                .into(),
        ));
    }
    let entity = input.entity.trim().to_owned();
    if entity.is_empty() || input.api_key.trim().is_empty() {
        return Err(CommandError::Invalid(
            "an entity id and an API key are required".into(),
        ));
    }
    let post_when = valid_post_when(input.post_when.as_deref())?;
    let addr = resolve_origin(&origin).await?;
    // The adapter's own constructor refuses bad origins, entities and
    // keys before anything is stored.
    match provider {
        Provider::Visibooks => {
            visibooks_at_pinned(&origin, &entity, input.api_key.trim(), addr)?;
        }
        Provider::OpenHttp => {
            open_http_at_pinned(&origin, &entity, input.api_key.trim(), None, addr)?;
        }
        Provider::Qbo | Provider::Xero | Provider::Netsuite => {
            return Err(CommandError::Invalid(format!(
                "ledger.connect supports visibooks or open_http, not {}",
                provider.as_str()
            )));
        }
    }
    let bank = cx.bank()?;
    let sealed = bank.sealer.seal(
        cx.org,
        &payvy_ledger::seal_purpose(provider.as_str()),
        input.api_key.trim(),
    )?;
    let existing = store::live_ledger_connection(&mut cx.tx).await?;
    if let Some(replacing_id) = input.replacing_connection_id
        && existing.as_ref().map(|c| c.id) != Some(replacing_id)
    {
        return Err(CommandError::Conflict(
            "The current ledger connection changed; review and try again".into(),
        ));
    }
    let same_books = existing.as_ref().is_some_and(|c| {
        Provider::parse(&c.provider) == Some(provider)
            && c.account_id == entity
            && c.origin.as_deref() == Some(origin.as_str())
    });
    let (id, resumed_jobs, cancelled_jobs, replaced_connection_id) = if same_books {
        let c = existing.as_ref().expect("same_books implies existing");
        store::update_ledger_connection(
            &mut cx.tx,
            c.id,
            Some(&origin),
            &entity,
            input
                .post_when
                .as_deref()
                .map(|_| post_when.as_str())
                .unwrap_or(&c.post_when),
            c.ap_account_id.as_deref(),
            &c.defaults,
            &c.bank_account_map,
            Some(&sealed),
        )
        .await?;
        let resumed = store::resume_paused_ledger_jobs(&mut cx.tx, cx.now).await?;
        (c.id, resumed, 0u64, None)
    } else {
        let (cancelled, replaced_id) = if let Some(c) = &existing {
            // Switching across providers requires explicit `replacing_connection_id`
            // (or disconnecting first). Replacing the same provider with a
            // different origin/entity keeps backwards-compatible retirement.
            if Provider::parse(&c.provider) != Some(provider)
                && input.replacing_connection_id != Some(c.id)
            {
                return Err(CommandError::Conflict(format!(
                    "a {} ledger is already connected for this company; pass replacing_connection_id ({}) or disconnect it before connecting {}",
                    c.provider,
                    c.id,
                    provider.display_name()
                )));
            }
            super::ledger_oauth::queue_revoke_after_commit(cx, c).await;
            store::ledger_oauth::delete_oauth_tokens(&mut cx.tx, c.id).await?;
            store::disable_ledger_connection(&mut cx.tx, c.id).await?;
            let cancelled =
                store::cancel_queued_ledger_jobs(&mut cx.tx, "Ledger connection replaced", cx.now)
                    .await?;
            (cancelled, Some(c.id))
        } else {
            (0u64, None)
        };
        let row = store::insert_ledger_connection(
            &mut cx.tx,
            cx.org,
            &store::NewLedgerConnection {
                id: Uuid::new_v4(),
                origin: Some(&origin),
                provider: provider.as_str(),
                environment: "production",
                account_id: &entity,
                entity_name: None,
                subsidiary_id: Some(&entity),
                subsidiary_name: None,
                currency: "USD",
                status: "active",
                auth_kind: "client_credentials",
                token_sealed: &sealed,
                post_when: &post_when,
                ap_account_id: None,
                defaults: &json!({}),
                bank_account_map: &json!({}),
                created_at: cx.now,
                created_by: &cx.actor.name,
            },
        )
        .await?;
        (row.id, 0u64, cancelled, replaced_id)
    };
    cx.emit(
        "ledger.connected",
        id,
        json!({
            "provider": provider.as_str(),
            "origin": origin,
            "entity": entity,
            "post_when": post_when,
            "rotated_in_place": same_books,
            "replaced_connection_id": replaced_connection_id,
            "resumed_jobs": resumed_jobs,
            "cancelled_jobs": cancelled_jobs,
        }),
    )
    .await?;
    let connection = store::live_ledger_connection(&mut cx.tx).await?;
    Ok(connection_view(cx, connection.as_ref(), None))
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
pub struct Disconnect {}

/// Disconnect the active (or `needs_auth`) ledger connection (Admin, person
/// only, confirmed). Prior links and events remain for audit history, while
/// queued jobs stop so they never fire against a future connection. Any OAuth
/// grant revocation runs AFTER the transaction commits, with no lock held.
pub async fn disconnect(cx: &mut Cx<'_>, _input: Disconnect) -> Result<Value, CommandError> {
    let connection = store::live_ledger_connection(&mut cx.tx)
        .await?
        .ok_or(CommandError::NotFound("ledger connection"))?;
    // Read the refresh token before removing it; actual HTTP revocation
    // executes only after tx.commit() succeeds in commands::run. Deleting the
    // token row here guarantees no refresh token outlives a dead connection.
    super::ledger_oauth::queue_revoke_after_commit(cx, &connection).await;
    store::ledger_oauth::delete_oauth_tokens(&mut cx.tx, connection.id).await?;
    store::disable_ledger_connection(&mut cx.tx, connection.id).await?;
    let cancelled =
        store::cancel_queued_ledger_jobs(&mut cx.tx, "Ledger was disconnected", cx.now).await?;
    cx.emit(
        "ledger.disconnected",
        connection.id,
        json!({
            "connection_id": connection.id,
            "provider": connection.provider,
            "entity": connection.account_id,
            "cancelled_jobs": cancelled,
        }),
    )
    .await?;
    let label = Provider::parse(&connection.provider)
        .map(Provider::display_name)
        .unwrap_or(connection.provider.as_str());
    Ok(json!({
        "disconnected": connection.id,
        "provider": connection.provider,
        "entity": connection.account_id,
        "cancelled_jobs": cancelled,
        "note": format!("{label} disconnected. Existing links and history are kept; queued posts were stopped."),
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Configure {
    post_when: Option<String>,
    ap_account_id: Option<Option<String>>,
    defaults: Option<Value>,
    bank_account_map: Option<Value>,
}

/// Change how the connected ledger posts (Admin, person only). Asking
/// for what is already set is refused, never a bare success.
pub async fn configure(cx: &mut Cx<'_>, input: Configure) -> Result<Value, CommandError> {
    let connection = store::live_ledger_connection(&mut cx.tx)
        .await?
        .ok_or(CommandError::NotFound("ledger connection"))?;
    let post_when = match &input.post_when {
        Some(v) => valid_post_when(Some(v))?,
        None => connection.post_when.clone(),
    };
    let ap = match &input.ap_account_id {
        Some(v) => v.clone(),
        None => connection.ap_account_id.clone(),
    };
    let defaults = input
        .defaults
        .unwrap_or_else(|| connection.defaults.clone());
    let map = input
        .bank_account_map
        .unwrap_or_else(|| connection.bank_account_map.clone());
    // The map's keys name where money comes from: a live Payvy bank
    // connection, or a payment method for bills paid outside Payvy.
    if let Some(obj) = map.as_object() {
        let banks: Vec<String> = store::live_connections(&mut cx.tx)
            .await?
            .iter()
            .map(|c| c.id.to_string())
            .collect();
        const METHODS: [&str; 8] = [
            "ach",
            "wire",
            "domestic_wire",
            "check",
            "card",
            "real_time_payment",
            "fednow",
            "other",
        ];
        for (k, v) in obj {
            if !banks.contains(k) && !METHODS.contains(&k.as_str()) {
                return Err(CommandError::Invalid(format!(
                    "bank account map key {k} is not a bank connection of this company or a payment method"
                )));
            }
            if !v.as_str().is_some_and(|s| !s.trim().is_empty()) {
                return Err(CommandError::Invalid(format!(
                    "bank account map value for {k} must be a ledger account id"
                )));
            }
        }
    } else {
        return Err(CommandError::Invalid(
            "bank_account_map must be a JSON object".into(),
        ));
    }
    // An AP account named in this request must be one of the mirrored
    // accounts, when any are.
    if let Some(Some(ap)) = &input.ap_account_id {
        let records = store::ledger_records(&mut cx.tx, connection.id).await?;
        if records.iter().any(|r| r.kind == "account")
            && !records
                .iter()
                .any(|r| r.kind == "account" && &r.external_id == ap)
        {
            return Err(CommandError::Invalid(format!(
                "AP account {ap} is not one of the ledger's mirrored accounts"
            )));
        }
    }
    if post_when == connection.post_when
        && ap == connection.ap_account_id
        && defaults == connection.defaults
        && map == connection.bank_account_map
    {
        return Err(CommandError::Conflict(
            "these ledger settings are already in force".into(),
        ));
    }
    store::update_ledger_connection(
        &mut cx.tx,
        connection.id,
        connection.origin.as_deref(),
        &connection.account_id,
        &post_when,
        ap.as_deref(),
        &defaults,
        &map,
        None,
    )
    .await?;
    cx.emit(
        "ledger.configured",
        connection.id,
        json!({ "post_when": post_when, "bank_account_map": map }),
    )
    .await?;
    let connection = store::live_ledger_connection(&mut cx.tx).await?;
    let oauth_tokens = match &connection {
        Some(c) if c.auth_kind == "authorization_code" => {
            store::ledger_oauth::get_oauth_tokens(&mut cx.tx, c.id).await?
        }
        _ => None,
    };
    Ok(connection_view(
        cx,
        connection.as_ref(),
        oauth_tokens.as_ref(),
    ))
}

// ── Automatic posting: queued jobs, never in the caller's transaction ────
//
// Hooks only queue a job in the same transaction as the fact that caused
// it (so the job exists exactly when the fact commits, and no ledger call
// can stall or roll back an approval or a bank fact). The ledger worker
// then posts in its own transaction; a failure is recorded on the job
// and on the bill's ledger link, and retried with backoff.

/// Queue a job. An error here fails the calling command: queueing is
/// part of its transaction, and silently dropping the job (or hiding
/// that the transaction is already aborted) would lose the post.
async fn enqueue(
    cx: &mut Cx<'_>,
    kind: &str,
    bill_id: Option<Uuid>,
    payment_id: Option<Uuid>,
    payload: Value,
) -> Result<(), CommandError> {
    enqueue_with_pause(cx, kind, bill_id, payment_id, payload, None).await
}

async fn enqueue_with_pause(
    cx: &mut Cx<'_>,
    kind: &str,
    bill_id: Option<Uuid>,
    payment_id: Option<Uuid>,
    payload: Value,
    paused_reason: Option<&str>,
) -> Result<(), CommandError> {
    if cx.preview {
        return Ok(());
    }
    store::enqueue_ledger_job_with_pause(
        &mut cx.tx,
        cx.org,
        kind,
        bill_id,
        payment_id,
        &payload,
        cx.now,
        paused_reason,
    )
    .await?;
    Ok(())
}

/// The connection for a hook: read without locking, and errors surface.
/// Includes `needs_auth` connections so approved/paid bills queue paused and
/// post automatically once the company reconnects.
async fn hook_connection(cx: &mut Cx<'_>) -> Result<Option<store::LedgerConnection>, CommandError> {
    if cx.preview {
        return Ok(None);
    }
    Ok(store::live_ledger_connection_read(&mut cx.tx).await?)
}

async fn pause_reason(
    cx: &mut Cx<'_>,
    connection: &store::LedgerConnection,
) -> Result<Option<&'static str>, CommandError> {
    Ok(is_needs_auth(cx, connection).await?.then_some("needs_auth"))
}

/// A bill moved in its workflow (an approval landed, a signal
/// arrived): queue its post when the company posts at approval. The
/// job itself sorts out whether the bill is at its pay step yet.
pub async fn on_bill_progressed(cx: &mut Cx<'_>, bill_id: Uuid) -> Result<(), CommandError> {
    let Some(connection) = hook_connection(cx).await? else {
        return Ok(());
    };
    if connection.post_when == "approval" {
        let pause = pause_reason(cx, &connection).await?;
        enqueue_with_pause(cx, "post_bill", Some(bill_id), None, json!({}), pause).await?;
    }
    Ok(())
}

/// Capture the settlement in the return transaction. A later payment may
/// already be current by the time the worker gets to this reversal.
pub async fn on_payment_returned(cx: &mut Cx<'_>, bill: Uuid) -> Result<(), CommandError> {
    let Some(paid) = store::credit_settlement(&mut cx.tx, bill).await? else {
        return Ok(());
    };
    let key = adjustment_key(bill, paid.event_id);
    let connections = store::credit_return_connections(&mut cx.tx, bill, &key).await?;
    if !connections.is_empty() {
        enqueue(
            cx,
            "reverse_credit_adjustment",
            Some(bill),
            Some(paid.payment_id),
            json!({"external_key": key, "connections": connections}),
        )
        .await?;
    }
    Ok(())
}

#[derive(Deserialize)]
struct CreditReturn {
    external_key: String,
    connections: Vec<Uuid>,
}

async fn reverse_credit_adjustment(
    cx: &mut Cx<'_>,
    job: &store::LedgerJob,
) -> Result<(), CommandError> {
    let bill = job.bill_id.ok_or(CommandError::NotFound("job bill"))?;
    let payment = job
        .payment_id
        .ok_or(CommandError::NotFound("job payment"))?;
    let returned: CreditReturn = super::parse(&job.payload)?;
    store::lock_ledger_postings(&mut cx.tx, bill).await?;
    for connection_id in returned.connections {
        let link =
            store::ledger_link_read(&mut cx.tx, connection_id, "credit_adjustment", bill).await?;
        if let Some(link) =
            link.filter(|l| l.status == "posted" && l.external_key == returned.external_key)
        {
            reverse_posted_credit(cx, link, payment).await?;
        }
    }
    Ok(())
}

async fn reverse_posted_credit(
    cx: &mut Cx<'_>,
    link: store::LedgerLink,
    payment: Uuid,
) -> Result<(), CommandError> {
    let bill = link.payvy_id;
    let connection_id = link.connection_id;
    let external = link
        .external_id
        .ok_or(CommandError::NotFound("posted adjustment ledger ID"))?;
    let payment_link =
        store::ledger_link_read(&mut cx.tx, connection_id, "payment", payment).await?;
    let payment_external = payment_link
        .filter(|l| l.status == "posted")
        .and_then(|l| l.external_id);
    let connection = store::ledger_connection_by_id(&mut cx.tx, connection_id)
        .await?
        .ok_or(CommandError::NotFound("ledger connection"))?;
    let adapter = adapter_for(cx, &connection).await?;
    let reversal = payvy_ledger::reverse_credit_settlement(
        adapter.get(),
        &external,
        payment_external.as_deref(),
    )
    .await;
    let payments_voided = match &reversal {
        Ok(count) => *count,
        Err(failure) => failure.payments_voided,
    };
    if payments_voided == 1 {
        store::mark_ledger_link_voided(&mut cx.tx, connection_id, "payment", payment).await?;
    }
    if let Err(failure) = reversal {
        store::note_ledger_link_error(
            &mut cx.tx,
            connection_id,
            "credit_adjustment",
            bill,
            failure.error.code.as_str(),
            &failure.error.detail,
        )
        .await?;
        return Err(ledger_error(failure.error));
    }
    store::mark_ledger_link_voided(&mut cx.tx, connection_id, "credit_adjustment", bill).await?;
    cx.emit(
        "ledger.credit_adjustment_reversed",
        bill,
        json!({"bill_id":bill, "external_id":external,"external_key":link.external_key}),
    )
    .await
}

/// A bank payment was sent: queue the bill's post first (in both modes;
/// at payment it carries the payment date), then the payment's.
pub async fn on_payment_sent(
    cx: &mut Cx<'_>,
    payment: &store::PaymentRow,
    bill: &store::Bill,
    paid_on: chrono::NaiveDate,
) -> Result<(), CommandError> {
    let Some(connection) = hook_connection(cx).await? else {
        return Ok(());
    };
    let post_date = (connection.post_when == "payment").then_some(paid_on);
    let pause = pause_reason(cx, &connection).await?;
    enqueue_with_pause(
        cx,
        "post_bill",
        Some(bill.id),
        None,
        json!({ "post_date": post_date }),
        pause,
    )
    .await?;
    enqueue_with_pause(
        cx,
        "post_payment",
        Some(bill.id),
        Some(payment.id),
        json!({}),
        pause,
    )
    .await?;
    Ok(())
}

/// A bill was paid outside Payvy: queue its bill post, and a payment leg
/// identified by the bill or by the credited card settlement that paid it.
pub async fn on_outside_payment(
    cx: &mut Cx<'_>,
    bill: &store::Bill,
    payment_id: Uuid,
    method: &str,
    paid_on: chrono::NaiveDate,
    reference: Option<&str>,
) -> Result<(), CommandError> {
    let Some(connection) = hook_connection(cx).await? else {
        return Ok(());
    };
    let post_date = (connection.post_when == "payment").then_some(paid_on);
    let pause = pause_reason(cx, &connection).await?;
    enqueue_with_pause(
        cx,
        "post_bill",
        Some(bill.id),
        None,
        json!({ "post_date": post_date }),
        pause,
    )
    .await?;
    enqueue_with_pause(
        cx,
        "post_payment",
        Some(bill.id),
        Some(payment_id),
        json!({ "outside": true, "method": method, "tran_date": paid_on, "reference": reference }),
        pause,
    )
    .await?;
    Ok(())
}

/// The bank reference changed (or first arrived) for a payment: queue
/// telling the ledger, but only when the posted link doesn't already
/// carry exactly this reference.
pub async fn on_bank_reference(
    cx: &mut Cx<'_>,
    payment: &store::PaymentRow,
) -> Result<(), CommandError> {
    let Some(reference) = payment.transaction_id.as_deref() else {
        return Ok(());
    };
    let Some(connection) = hook_connection(cx).await? else {
        return Ok(());
    };
    let link = store::ledger_link_read(&mut cx.tx, connection.id, "payment", payment.id).await?;
    let Some(link) = link else { return Ok(()) };
    if link.status != "posted" || link.bank_reference.as_deref() == Some(reference) {
        return Ok(());
    }
    let pause = pause_reason(cx, &connection).await?;
    enqueue_with_pause(
        cx,
        "bank_reference",
        Some(payment.bill_id),
        Some(payment.id),
        json!({ "reference": reference }),
        pause,
    )
    .await?;
    Ok(())
}

/// Send a payment's bank reference now and record it on the link.
async fn set_bank_reference_now(
    cx: &mut Cx<'_>,
    connection: &store::LedgerConnection,
    payment_id: Uuid,
    reference: &str,
) -> Result<(), CommandError> {
    let adapter = adapter_for(cx, connection).await?;
    if !adapter.get().capabilities().supports_bank_reference {
        return Ok(());
    }
    let link = store::ledger_link_read(&mut cx.tx, connection.id, "payment", payment_id).await?;
    let payment_external_id = link
        .as_ref()
        .filter(|l| l.status == "posted")
        .and_then(|l| l.external_id.as_deref());
    adapter
        .get()
        .set_bank_reference(
            &payvy_ledger::payment_key(payment_id),
            payment_external_id,
            reference,
        )
        .await
        .map_err(|e| CommandError::Ledger {
            code: e.code.as_str(),
            detail: e.detail,
        })?;
    store::set_ledger_link_bank_reference(&mut cx.tx, connection.id, payment_id, reference).await?;
    Ok(())
}

/// Bills whose ledger post collided with an existing invoice number / DocNumber
/// in the customer's books, surfaced clearly in Waiting on you so a person can
/// reconcile them instead of seeing a generic failure.
pub async fn duplicate_invoice_notices(cx: &mut Cx<'_>) -> Result<Vec<Value>, CommandError> {
    let rows = store::ledger_duplicate_invoice_notices(&mut cx.tx).await?;
    Ok(rows
        .into_iter()
        .map(|n| {
            let provider_name = Provider::parse(&n.provider)
                .map(Provider::display_name)
                .unwrap_or(n.provider.as_str());
            let message = n.error_detail.unwrap_or_else(|| {
                format!(
                    "{provider_name} already has a bill with invoice number {} for {}",
                    n.invoice_number, n.vendor_name
                )
            });
            json!({
                "kind": "duplicate_invoice",
                "bill_id": n.bill_id,
                "vendor_id": n.vendor_id,
                "vendor_name": n.vendor_name,
                "invoice_number": n.invoice_number,
                "amount_cents": n.amount_cents,
                "currency": n.currency,
                "provider": n.provider,
                "provider_name": provider_name,
                "error_code": "duplicate_invoice",
                "message": message,
            })
        })
        .collect())
}

/// A credited card leg has its own settlement key and can be returned while
/// the job is waiting. Other outside payments retain the bill's payment key.
async fn post_outside_leg(cx: &mut Cx<'_>, job: &store::LedgerJob) -> Result<(), CommandError> {
    let bill_id = job.bill_id.ok_or(CommandError::NotFound("job bill"))?;
    let payment_id = job
        .payment_id
        .ok_or(CommandError::NotFound("job payment"))?;
    if payment_id != bill_id {
        store::lock_ledger_postings(&mut cx.tx, bill_id).await?;
    }
    let bill = store::get_bill_read(&mut cx.tx, bill_id)
        .await?
        .ok_or(CommandError::NotFound("bill"))?;
    let payable_cents = if payment_id == bill_id {
        super::bills::payable(cx, bill.id, bill.amount_cents)
            .await?
            .payable_cents
    } else {
        let paid = store::credit_settlement(&mut cx.tx, bill_id).await?;
        let Some(paid) = paid.filter(|s| s.payment_id == payment_id && bill.state == State::Paid)
        else {
            return Ok(());
        };
        paid.amount_cents
    };
    let method = job
        .payload
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or("other");
    let tran_date = job
        .payload
        .get("tran_date")
        .and_then(Value::as_str)
        .and_then(|s| s.parse().ok())
        .unwrap_or(cx.today());
    let reference = job.payload.get("reference").and_then(Value::as_str);
    let connection = connection_read(cx).await?;
    let adapter = adapter_for(cx, &connection).await?;
    let vendor = vendor_external(
        store::ledger_link_read(&mut cx.tx, connection.id, "vendor", bill.vendor_id).await?,
    );
    let records = store::ledger_records(&mut cx.tx, connection.id).await?;
    let books = books_for(&connection, &records, &vendor);
    let bill_link = store::ledger_link_read(&mut cx.tx, connection.id, "bill", bill.id).await?;
    let bill_external_id = bill_link
        .filter(|link| link.status == "posted")
        .and_then(|link| link.external_id)
        .unwrap_or_default();
    let account = connection
        .bank_account_map
        .get(method)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let draft = payvy_ledger::PaymentDraft {
        payment_id,
        amount_cents: payable_cents,
        currency: bill.currency.clone(),
        tran_date,
        memo: method.to_owned(),
        bank_account_id: account,
        bill_external_id,
        vendor_external_id: vendor,
    };
    let existing =
        store::ledger_link_read(&mut cx.tx, connection.id, "payment", payment_id).await?;
    let view = existing.as_ref().map(view_of).transpose()?;
    let key = payvy_ledger::payment_key(payment_id);
    let submitted =
        payvy_ledger::submit_payment(adapter.get(), &books, &draft, view.as_ref()).await;
    let outcome = match submitted {
        Ok(outcome) => outcome,
        Err(error) => {
            return record_failure(cx, connection.id, "payment", payment_id, &key, error).await;
        }
    };
    if !outcome.replay {
        store::put_ledger_link(
            &mut cx.tx,
            cx.org,
            &store::PutLedgerLink {
                connection_id: connection.id,
                entity: "payment",
                payvy_id: payment_id,
                external_id: Some(&outcome.posted.external_id),
                external_key: &outcome.posted.external_key,
                status: "posted",
                error_code: None,
                error_detail: None,
                request_hash: Some(&outcome.hash),
                posted_at: Some(cx.now),
            },
        )
        .await?;
    }
    cx.emit(
        "ledger.payment_posted",
        bill.id,
        json!({ "payment_id": payment_id, "bill_id": bill.id, "outside": true,
                "external_id": outcome.posted.external_id,
                "external_key": outcome.posted.external_key, "replay": outcome.replay }),
    )
    .await?;
    if let Some(reference) = reference {
        set_bank_reference_now(cx, &connection, payment_id, reference).await?;
    }
    Ok(())
}

/// What an approval-mode post job should do with its bill right now,
/// evaluated the same way bill commands evaluate it (a worker-side
/// read). Only a hold defers: it is the one wait with an end date, and
/// when it lifts the bill is at its pay step. Still being approved or
/// waiting on a signal ends the job instead — the approval or signal
/// that finishes the workflow queues a fresh one, and a bill that is
/// rejected or voided will never be posted at all.
enum Posture {
    Post,
    Defer,
    Drop,
}

async fn bill_posture(cx: &mut Cx<'_>, bill: &store::Bill) -> Result<Posture, CommandError> {
    use payvy_domain::workflow::{Status, Workflow};
    if matches!(
        bill.state,
        payvy_domain::bills::State::Rejected | payvy_domain::bills::State::Void
    ) {
        return Ok(Posture::Drop);
    }
    let wf = match bill.workflow_id {
        Some(id) => store::get_workflow(&mut cx.tx, id)
            .await?
            .map(|row| row.workflow)
            .unwrap_or_else(Workflow::builtin_default),
        None => Workflow::builtin_default(),
    };
    let (approvals, signals) = store::facts(&mut cx.tx, &[bill.id]).await?;
    let approvals: Vec<_> = approvals.into_iter().map(|(_, a)| a).collect();
    let signals: Vec<_> = signals.into_iter().map(|(_, s)| s).collect();
    let limits = store::auto_pay_limits(&mut cx.tx).await?;
    let progress = super::bills::evaluate(
        cx,
        bill,
        &wf,
        &approvals,
        &signals,
        limits.for_vendor(bill.vendor_id),
    )
    .await?;
    Ok(match progress.status {
        Status::AwaitingRelease { .. } | Status::ReadyToPay | Status::Released { .. } => {
            Posture::Post
        }
        Status::Held { .. } | Status::WaitingUntil { until: Some(_), .. } => Posture::Defer,
        Status::AwaitingApproval { .. }
        | Status::WaitingFor { .. }
        | Status::WaitingUntil { until: None, .. } => Posture::Drop,
    })
}

/// The connection and sealed credential snapshot a job ran against. Used by
/// `pause_on_auth_loss` so a stale failure from an old connection or rotated
/// key never pauses a freshly connected or rotated ledger.
#[derive(Clone)]
pub struct AuthSnapshot {
    pub connection_id: Uuid,
    pub token_sealed: Vec<u8>,
}

/// A failed worker job along with the credential snapshot it ran against.
pub struct JobFailure {
    pub error: CommandError,
    pub auth_snapshot: Option<AuthSnapshot>,
}

/// Run one queued job in a fresh command transaction (the worker's
/// entry point). Commit completion with its receipts so a later bill replay
/// can enqueue work as soon as it observes those receipts.
pub async fn execute_job(
    state: &crate::AppState,
    org: Uuid,
    job: &store::LedgerJob,
) -> Result<JobOutcome, JobFailure> {
    let actor = crate::Actor::agent(org, "ledger");
    let mut tx = state.store.begin(org).await.map_err(|e| JobFailure {
        error: CommandError::from(e),
        auth_snapshot: None,
    })?;
    let roles = crate::permissions::roles(&mut tx, &actor)
        .await
        .map_err(|e| JobFailure {
            error: CommandError::from(e),
            auth_snapshot: None,
        })?;
    let company = Cx::load_company(&mut tx, org, false)
        .await
        .map_err(|e| JobFailure {
            error: e,
            auth_snapshot: None,
        })?;
    let auth_snapshot = match job.kind.as_str() {
        // Credit reversals can target retired connections; never pause the
        // current active connection if an old connection rejects credentials.
        "reverse_credit_adjustment" => None,
        _ => match store::live_ledger_connection_read(&mut tx)
            .await
            .map_err(|e| JobFailure {
                error: CommandError::from(e),
                auth_snapshot: None,
            })? {
            Some(c) if c.auth_kind == "authorization_code" => {
                let creds = store::ledger_oauth::get_oauth_tokens(&mut tx, c.id)
                    .await
                    .map_err(|e| JobFailure {
                        error: CommandError::from(e),
                        auth_snapshot: None,
                    })?
                    .map(|t| t.credentials_sealed)
                    .unwrap_or(c.token_sealed);
                Some(AuthSnapshot {
                    connection_id: c.id,
                    token_sealed: creds,
                })
            }
            Some(c) => Some(AuthSnapshot {
                connection_id: c.id,
                token_sealed: c.token_sealed,
            }),
            None => None,
        },
    };
    let mut cx = Cx {
        company,
        card_updates: Default::default(),
        mail_after_commit: Vec::new(),
        ledger_oauth_revokes_after_commit: Vec::new(),
        people_preflight: super::people::Preflight::None,
        seat_after_commit: None,
        tx,
        roles,
        store: &state.store,
        org,
        actor: &actor,
        now: (state.clock)(),
        clock: &state.clock,
        events: Vec::new(),
        extraction_claim: None,
        bill_inputs: None,
        auto_pay_holds: None,
        rule_cache: None,
        preview: false,
        storage: state.storage.as_deref(),
        inbound_domain: state.inbound.as_ref().map(|i| i.domain.as_str()),
        extractor: state.extractor.as_deref(),
        reader_key_origin: state.reader_key_origin.as_deref(),
        bank: state.bank.as_deref(),
        nacha_vault: state.nacha_vault.as_deref(),
        auth: state.auth.as_deref(),
        ledger: state.ledger.as_deref(),
        ledger_oauth: &state.ledger_oauth,
        hosted: state.hosted,
        billing: state.billing.as_deref(),
        txt_resolver: state.txt_resolver.as_ref(),
        portal: state.portal.as_deref(),
        scanner: state.scanner.as_deref(),
        office_converter: state.office_converter.as_deref(),
        confirm: &state.confirm,
        app_state: state,
        suite: state.suite.as_deref(),
        directory: state.directory.as_deref(),
        membership_cache: &state.membership_cache,
    };
    let result = run_job(&mut cx, job).await;
    if matches!(result, Ok(JobOutcome::Done)) {
        store::finish_ledger_job(&mut cx.tx, job.id, cx.now)
            .await
            .map_err(|e| JobFailure {
                error: CommandError::from(e),
                auth_snapshot: auth_snapshot.clone(),
            })?;
    }
    let Cx { tx, .. } = cx;
    match result {
        Ok(outcome) => {
            tx.commit().await.map_err(|e| JobFailure {
                error: CommandError::from(anyhow::Error::from(e)),
                auth_snapshot,
            })?;
            Ok(outcome)
        }
        Err(error) => {
            // A recorded ledger refusal keeps its link row; anything
            // else rolls back, exactly as a command would.
            let finished = if error.persists() {
                tx.commit().await
            } else {
                tx.rollback().await
            };
            finished.map_err(|e| JobFailure {
                error: CommandError::from(anyhow::Error::from(e)),
                auth_snapshot: auth_snapshot.clone(),
            })?;
            Err(JobFailure {
                error,
                auth_snapshot,
            })
        }
    }
}

/// Pause queued posting work when the ledger refuses credentials (`needs_auth`)
/// instead of burning the 8-attempt refusal cap. Checks the credential
/// snapshot the job actually ran against so a stale failure from an old
/// connection or rotated key cannot pause a fresh connection.
pub async fn pause_on_auth_loss(
    state: &crate::AppState,
    org: Uuid,
    job_id: Uuid,
    snapshot: Option<&AuthSnapshot>,
    error: &str,
) -> anyhow::Result<()> {
    let now = (state.clock)();
    let actor = crate::Actor::agent(org, "ledger");
    let mut tx = state.store.begin(org).await?;
    let Some(snap) = snapshot else {
        store::fail_ledger_job(&mut tx, job_id, error, now, false).await?;
        tx.commit().await?;
        return Ok(());
    };
    match store::live_ledger_connection(&mut tx).await? {
        Some(conn) if conn.id == snap.connection_id => {
            let current_token = if conn.auth_kind == "authorization_code" {
                store::ledger_oauth::get_oauth_tokens(&mut tx, conn.id)
                    .await?
                    .map(|t| t.credentials_sealed)
                    .unwrap_or_else(|| conn.token_sealed.clone())
            } else {
                conn.token_sealed.clone()
            };
            if current_token == snap.token_sealed {
                if conn.status == "active"
                    && store::set_ledger_connection_needs_auth(&mut tx, conn.id).await?
                {
                    if conn.auth_kind == "authorization_code" {
                        store::ledger_oauth::mark_oauth_needs_auth(
                            &mut tx,
                            conn.id,
                            &current_token,
                            now,
                            "authorization_rejected",
                        )
                        .await?;
                    }
                    store::append_event(
                        &mut tx,
                        org,
                        "ledger.auth_lost",
                        Some(conn.id),
                        &actor.name,
                        &json!({
                            "connection_id": conn.id,
                            "provider": conn.provider,
                            "detail": error,
                        }),
                        now,
                    )
                    .await?;
                }
                store::pause_ledger_jobs_for_auth(&mut tx, job_id, error, now).await?;
            } else {
                // Same connection, but credentials were rotated while this job was
                // in flight: leave the fresh connection active and retry the job.
                store::defer_ledger_job(&mut tx, job_id, now, now).await?;
            }
        }
        _ => {
            // The connection was replaced or disconnected while this job was
            // in flight: leave any newer connection untouched and stop this job.
            store::stop_stale_ledger_job(
                &mut tx,
                job_id,
                "Ledger connection was replaced or disconnected",
                now,
            )
            .await?;
        }
    }
    tx.commit().await?;
    Ok(())
}

/// What a job did, for `execute_job` to record: posted, or not yet time
/// (a held bill's post waits without burning an attempt).
pub enum JobOutcome {
    Done,
    Defer,
}

async fn run_job(cx: &mut Cx<'_>, job: &store::LedgerJob) -> Result<JobOutcome, CommandError> {
    match job.kind.as_str() {
        "post_bill" => {
            let bill_id = job.bill_id.ok_or(CommandError::NotFound("job bill"))?;
            // In approval mode a held bill's post waits for the hold to
            // lift; anything earlier ends the job, and the approval or
            // signal that finishes the workflow queues a fresh one.
            if let Ok(connection) = connection_read(cx).await
                && connection.post_when == "approval"
            {
                let bill = store::get_bill_read(&mut cx.tx, bill_id)
                    .await?
                    .ok_or(CommandError::NotFound("bill"))?;
                match bill_posture(cx, &bill).await? {
                    Posture::Post => {}
                    Posture::Defer => return Ok(JobOutcome::Defer),
                    Posture::Drop => return Ok(JobOutcome::Done),
                }
            }
            let post_date = job
                .payload
                .get("post_date")
                .and_then(Value::as_str)
                .and_then(|s| s.parse().ok());
            post_bill_at(cx, bill_id, post_date).await?;
            Ok(JobOutcome::Done)
        }
        "post_credit_adjustment" => {
            post_credit_adjustment(cx, job.bill_id.ok_or(CommandError::NotFound("job bill"))?).await
        }
        "reverse_credit_adjustment" => {
            reverse_credit_adjustment(cx, job).await?;
            Ok(JobOutcome::Done)
        }
        "post_payment" => {
            if job.payload.get("outside").and_then(Value::as_bool) == Some(true) {
                post_outside_leg(cx, job).await?;
                Ok(JobOutcome::Done)
            } else {
                let payment_id = job
                    .payment_id
                    .ok_or(CommandError::NotFound("job payment"))?;
                post_payment(cx, PaymentId { payment_id }).await?;
                // The reference follows in the same job when it is known.
                let payment = store::get_payment(&mut cx.tx, payment_id)
                    .await?
                    .ok_or(CommandError::NotFound("payment"))?;
                if let Some(reference) = payment.transaction_id.clone() {
                    let connection = connection_read(cx).await?;
                    let link =
                        store::ledger_link_read(&mut cx.tx, connection.id, "payment", payment_id)
                            .await?;
                    if link.is_some_and(|l| l.bank_reference.as_deref() != Some(reference.as_str()))
                    {
                        set_bank_reference_now(cx, &connection, payment_id, &reference).await?;
                    }
                }
                Ok(JobOutcome::Done)
            }
        }
        "bank_reference" => {
            // Read the reference as it stands now: a newer one may have
            // arrived while this job waited, and an old payload must
            // never overwrite it.
            let payment_id = job
                .payment_id
                .ok_or(CommandError::NotFound("job payment"))?;
            let payment = store::get_payment(&mut cx.tx, payment_id)
                .await?
                .ok_or(CommandError::NotFound("payment"))?;
            let Some(reference) = payment.transaction_id.clone() else {
                return Ok(JobOutcome::Done);
            };
            let connection = connection_read(cx).await?;
            let link =
                store::ledger_link_read(&mut cx.tx, connection.id, "payment", payment_id).await?;
            if link.is_some_and(|l| l.bank_reference.as_deref() == Some(reference.as_str())) {
                return Ok(JobOutcome::Done);
            }
            set_bank_reference_now(cx, &connection, payment_id, &reference).await?;
            Ok(JobOutcome::Done)
        }
        other => Err(CommandError::Invalid(format!("unknown ledger job {other}"))),
    }
}

// ── Catalog sync and vendor links (ledger.sync, ledger.vendor_matches,
//    ledger.link_vendor) ────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SyncInput {}

/// Reads the ledger's accounts, periods, vendors and segments into the
/// cache that every post is checked against. Nothing is sent to the
/// ledger. A vendor is never linked here: `ledger.vendor_matches`
/// suggests, and a person links with `ledger.link_vendor`.
///
/// Uses the non-locking connection read so no row lock is held on
/// `ledger_connections` across the outbound catalog call or any OAuth refresh.
pub async fn sync(cx: &mut Cx<'_>, _input: SyncInput) -> Result<Value, CommandError> {
    let connection = store::live_ledger_connection_read(&mut cx.tx)
        .await?
        .ok_or_else(|| CommandError::Ledger {
            code: "needs_auth",
            detail: "Connect a ledger in Settings → Ledger before syncing.".into(),
        })?;
    if is_needs_auth(cx, &connection).await? {
        return Err(CommandError::Ledger {
            code: "needs_auth",
            detail: "Reconnect the ledger in Settings → Ledger before syncing.".into(),
        });
    }
    let catalog = {
        let adapter = adapter_for(cx, &connection).await?;
        adapter.get().catalog().await.map_err(ledger_error)?
    };
    let counts = write_catalog(cx, connection.id, &catalog).await?;
    let synced_currency = catalog
        .home_currency
        .as_deref()
        .map(str::trim)
        .filter(|c| c.len() == 3 && c.bytes().all(|b| b.is_ascii_uppercase()));
    let remote_capabilities = catalog
        .open_http_features
        .as_ref()
        .and_then(|f| serde_json::to_value(f).ok());
    store::set_catalog_synced(
        &mut cx.tx,
        connection.id,
        cx.now,
        catalog.entity_name.as_deref(),
        synced_currency,
        remote_capabilities.as_ref(),
    )
    .await?;
    let matches = vendor_matches_for(cx, &connection).await?;
    let summary = match_summary(&matches);
    cx.emit(
        "ledger.synced",
        connection.id,
        json!({ "counts": counts, "vendors": summary }),
    )
    .await?;
    Ok(json!({ "synced_at": cx.now, "counts": counts, "vendors": summary }))
}

async fn write_catalog(
    cx: &mut Cx<'_>,
    connection_id: Uuid,
    catalog: &payvy_ledger::Catalog,
) -> Result<Value, CommandError> {
    struct Row {
        id: String,
        name: String,
        inactive: bool,
        detail: Value,
    }
    let accounts: Vec<Row> = catalog
        .accounts
        .iter()
        .map(|a| Row {
            id: a.id.clone(),
            name: match &a.number {
                Some(n) => format!("{n} {}", a.name),
                None => a.name.clone(),
            },
            inactive: !a.active,
            detail: json!({
                "account_type": a.account_type,
                "sub_type": a.sub_type,
                "number": a.number,
                // Required segment types bind only while the books enforce them.
                "requires": if catalog.segmentation_enabled {
                    a.required_segment_type_ids.iter().map(|t| format!("segment_type:{t}")).collect::<Vec<_>>()
                } else {
                    Vec::new()
                },
            }),
        })
        .collect();
    let mut periods: Vec<Row> = catalog
        .periods
        .iter()
        .map(|p| Row {
            id: p.id.clone(),
            name: p.name.clone(),
            inactive: false,
            detail: json!({
                "start": p.start.to_string(),
                "end": p.end.to_string(),
                "status": p.status,
                "closed": p.status != "open",
            }),
        })
        .collect();
    // Nothing posts before the books start: a closed span up to that day.
    if let Some(start) = catalog.ledger_start_date
        && let Some(end) = start.pred_opt()
    {
        periods.push(Row {
            id: "ledger_start".into(),
            name: format!("Before the books start ({start})"),
            inactive: false,
            detail: json!({ "start": "1900-01-01", "end": end.to_string(), "closed": true }),
        });
    }
    let vendors: Vec<Row> = catalog
        .vendors
        .iter()
        .map(|v| Row {
            id: v.id.clone(),
            name: v.name.clone(),
            inactive: v.archived,
            detail: json!({
                "email": v.email,
                "ap_owner": v.ap_owner,
                "default_expense_account_id": v.default_expense_account_id,
                "external_source": v.external_source,
                "external_id": v.external_id,
                "currency": v.currency,
            }),
        })
        .collect();
    let segments: Vec<Row> = catalog
        .segments
        .iter()
        .map(|g| Row {
            id: g.id.clone(),
            name: g.name.clone(),
            inactive: !g.active,
            detail: json!({
                "type_id": g.type_id,
                "type_name": g.type_name,
                "code": g.code,
                "accepts_postings": g.accepts_postings,
            }),
        })
        .collect();
    let mut counts = serde_json::Map::new();
    for (kind, rows) in [
        ("account", &accounts),
        ("period", &periods),
        ("vendor", &vendors),
        ("segment", &segments),
    ] {
        let new: Vec<store::NewLedgerRecord<'_>> = rows
            .iter()
            .map(|r| store::NewLedgerRecord {
                connection_id,
                kind,
                external_id: &r.id,
                name: &r.name,
                parent_external_id: None,
                inactive: r.inactive,
                detail: &r.detail,
            })
            .collect();
        let (added, updated, retired) =
            store::sync_ledger_records(&mut cx.tx, cx.org, connection_id, kind, &new).await?;
        counts.insert(
            format!("{kind}s"),
            json!({ "total": rows.len(), "added": added, "updated": updated, "retired": retired }),
        );
    }
    Ok(Value::Object(counts))
}

/// A Payvy vendor and its ledger vendor: the link in force, or what
/// Payvy would suggest.
struct VendorMatch {
    vendor_id: Uuid,
    name: String,
    linked: Option<(String, String, bool)>,
    suggestion: Option<(String, String, &'static str)>,
}

/// Letters and digits only, lower case: "Allied Waste, Inc." and
/// "allied waste inc" are the same name.
fn name_key(name: &str) -> String {
    name.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

/// The ledger vendor carrying this Payvy vendor's id in another system, by
/// source and id together (never by id alone). VisiBooks writes Quarry's
/// vendor 9 as `quarry_vendor_9`, so that form matches as well as the bare id.
fn external_match<'a>(
    ids: &[(String, String)],
    records: &'a [store::LedgerRecord],
) -> Option<&'a store::LedgerRecord> {
    records.iter().find(|r| {
        let source = r.detail.get("external_source").and_then(Value::as_str);
        let id = r.detail.get("external_id").and_then(Value::as_str);
        let (Some(source), Some(id)) = (source, id) else {
            return false;
        };
        ids.iter()
            .any(|(s, x)| s == source && (id == x || id == format!("{s}_vendor_{x}")))
    })
}

async fn vendor_matches_for(
    cx: &mut Cx<'_>,
    connection: &store::LedgerConnection,
) -> Result<Vec<VendorMatch>, CommandError> {
    let records: Vec<store::LedgerRecord> = store::ledger_records(&mut cx.tx, connection.id)
        .await?
        .into_iter()
        .filter(|r| r.kind == "vendor")
        .collect();
    let live: Vec<store::LedgerRecord> = records.iter().filter(|r| !r.inactive).cloned().collect();
    let links = store::ledger_vendor_links(&mut cx.tx, connection.id).await?;
    let external = store::all_vendor_external_ids(&mut cx.tx).await?;
    let taken: Vec<&str> = links
        .iter()
        .filter(|l| l.status == "linked" || l.status == "posted")
        .filter_map(|l| l.external_id.as_deref())
        .collect();
    let mut out = Vec::new();
    for (vendor_id, name) in store::vendor_names(&mut cx.tx).await? {
        let linked = links
            .iter()
            .find(|l| l.payvy_id == vendor_id && (l.status == "linked" || l.status == "posted"))
            .and_then(|l| l.external_id.clone())
            .map(|id| {
                let record = records.iter().find(|r| r.external_id == id);
                (
                    id,
                    record.map(|r| r.name.clone()).unwrap_or_default(),
                    record.is_some_and(|r| r.inactive),
                )
            });
        let suggestion = if linked.is_some() {
            None
        } else {
            let ids: Vec<(String, String)> = external
                .iter()
                .filter(|(v, _, _)| *v == vendor_id)
                .map(|(_, s, x)| (s.clone(), x.clone()))
                .collect();
            let free: Vec<&store::LedgerRecord> = live
                .iter()
                .filter(|r| !taken.contains(&r.external_id.as_str()))
                .collect();
            let free_owned: Vec<store::LedgerRecord> = free.iter().map(|r| (*r).clone()).collect();
            if let Some(r) = external_match(&ids, &free_owned) {
                Some((r.external_id.clone(), r.name.clone(), "external_id"))
            } else {
                let key = name_key(&name);
                let same: Vec<&&store::LedgerRecord> = free
                    .iter()
                    .filter(|r| !key.is_empty() && name_key(&r.name) == key)
                    .collect();
                match same.as_slice() {
                    [one] => Some((one.external_id.clone(), one.name.clone(), "name")),
                    _ => None,
                }
            }
        };
        out.push(VendorMatch {
            vendor_id,
            name,
            linked,
            suggestion,
        });
    }
    Ok(out)
}

fn match_summary(matches: &[VendorMatch]) -> Value {
    let linked = matches.iter().filter(|m| m.linked.is_some()).count();
    let suggested = matches.iter().filter(|m| m.suggestion.is_some()).count();
    json!({
        "linked": linked,
        "suggested": suggested,
        "unmatched": matches.len() - linked - suggested,
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VendorMatches {}

pub async fn vendor_matches(cx: &mut Cx<'_>, _input: VendorMatches) -> Result<Value, CommandError> {
    let Some(connection) = store::live_ledger_connection(&mut cx.tx).await? else {
        return Ok(json!({ "connected": false, "vendors": [], "ledger_vendors": [] }));
    };
    let matches = vendor_matches_for(cx, &connection).await?;
    let records = store::ledger_records(&mut cx.tx, connection.id).await?;
    let links = store::ledger_vendor_links(&mut cx.tx, connection.id).await?;
    let ledger_vendors: Vec<Value> = records
        .iter()
        .filter(|r| r.kind == "vendor" && !r.inactive)
        .map(|r| {
            let linked_to = links
                .iter()
                .find(|l| {
                    l.external_id.as_deref() == Some(r.external_id.as_str())
                        && (l.status == "linked" || l.status == "posted")
                })
                .map(|l| l.payvy_id);
            json!({ "external_id": r.external_id, "name": r.name, "linked_to": linked_to })
        })
        .collect();
    Ok(json!({
        "connected": true,
        "synced_at": connection.catalog_synced_at,
        "summary": match_summary(&matches),
        "vendors": matches.iter().map(|m| json!({
            "vendor_id": m.vendor_id,
            "name": m.name,
            "linked": m.linked.as_ref().map(|(id, name, archived)| json!({ "external_id": id, "name": name, "archived": archived })),
            "suggestion": m.suggestion.as_ref().map(|(id, name, reason)| json!({ "external_id": id, "name": name, "reason": reason })),
        })).collect::<Vec<_>>(),
        "ledger_vendors": ledger_vendors,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LinkVendor {
    vendor_id: Uuid,
    /// The ledger vendor's id, or null to remove the link.
    external_id: Option<String>,
}

/// A person says which ledger vendor a Payvy vendor's bills post to. The
/// contact must be in the synced catalog and not archived, and not linked to
/// another vendor. Once a bill of the vendor is posted, the link stays:
/// its payments must name the same contact as the bill.
pub async fn link_vendor(cx: &mut Cx<'_>, input: LinkVendor) -> Result<Value, CommandError> {
    let connection = store::live_ledger_connection(&mut cx.tx)
        .await?
        .ok_or_else(|| CommandError::Ledger {
            code: "needs_auth",
            detail: "Connect a ledger in Settings → Ledger first.".into(),
        })?;
    let vendor = store::get_vendor(&mut cx.tx, input.vendor_id)
        .await?
        .ok_or(CommandError::NotFound("vendor"))?;
    let wanted = input
        .external_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let links = store::ledger_vendor_links(&mut cx.tx, connection.id).await?;
    let live = |l: &&store::LedgerLink| l.status == "linked" || l.status == "posted";
    let current = links
        .iter()
        .filter(live)
        .find(|l| l.payvy_id == vendor.id)
        .and_then(|l| l.external_id.clone());
    if current == wanted {
        return Err(CommandError::Conflict(match &wanted {
            Some(id) => format!("{} is already linked to ledger vendor {id}", vendor.name),
            None => format!("{} has no ledger vendor to unlink", vendor.name),
        }));
    }
    let records = store::ledger_records(&mut cx.tx, connection.id).await?;
    let record = match &wanted {
        Some(id) => {
            let record = records
                .iter()
                .find(|r| r.kind == "vendor" && &r.external_id == id)
                .ok_or_else(|| {
                    CommandError::Invalid(format!(
                        "ledger vendor {id} isn't in the synced catalog; run ledger.sync"
                    ))
                })?;
            if record.inactive {
                return Err(CommandError::Invalid(format!(
                    "ledger vendor {id} ({}) is archived",
                    record.name
                )));
            }
            if let Some(other) = links
                .iter()
                .filter(live)
                .find(|l| l.external_id.as_deref() == Some(id) && l.payvy_id != vendor.id)
            {
                return Err(CommandError::Conflict(format!(
                    "ledger vendor {id} ({}) is already linked to another vendor ({})",
                    record.name, other.payvy_id
                )));
            }
            Some(record)
        }
        None => None,
    };
    if current.is_some() {
        let posted = store::vendor_posted_bills(&mut cx.tx, connection.id, vendor.id).await?;
        if posted > 0 {
            return Err(CommandError::Conflict(format!(
                "{} has {posted} bill(s) posted under ledger vendor {}; their payments must post to the same vendor, so the link can't change",
                vendor.name,
                current.as_deref().unwrap_or_default()
            )));
        }
    }
    store::put_ledger_link(
        &mut cx.tx,
        cx.org,
        &store::PutLedgerLink {
            connection_id: connection.id,
            entity: "vendor",
            payvy_id: vendor.id,
            external_id: wanted.as_deref(),
            external_key: &payvy_ledger::vendor_key(vendor.id),
            status: if wanted.is_some() { "linked" } else { "voided" },
            error_code: None,
            error_detail: None,
            request_hash: None,
            posted_at: None,
        },
    )
    .await?;
    let payload = json!({
        "vendor_id": vendor.id,
        "vendor": vendor.name,
        "external_id": wanted,
        "ledger_vendor": record.map(|r| r.name.clone()),
        "previous": current,
    });
    cx.emit(
        if wanted.is_some() {
            "ledger.vendor_linked"
        } else {
            "ledger.vendor_unlinked"
        },
        vendor.id,
        payload.clone(),
    )
    .await?;
    Ok(payload)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

    #[test]
    fn resolved_hostname_refuses_private_loopback_and_empty_answers() {
        let public = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34)), 443);
        let private = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 5)), 443);
        let metadata = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254)), 443);
        let mapped = SocketAddr::new(
            IpAddr::V6(Ipv6Addr::new(0, 0, 0, 0, 0, 0xffff, 0xc0a8, 0x0101)),
            443,
        );
        let loopback = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 443);

        // Empty DNS answer fails closed.
        let err = check_resolved_addresses("books.example", vec![], true).unwrap_err();
        assert!(err.to_string().contains("could not be resolved"), "{err}");

        // Any private/metadata/mapped address in the answer set fails closed,
        // even when a public IP is listed first.
        for bad in [private, metadata, mapped] {
            let err =
                check_resolved_addresses("rebind.example", vec![public, bad], true).unwrap_err();
            assert!(err.to_string().contains("private"), "{bad}: {err}");
        }

        // Loopback is refused when allow_loopback is false (release builds).
        let err = check_resolved_addresses("local.example", vec![loopback], false).unwrap_err();
        assert!(err.to_string().contains("loopback"), "{err}");

        // Public address succeeds and pins the exact checked SocketAddr.
        let pinned = check_resolved_addresses("books.example", vec![public], false).unwrap();
        assert_eq!(pinned, public);
    }

    #[tokio::test]
    async fn resolve_origin_fails_closed_on_dns_lookup_failure() {
        let err = resolve_origin("https://nonexistent.invalid")
            .await
            .unwrap_err();
        assert!(err.to_string().contains("could not be resolved"), "{err}");
    }
}
