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
/// check number, a last four) passes; a number typed there never
/// leaves. Numbers are counted across digit groups joined by single
/// spaces or hyphens ("4111 1111 1111 1111", "0001 2345 6789"): a
/// sequence of two or more groups with eight or more digits in total
/// is redacted whole, as is a single group of five or more digits.
fn redact_reference(s: &str) -> String {
    let chars: Vec<char> = s.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < chars.len() {
        if !chars[i].is_ascii_digit() {
            out.push(chars[i]);
            i += 1;
            continue;
        }
        // One sequence: digit groups joined by a single space or hyphen.
        let start = i;
        let mut groups = 0usize;
        let mut digits = 0usize;
        let mut end = i;
        loop {
            let group_start = end;
            while end < chars.len() && chars[end].is_ascii_digit() {
                end += 1;
            }
            groups += 1;
            digits += end - group_start;
            // A single space or hyphen followed by a digit continues it.
            if end + 1 < chars.len()
                && (chars[end] == ' ' || chars[end] == '-')
                && chars[end + 1].is_ascii_digit()
            {
                end += 1;
                continue;
            }
            break;
        }
        if (groups >= 2 && digits >= 8) || (groups == 1 && digits >= 5) {
            out.push_str("[number]");
        } else {
            out.extend(&chars[start..end]);
        }
        i = end;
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
    // Whether the feature is in play for this payment at all. When it
    // is not (company off and the vendor follows it, or never while
    // off), nothing is written: no row, no event, not even for a
    // person's opt-out (there was nothing to opt out of).
    let in_play = settings.enabled || vendor.remittance_mode == "always";
    if let Some(by) = suppressed_by {
        if !in_play {
            return Ok(());
        }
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
            if !in_play {
                return Ok(());
            }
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

/// One remittance for a whole payment group, queued when the bank
/// reports the group sent. Anchored on the first bill for the existing
/// per-bill reads; the email lists every invoice in the group.
pub async fn enqueue_group(
    cx: &mut Cx<'_>,
    group: &store::PaymentGroup,
    lines: &[(Bill, payvy_domain::Cents)],
) -> Result<(), CommandError> {
    let Some((anchor, _)) = lines.first() else {
        return Ok(());
    };
    let settings = store::remittance_settings(&mut cx.tx, cx.org).await?;
    let vendor = store::get_vendor(&mut cx.tx, group.vendor_id)
        .await?
        .ok_or(CommandError::NotFound("vendor"))?;
    let in_play = settings.enabled || vendor.remittance_mode == "always";
    let memo = {
        let numbers: Vec<&str> = lines
            .iter()
            .map(|(b, _)| b.invoice_number.as_str())
            .collect();
        format!("Invoices {}", numbers.join(", "))
    };
    if let Some(by) = group.remittance_suppressed_by.as_deref() {
        if !in_play {
            return Ok(());
        }
        let email = vendor.remittance_email.clone().unwrap_or_default();
        return insert_group_row(
            cx,
            group,
            anchor,
            &vendor,
            "cancelled",
            &email,
            Some("opted_out"),
            Some(by),
            &memo,
        )
        .await;
    }
    match eligibility(settings.enabled, &vendor) {
        Ok(email) => {
            insert_group_row(
                cx, group, anchor, &vendor, "queued", &email, None, None, &memo,
            )
            .await
        }
        Err(reason) => {
            if !in_play {
                return Ok(());
            }
            insert_group_row(
                cx,
                group,
                anchor,
                &vendor,
                "cancelled",
                "",
                Some(reason),
                None,
                &memo,
            )
            .await
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn insert_group_row(
    cx: &mut Cx<'_>,
    group: &store::PaymentGroup,
    anchor: &Bill,
    vendor: &store::Vendor,
    status: &str,
    email: &str,
    reason: Option<&str>,
    suppressed_by: Option<&str>,
    memo: &str,
) -> Result<(), CommandError> {
    let row = store::NewRemittance {
        id: Uuid::new_v4(),
        kind: "bank",
        source_id: group.id,
        payment_id: None,
        bill_id: anchor.id,
        vendor_id: vendor.id,
        email,
        bank_memo: Some(memo),
        suppressed_by,
        status,
        reason,
        now: cx.now,
        group_id: Some(group.id),
    };
    if store::insert_remittance(&mut cx.tx, cx.org, &row).await? {
        cx.emit(
            if status == "queued" {
                "remittance.queued"
            } else {
                "remittance.not_sent"
            },
            anchor.id,
            json!({ "remittance_id": row.id, "bill_id": anchor.id, "group_id": group.id,
                    "kind": "bank", "email": if status == "queued" { email } else { "" },
                    "reason": reason, "suppressed_by": suppressed_by }),
        )
        .await?;
    }
    Ok(())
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
        group_id: None,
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
    let group = match r.group_id {
        Some(gid) => Some(
            store::get_payment_group(&mut cx.tx, gid)
                .await?
                .ok_or(CommandError::NotFound("payment group"))?,
        ),
        None => None,
    };
    let still_paid = match r.kind.as_str() {
        "bank" if group.is_some() => group.as_ref().is_some_and(|g| g.status == "sent"),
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
        "bank" if group.is_some() => {
            let g = group.as_ref().unwrap();
            (
                bill.paid_on.unwrap_or(bill.invoice_date),
                g.method.clone(),
                None,
                None,
            )
        }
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
                    .map(|t| cx.date_of(t))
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
    let paid_cents = match (&group, r.kind.as_str()) {
        (Some(g), "bank") => g.amount_cents,
        (_, "bank") => store::get_payment(&mut cx.tx, r.payment_id.unwrap_or(r.source_id))
            .await?
            .map_or(bill.amount_cents, |p| p.amount_cents),
        _ => {
            super::bills::payable(cx, bill.id, bill.amount_cents)
                .await?
                .payable_cents
        }
    };
    // For a group: every invoice in it, with what was paid of it.
    let mut group_lines: Vec<(
        String,
        chrono::NaiveDate,
        payvy_domain::Cents,
        payvy_domain::Cents,
    )> = Vec::new();
    if let Some(g) = &group {
        for member in store::payment_group_members(&mut cx.tx, g.id).await? {
            let b = store::get_bill(&mut cx.tx, member.bill_id)
                .await?
                .ok_or(CommandError::NotFound("bill"))?;
            group_lines.push((
                b.invoice_number.clone(),
                b.invoice_date,
                member.amount_cents,
                b.amount_cents,
            ));
        }
    }
    let group_invoices: Vec<crate::emails::GroupInvoice<'_>> = group_lines
        .iter()
        .map(
            |(number, date, paid, invoiced)| crate::emails::GroupInvoice {
                number: number.as_str(),
                date: *date,
                paid_cents: *paid,
                invoiced_cents: *invoiced,
            },
        )
        .collect();
    let dispute = store::counting_for_bill(&mut cx.tx, bill.id)
        .await?
        .map(|d| (bill.amount_cents, d.disputed_cents, d.reason));
    let mail = crate::emails::remittance(&crate::emails::Remittance {
        to: &r.email,
        reply_to: settings.reply_to.as_deref(),
        kind: &r.kind,
        company: &company.name,
        vendor: &vendor.name,
        amount_cents: paid_cents,
        method: &method,
        on,
        invoice_number: &bill.invoice_number,
        invoice_date: bill.invoice_date,
        bill_memo: bill.memo.as_deref(),
        bank_memo: r.bank_memo.as_deref(),
        card_last_four: card_last_four.as_deref(),
        reference: reference.as_deref(),
        dispute: if group.is_some() {
            None
        } else {
            dispute
                .as_ref()
                .map(|(inv, withheld, reason)| (*inv, *withheld, reason.as_str()))
        },
        invoices: if group.is_some() {
            Some(group_invoices.as_slice())
        } else {
            None
        },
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

#[cfg(test)]
mod tests {
    use super::redact_reference;

    #[test]
    fn grouped_numbers_are_redacted_and_short_ones_pass() {
        assert_eq!(redact_reference("4111 1111 1111 1111"), "[number]");
        assert_eq!(redact_reference("4111-1111-1111-1111"), "[number]");
        assert_eq!(
            redact_reference("acct 0001 2345 6789 end"),
            "acct [number] end"
        );
        assert_eq!(redact_reference("routing 123456789"), "routing [number]");
        assert_eq!(redact_reference("Check 1042"), "Check 1042");
        assert_eq!(
            redact_reference("Check 1042 on 12/02"),
            "Check 1042 on 12/02"
        );
        assert_eq!(redact_reference("Conf 88213"), "Conf [number]");
        assert_eq!(redact_reference("paid in full"), "paid in full");
    }
}
