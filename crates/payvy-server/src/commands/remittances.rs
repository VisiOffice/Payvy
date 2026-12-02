//! Remittance emails to vendors: one durable outbox row per payment,
//! however it was made, with the same discipline as workflow notices.
//! Claim before the non-idempotent email call; uncertain sends are
//! never replayed; eligibility is rechecked immediately before claiming.

use super::{CommandError, Cx};
use crate::mailer::DeliveryFailure;
use chrono::Duration;
use payvy_store::{self as store, Bill, Remittance, Vendor};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Empty {}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Configure {
    enabled: bool,
    /// The company's reply-to address; null or omitted clears it.
    reply_to: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BillInput {
    bill_id: Uuid,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Deliver {
    remittance_id: Uuid,
}

/// The strictest address check the code already uses (a sign-in
/// address must reach a real domain): one @, a non-empty local part,
/// and a dot in the domain.
/// What a typed payment reference may show a vendor: a short run (a
/// check number, a last four) passes; a longer digit run — an account
/// or card number typed there — never leaves. (payvy_pay's
/// redact_numbers would also take the check number.)
fn redact_reference(s: &str) -> String {
    let mut out = String::new();
    let mut run = String::new();
    for ch in s.chars().chain(std::iter::once('\0')) {
        if ch.is_ascii_digit() {
            run.push(ch);
            continue;
        }
        if run.len() >= 5 {
            out.push_str("[number]");
        } else {
            out.push_str(&run);
        }
        run.clear();
        if ch != '\0' {
            out.push(ch);
        }
    }
    out
}

fn valid_email(raw: &str) -> Option<String> {
    let email = raw.trim().to_lowercase();
    if email.len() > 320
        || email.contains(char::is_whitespace)
        || email.chars().any(char::is_control)
    {
        return None;
    }
    let (local, domain) = email.split_once('@')?;
    if local.is_empty() || !domain.contains('.') {
        return None;
    }
    Some(email)
}

fn sender(cx: &Cx<'_>) -> &'static str {
    match cx.auth {
        None => "unconfigured",
        Some(a) if a.mailer.is_log() => "log",
        Some(_) => "email",
    }
}

pub async fn settings(cx: &mut Cx<'_>, _: Empty) -> Result<Value, CommandError> {
    let s = store::remittance_settings(&mut cx.tx, cx.org).await?;
    Ok(json!({
        "settings": { "enabled": s.enabled, "reply_to": s.reply_to,
                      "updated_at": s.updated_at, "updated_by": s.updated_by },
        "sender": sender(cx),
    }))
}

pub async fn configure(cx: &mut Cx<'_>, input: Configure) -> Result<Value, CommandError> {
    let reply_to = match &input.reply_to {
        None => None,
        Some(raw) => Some(
            valid_email(raw.as_str())
                .ok_or_else(|| CommandError::Invalid("reply_to isn't an email address".into()))?,
        ),
    };
    store::lock_organization(&mut cx.tx, cx.org).await?;
    let old = store::remittance_settings(&mut cx.tx, cx.org).await?;
    if old.enabled == input.enabled && old.reply_to == reply_to {
        return Err(CommandError::Conflict(
            "remittance settings are already the same".into(),
        ));
    }
    store::set_remittance_settings(
        &mut cx.tx,
        cx.org,
        input.enabled,
        reply_to.as_deref(),
        cx.now,
        &cx.actor.name,
    )
    .await?;
    cx.emit(
        "remittance.settings_changed",
        cx.org,
        json!({
            "from": { "enabled": old.enabled, "reply_to": old.reply_to },
            "to": { "enabled": input.enabled, "reply_to": reply_to },
        }),
    )
    .await?;
    settings(cx, Empty {}).await
}

pub async fn list(cx: &mut Cx<'_>, input: BillInput) -> Result<Value, CommandError> {
    store::get_bill(&mut cx.tx, input.bill_id)
        .await?
        .ok_or(CommandError::NotFound("bill"))?;
    Ok(json!({ "remittances": store::remittance_history(&mut cx.tx, input.bill_id).await? }))
}

/// The address a remittance would go to right now, or the reason none
/// will go: evaluated at enqueue and again immediately before claiming.
fn eligibility(settings_enabled: bool, vendor: &Vendor) -> Result<String, &'static str> {
    if vendor.remittance_mode == "never" {
        return Err("vendor_never");
    }
    if vendor.remittance_mode != "always" && !settings_enabled {
        return Err("company_off");
    }
    vendor.remittance_email.clone().ok_or("no_address")
}

/// Enqueue the one remittance for a payment that has just been recorded
/// paid, in the same transaction. A no-op when a row for this payment
/// already exists, whatever is refreshed or replayed later.
#[allow(clippy::too_many_arguments)]
pub async fn enqueue(
    cx: &mut Cx<'_>,
    bill: &Bill,
    kind: &str,
    source_id: Uuid,
    payment_id: Option<Uuid>,
    bank_memo: Option<&str>,
    suppressed_by: Option<&str>,
) -> Result<(), CommandError> {
    let settings = store::remittance_settings(&mut cx.tx, cx.org).await?;
    let vendor = store::get_vendor(&mut cx.tx, bill.vendor_id)
        .await?
        .ok_or(CommandError::NotFound("vendor"))?;
    if let Some(by) = suppressed_by {
        let email = vendor.remittance_email.clone().unwrap_or_default();
        return insert(
            cx,
            bill,
            kind,
            source_id,
            payment_id,
            bank_memo,
            Some(by),
            vendor,
            "cancelled",
            &email,
            Some("opted_out"),
        )
        .await;
    }
    match eligibility(settings.enabled, &vendor) {
        Ok(email) => {
            insert(
                cx, bill, kind, source_id, payment_id, bank_memo, None, vendor, "queued", &email,
                None,
            )
            .await
        }
        Err(reason) => {
            insert(
                cx,
                bill,
                kind,
                source_id,
                payment_id,
                bank_memo,
                None,
                vendor,
                "cancelled",
                "",
                Some(reason),
            )
            .await
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn insert(
    cx: &mut Cx<'_>,
    bill: &Bill,
    kind: &str,
    source_id: Uuid,
    payment_id: Option<Uuid>,
    bank_memo: Option<&str>,
    suppressed_by: Option<&str>,
    vendor: Vendor,
    status: &str,
    email: &str,
    reason: Option<&str>,
) -> Result<(), CommandError> {
    let row = store::NewRemittance {
        id: Uuid::new_v4(),
        kind,
        source_id,
        payment_id,
        bill_id: bill.id,
        vendor_id: vendor.id,
        email,
        bank_memo,
        suppressed_by,
        status,
        reason,
        now: cx.now,
    };
    if store::insert_remittance(&mut cx.tx, cx.org, &row).await? {
        cx.emit(
            if status == "queued" {
                "remittance.queued"
            } else {
                "remittance.not_sent"
            },
            bill.id,
            json!({ "remittance_id": row.id, "bill_id": bill.id, "payment": source_id,
                    "kind": kind, "email": if status == "queued" { email } else { "" },
                    "reason": reason, "suppressed_by": suppressed_by }),
        )
        .await?;
    }
    Ok(())
}

async fn finish(
    cx: &mut Cx<'_>,
    r: &Remittance,
    status: &str,
    reason: Option<&str>,
    retry: Option<chrono::DateTime<chrono::Utc>>,
) -> Result<Value, CommandError> {
    store::finish_remittance(&mut cx.tx, r.id, status, reason, (cx.clock)(), retry).await?;
    cx.emit(
        "remittance.delivery",
        r.bill_id,
        json!({ "remittance_id": r.id, "kind": r.kind, "status": status, "reason": reason }),
    )
    .await?;
    Ok(json!({ "remittance": store::remittance_get(&mut cx.tx, r.id).await? }))
}

pub async fn deliver(cx: &mut Cx<'_>, input: Deliver) -> Result<Value, CommandError> {
    let r = store::remittance_get(&mut cx.tx, input.remittance_id)
        .await?
        .ok_or(CommandError::NotFound("remittance"))?;
    if r.status == "sending" {
        let r = store::remittance_lock(&mut cx.tx, r.id)
            .await?
            .ok_or(CommandError::NotFound("remittance"))?;
        if r.attempted_at
            .is_some_and(|t| t + Duration::minutes(5) <= cx.now)
        {
            return finish(cx, &r, "unknown", Some("interrupted_send"), None).await;
        }
        return Err(CommandError::Conflict(
            "remittance is already being delivered".into(),
        ));
    }
    let bill = store::get_bill(&mut cx.tx, r.bill_id)
        .await?
        .ok_or(CommandError::NotFound("bill"))?;
    let vendor = store::get_vendor(&mut cx.tx, r.vendor_id)
        .await?
        .ok_or(CommandError::NotFound("vendor"))?;
    let settings = store::remittance_settings(&mut cx.tx, cx.org).await?;
    let r = store::remittance_lock(&mut cx.tx, r.id)
        .await?
        .ok_or(CommandError::NotFound("remittance"))?;
    if r.status != "queued" || r.next_attempt_at > cx.now {
        return Err(CommandError::Conflict(
            "remittance is not due for delivery".into(),
        ));
    }

    // Recheck everything that was true at enqueue, immediately before
    // claiming: the switch, the override, the address, and that the
    // payment is still paid the way this row says it was.
    let still_paid = match r.kind.as_str() {
        "bank" => match r.payment_id {
            Some(pid) => store::get_payment(&mut cx.tx, pid)
                .await?
                .is_some_and(|p| p.status == "sent"),
            None => false,
        },
        "card" => {
            bill.state == payvy_domain::bills::State::Paid
                && store::cards::get_charge(&mut cx.tx, r.source_id)
                    .await?
                    .is_some_and(|c| c.status == "posted")
        }
        _ => bill.state == payvy_domain::bills::State::Paid,
    };
    let cancel: Option<&'static str> = if !still_paid {
        Some("payment_not_sent")
    } else {
        match eligibility(settings.enabled, &vendor) {
            Ok(current) if current == r.email => None,
            Ok(_) => Some("address_changed"),
            Err(reason) => Some(reason),
        }
    };
    if let Some(reason) = cancel {
        return finish(cx, &r, "cancelled", Some(reason), None).await;
    }

    let auth = cx.auth.ok_or(CommandError::NotConfigured(
        "configure PAYVY_PUBLIC_URL and an email sender first",
    ))?;
    let company = store::organization(&mut cx.tx, cx.org)
        .await?
        .ok_or(CommandError::NotFound("organization"))?;
    // The reference a person typed is redacted before it can leave
    // (an account or card number typed there must never reach a
    // vendor); the bank's and the charge's own ids are never loaded
    // for the mail at all.
    let (on, method, card_last_four, reference) = match r.kind.as_str() {
        "bank" => {
            let p = store::get_payment(&mut cx.tx, r.payment_id.unwrap_or(r.source_id))
                .await?
                .ok_or(CommandError::NotFound("payment"))?;
            (
                bill.paid_on.unwrap_or(bill.invoice_date),
                bill.paid_method.clone().unwrap_or(p.method),
                None,
                None,
            )
        }
        "card" => {
            let c = store::cards::get_charge(&mut cx.tx, r.source_id)
                .await?
                .ok_or(CommandError::NotFound("card charge"))?;
            (
                c.posted_at
                    .map(|t| t.date_naive())
                    .unwrap_or(bill.paid_on.unwrap_or(bill.invoice_date)),
                "card".to_string(),
                Some(c.last_four),
                None,
            )
        }
        _ => (
            bill.paid_on.unwrap_or(bill.invoice_date),
            bill.paid_method.clone().unwrap_or_else(|| "other".into()),
            None,
            bill.paid_reference.as_deref().map(redact_reference),
        ),
    };
    let mail = crate::emails::remittance(&crate::emails::Remittance {
        to: &r.email,
        reply_to: settings.reply_to.as_deref(),
        kind: &r.kind,
        company: &company.name,
        vendor: &vendor.name,
        amount_cents: bill.amount_cents,
        method: &method,
        on,
        invoice_number: &bill.invoice_number,
        invoice_date: bill.invoice_date,
        bill_memo: bill.memo.as_deref(),
        bank_memo: r.bank_memo.as_deref(),
        card_last_four: card_last_four.as_deref(),
        reference: reference.as_deref(),
    });
    if cx.preview {
        return Ok(json!({ "remittance": r, "subject": mail.subject, "would_send": true }));
    }
    store::claim_remittance(&mut cx.tx, r.id, cx.now).await?;
    cx.emit(
        "remittance.sending",
        r.bill_id,
        json!({ "remittance_id": r.id, "attempt": r.attempts + 1 }),
    )
    .await?;
    let next = cx.store.begin(cx.org).await?;
    let previous = std::mem::replace(&mut cx.tx, next);
    previous.commit().await.map_err(anyhow::Error::from)?;
    // No locks across HTTP.
    let result = auth.mailer.deliver(mail).await;
    let current = store::remittance_lock(&mut cx.tx, r.id)
        .await?
        .ok_or(CommandError::NotFound("remittance"))?;
    if current.status != "sending" {
        return Err(CommandError::Conflict(
            "delivery has already been settled".into(),
        ));
    }
    let (status, reason, retry) = match result {
        Ok(()) => (
            if auth.mailer.is_log() {
                "logged"
            } else {
                "sent"
            },
            None,
            None,
        ),
        Err(DeliveryFailure::RateLimited) if current.attempts < 5 => (
            "queued",
            Some("rate_limited"),
            Some((cx.clock)() + Duration::minutes(1_i64 << current.attempts)),
        ),
        Err(DeliveryFailure::RateLimited) => ("failed", Some("rate_limit_exhausted"), None),
        Err(DeliveryFailure::Refused) => ("failed", Some("provider_refused"), None),
        Err(DeliveryFailure::Uncertain) => ("unknown", Some("provider_uncertain"), None),
    };
    finish(cx, &current, status, reason, retry).await
}
