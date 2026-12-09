//! NACHA batch ACH file export connection and immutable vendor recipients.
//!
//! Vendor bank account numbers and originator IDs are sealed via the server's
//! [`BankVault`](crate::secrets::BankVault) (`PAYVY_NACHA_KEY`) before hitting
//! Postgres, and are never returned in a result, event, error, or log.

use std::collections::HashMap;

use chrono::{DateTime, Datelike, Duration, NaiveDate, NaiveTime, Utc, Weekday};
use payvy_domain::Cents;
use payvy_domain::bills::State;
use payvy_domain::nacha::{
    self, AccountType, BatchStatus, DEFAULT_ENTRY_DESCRIPTION, Entry, FileRequest, LineEnding,
    MAX_BATCH_ENTRIES, NachaError, OffsetAccount, Originator, SecCode,
};
use payvy_store::{self as store, NewConnection, NewPayee, NewPayment, PaymentUpdate};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::{CommandError, Cx, bank, bills};

impl From<NachaError> for CommandError {
    fn from(e: NachaError) -> Self {
        CommandError::Invalid(e.to_string())
    }
}

pub(crate) fn imm_origin_purpose(connection_id: Uuid) -> String {
    format!("nacha_imm_origin:{connection_id}")
}

pub(crate) fn company_id_purpose(connection_id: Uuid) -> String {
    format!("nacha_company_id:{connection_id}")
}

pub(crate) fn offset_purpose(connection_id: Uuid) -> String {
    format!("nacha_offset:{connection_id}")
}

pub(crate) fn recipient_purpose(recipient_id: Uuid) -> String {
    format!("nacha_recipient:{recipient_id}")
}

pub(crate) fn batch_file_purpose(batch_id: Uuid) -> String {
    format!("nacha_batch:{batch_id}")
}

/// US Eastern (America/New_York) local date and time for `utc`.
///
/// Follows US DST rules (2007+): EDT (UTC-4) from 2nd Sunday of March 07:00 UTC
/// until 1st Sunday of November 06:00 UTC; EST (UTC-5) otherwise.
pub(crate) fn us_eastern(utc: DateTime<Utc>) -> (NaiveDate, NaiveTime) {
    let year = utc.year();
    let dst_start = nth_sunday_utc(year, 3, 2, 7);
    let dst_end = nth_sunday_utc(year, 11, 1, 6);
    let offset_hours = if utc >= dst_start && utc < dst_end {
        -4
    } else {
        -5
    };
    let shifted = utc + Duration::hours(offset_hours);
    (shifted.date_naive(), shifted.time())
}

fn nth_sunday_utc(year: i32, month: u32, n: u32, utc_hour: u32) -> DateTime<Utc> {
    let first = NaiveDate::from_ymd_opt(year, month, 1).expect("valid month start");
    let days_to_sun = (7 + Weekday::Sun.num_days_from_monday() as i64
        - first.weekday().num_days_from_monday() as i64)
        % 7;
    let date = first + Duration::days(days_to_sun + i64::from(n - 1) * 7);
    let dt = date
        .and_hms_opt(utc_hour, 0, 0)
        .expect("valid DST transition time");
    DateTime::from_naive_utc_and_offset(dt, Utc)
}

pub(super) struct ConnectNacha<'a> {
    pub bank_name: Option<&'a str>,
    pub destination_routing: Option<&'a str>,
    pub odfi_routing: Option<&'a str>,
    pub immediate_origin: Option<&'a str>,
    pub company_id: Option<&'a str>,
    pub company_name: Option<&'a str>,
    pub entry_description: Option<&'a str>,
    pub default_sec_code: Option<&'a str>,
    pub line_ending: Option<&'a str>,
    pub balanced: bool,
    pub offset_routing: Option<&'a str>,
    pub offset_account: Option<&'a str>,
    pub offset_account_type: Option<&'a str>,
    pub include_addenda: bool,
}

/// Connects a NACHA batch ACH file-export originator as the company's live
/// paying connection (`provider = "nacha"`, `mode = "file_export"`).
pub(super) async fn connect(
    cx: &mut Cx<'_>,
    input: ConnectNacha<'_>,
) -> Result<Value, CommandError> {
    let vault = cx.nacha_vault()?;

    let bank_name = nacha::validate_ascii_name(input.bank_name.unwrap_or(""), "bank_name", 23)?;
    let destination_routing = nacha::validate_routing(input.destination_routing.unwrap_or(""))?;
    let odfi_routing = match input.odfi_routing.map(str::trim).filter(|s| !s.is_empty()) {
        Some(r) => nacha::validate_routing(r)?,
        None => destination_routing,
    };
    let immediate_origin =
        nacha::validate_immediate_origin(input.immediate_origin.unwrap_or(""), "immediate_origin")?;
    let company_id = match input.company_id.filter(|s| !s.trim().is_empty()) {
        Some(c) => nacha::validate_company_id(c, "company_id")?,
        None => immediate_origin.clone(),
    };
    let company_name =
        nacha::validate_ascii_name(input.company_name.unwrap_or(""), "company_name", 16)?;
    let entry_description = match input
        .entry_description
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(d) => nacha::validate_ascii_name(d, "entry_description", 10)?.to_ascii_uppercase(),
        None => DEFAULT_ENTRY_DESCRIPTION.to_owned(),
    };
    let default_sec = match input.default_sec_code {
        None => SecCode::Ccd,
        Some(s) => SecCode::parse(s)
            .ok_or_else(|| CommandError::Invalid("default_sec_code must be CCD or PPD".into()))?,
    };
    let line_ending = match input.line_ending {
        None => LineEnding::CrLf,
        Some(s) => LineEnding::parse(s)
            .ok_or_else(|| CommandError::Invalid("line_ending must be crlf or lf".into()))?,
    };

    let offset = if input.balanced {
        let routing = nacha::validate_routing(input.offset_routing.unwrap_or(""))?;
        let account = nacha::validate_account(input.offset_account.unwrap_or(""))?;
        let account_type =
            AccountType::parse(input.offset_account_type.unwrap_or("")).ok_or_else(|| {
                CommandError::Invalid(
                    "offset_account_type must be checking or savings when balanced is true".into(),
                )
            })?;
        Some((routing, account, account_type))
    } else {
        None
    };

    // NACHA export sits beside the other paying banks (#242); only the same
    // receiving bank again replaces its connection, as connecting always
    // has for NACHA.
    let previous =
        store::live_paying_for_account(&mut cx.tx, "nacha", "production", destination_routing)
            .await?;
    let detaches = match &previous {
        Some(prev) => Some(bank::detaches(cx, prev).await?),
        None => None,
    };

    let id = Uuid::new_v4();
    let imm_origin_sealed = vault.seal_str(cx.org, &imm_origin_purpose(id), &immediate_origin)?;
    let imm_origin_last4 = nacha::last_four(&immediate_origin).to_owned();
    let company_id_sealed = vault.seal_str(cx.org, &company_id_purpose(id), &company_id)?;
    let company_id_last4 = nacha::last_four(&company_id).to_owned();
    let (offset_routing, offset_sealed, offset_last4, offset_type) = match offset {
        Some((r, acct, kind)) => {
            let sealed = vault.seal_str(cx.org, &offset_purpose(id), acct)?;
            let last4 = nacha::last_four(acct).to_owned();
            (Some(r), Some(sealed), Some(last4), Some(kind.as_str()))
        }
        None => (None, None, None, None),
    };

    let replaced = match &previous {
        Some(old) => bank::retire_replaced(cx, old).await?,
        None => json!(null),
    };

    let account_name = format!(
        "{bank_name} (NACHA ••{})",
        nacha::last_four(destination_routing)
    );
    let c = store::insert_connection(
        &mut cx.tx,
        cx.org,
        &NewConnection {
            id,
            provider: "nacha",
            environment: "production",
            mode: "file_export",
            account_id: destination_routing,
            account_name: &account_name,
            token_sealed: &[],
            created_at: cx.now,
            created_by: &cx.actor.name,
        },
    )
    .await?;

    let orig = store::nacha::insert_originator(
        &mut cx.tx,
        cx.org,
        &store::nacha::NewNachaOriginator {
            connection_id: c.id,
            bank_name,
            destination_routing,
            odfi_routing,
            immediate_origin_sealed: &imm_origin_sealed,
            immediate_origin_last_four: &imm_origin_last4,
            company_id_sealed: &company_id_sealed,
            company_id_last_four: &company_id_last4,
            company_name,
            entry_description: &entry_description,
            default_sec_code: default_sec.as_str(),
            line_ending: line_ending.as_str(),
            balanced: input.balanced,
            offset_routing,
            offset_account_sealed: offset_sealed.as_deref(),
            offset_account_last_four: offset_last4.as_deref(),
            offset_account_type: offset_type,
            include_addenda: input.include_addenda,
        },
    )
    .await?;

    cx.emit(
        "bank.connected",
        c.id,
        json!({
            "connection_id": c.id,
            "provider": "nacha",
            "environment": "production",
            "mode": "file_export",
            "account_name": c.account_name,
            "bank_name": orig.bank_name,
            "destination_routing": orig.destination_routing,
            "odfi_routing": orig.odfi_routing,
            "immediate_origin_last_four": orig.immediate_origin_last_four,
            "company_id_last_four": orig.company_id_last_four,
            "default_sec_code": orig.default_sec_code,
            "line_ending": orig.line_ending,
            "balanced": orig.balanced,
            "include_addenda": orig.include_addenda,
            "replaced_previous": !replaced.is_null(),
            "replaced": replaced,
            "is_default": c.is_default,
        }),
    )
    .await?;

    let mut out = json!({
        "connection": c,
        "nacha": orig,
        "how_payments_work": "Approved bills are exported into a standard 94-character NACHA .ach file for upload to your bank's commercial portal.",
        "default": bank::default_note(&c),
    });
    if let Some(d) = detaches {
        out["detaches"] = d;
    }
    Ok(out)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateRecipient {
    vendor_id: Uuid,
    beneficiary_name: Option<String>,
    routing_number: String,
    account_number: String,
    account_type: String,
    sec_code: Option<String>,
}

/// Creates an immutable encrypted NACHA recipient for a vendor and proposes it
/// as the vendor's payee (accepted under the two-person payee rule).
///
/// The raw account number is sealed with `BankVault` (`PAYVY_NACHA_KEY`) and
/// never returned in a preview, result, event, error, or log.
pub async fn recipient_create(
    cx: &mut Cx<'_>,
    input: CreateRecipient,
) -> Result<Value, CommandError> {
    store::lock_bank(&mut cx.tx, cx.org).await?;
    let vault = cx.nacha_vault()?;

    let vendor = store::get_vendor(&mut cx.tx, input.vendor_id)
        .await?
        .ok_or(CommandError::NotFound("vendor"))?;
    // The NACHA export connection, beside any other paying banks.
    let c = bank::pick(cx, None, super::provider::Capability::ExportFiles).await?;
    let orig = store::nacha::get_originator(&mut cx.tx, c.id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("NACHA connection {} missing originator row", c.id))?;

    let raw_name = input.beneficiary_name.as_deref().unwrap_or(&vendor.name);
    let beneficiary_name = nacha::validate_ascii_name(raw_name, "beneficiary_name", 22)?;
    let routing_number = nacha::validate_routing(&input.routing_number)?;
    let account_number = nacha::validate_account(&input.account_number)?;
    let account_type = AccountType::parse(&input.account_type)
        .ok_or_else(|| CommandError::Invalid("account_type must be checking or savings".into()))?;
    let sec_code = match input.sec_code.as_deref() {
        Some(s) => SecCode::parse(s)
            .ok_or_else(|| CommandError::Invalid("sec_code must be CCD or PPD".into()))?,
        None => SecCode::parse(&orig.default_sec_code).unwrap_or(SecCode::Ccd),
    };

    let last4 = nacha::last_four(account_number);
    let destination = nacha::mask_account(account_number, account_type);

    if cx.preview {
        return Ok(json!({
            "vendor_name": vendor.name,
            "beneficiary_name": beneficiary_name,
            "routing_number": routing_number,
            "account_last_four": last4,
            "account_type": account_type.as_str(),
            "sec_code": sec_code.as_str(),
            "destination": destination,
            "bank": orig.bank_name,
            "next": "Payvy stores the encrypted account details as an immutable recipient and proposes it as this vendor's payee for two-person acceptance.",
        }));
    }

    let recipient_id = Uuid::new_v4();
    let sealed = vault.seal_str(cx.org, &recipient_purpose(recipient_id), account_number)?;
    let rec = store::nacha::insert_recipient(
        &mut cx.tx,
        cx.org,
        &store::nacha::NewNachaRecipient {
            id: recipient_id,
            connection_id: c.id,
            vendor_id: vendor.id,
            beneficiary_name,
            routing_number,
            account_number_sealed: &sealed,
            account_last_four: last4,
            account_type: account_type.as_str(),
            sec_code: sec_code.as_str(),
            created_by: &cx.actor.name,
            created_at: cx.now,
        },
    )
    .await?;

    let recipient_id_str = rec.id.to_string();
    let p = store::insert_payee_proposal(
        &mut cx.tx,
        cx.org,
        &NewPayee {
            vendor_id: vendor.id,
            connection_id: c.id,
            recipient_id: &recipient_id_str,
            recipient_name: &rec.beneficiary_name,
            method: "ach",
            destination: &destination,
            reason: Some(&format!(
                "NACHA ACH details ({}) entered by {}",
                rec.sec_code, cx.actor.name
            )),
            proposed_by: &cx.actor.name,
            originated_by: None,
            created_at: cx.now,
        },
    )
    .await?;

    let accepters = bank::payee_accepters(cx).await?;
    let view = bank::payee_view(cx, &p, &accepters);

    cx.emit(
        "nacha.recipient_created",
        vendor.id,
        json!({
            "vendor_id": vendor.id,
            "recipient_id": rec.id,
            "connection_id": c.id,
            "beneficiary_name": rec.beneficiary_name,
            "routing_number": rec.routing_number,
            "account_last_four": rec.account_last_four,
            "account_type": rec.account_type,
            "sec_code": rec.sec_code,
        }),
    )
    .await?;
    cx.emit(
        "vendor.payee_proposed",
        vendor.id,
        json!({
            "vendor_id": vendor.id,
            "proposal_id": p.id,
            "recipient_name": p.recipient_name,
            "method": p.method,
            "destination": p.destination,
            "origin": p.origin(),
        }),
    )
    .await?;

    Ok(json!({
        "recipient": rec,
        "proposal": view,
        "next": "a second person accepts this payee with vendor.accept_payee (or you may accept as sole approver after confirming by phone)",
    }))
}

// ── Exported NACHA batches ──────────────────────────────────────────────────

const RECENT_PAYEE_DAYS: i64 = 7;
const DOWNLOAD_TICKET_SECONDS: i64 = 60;

pub(crate) fn batch_summary(batch: &store::nacha::NachaBatch, status: BatchStatus) -> Value {
    json!({
        "id": batch.id,
        "connection_id": batch.connection_id,
        "status": status.as_str(),
        "creation_date": batch.creation_date,
        "file_id_modifier": batch.file_id_modifier,
        "effective_date": batch.effective_date,
        "bill_count": batch.bill_count,
        "total_cents": batch.total_cents,
        "filename": batch.filename,
        "sha256": batch.sha256,
        "file_available": batch.file_sealed.is_some(),
        "file_purged_at": batch.file_purged_at,
        "download_count": batch.download_count,
        "downloaded_at": batch.downloaded_at,
        "downloaded_by": batch.downloaded_by,
        "created_by": batch.created_by,
        "created_at": batch.created_at,
        "closed_at": batch.closed_at,
        "settled_by": batch.settled_by,
        "settled_at": batch.settled_at,
        "cancelled_by": batch.cancelled_by,
        "cancelled_at": batch.cancelled_at,
        "cancel_reason": batch.cancel_reason,
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BatchCreate {
    bill_ids: Vec<Uuid>,
    effective_date: Option<NaiveDate>,
    send_remittance: Option<bool>,
}

/// Creates an exported NACHA `.ach` batch for 1 to 500 approved bills.
///
/// Calls the shared bill release checks from `bills.rs` directly (never
/// loosening `bank_target`, which refuses single-bill and group releases on a
/// NACHA connection). Preview validates everything and flags first-time or
/// recently accepted bank details without writing a batch or consuming a
/// File ID Modifier letter.
pub async fn batch_create(cx: &mut Cx<'_>, input: BatchCreate) -> Result<Value, CommandError> {
    let vault = cx.nacha_vault()?;
    cx.require(crate::entitlements::Need::Payments).await?;

    if input.bill_ids.is_empty() {
        return Err(CommandError::Invalid(
            "a NACHA batch needs at least one bill".into(),
        ));
    }
    if input.bill_ids.len() > MAX_BATCH_ENTRIES {
        return Err(CommandError::Invalid(format!(
            "a NACHA batch can contain at most {MAX_BATCH_ENTRIES} bills (got {})",
            input.bill_ids.len()
        )));
    }
    let mut ids = input.bill_ids.clone();
    ids.sort_unstable();
    if ids.windows(2).any(|w| w[0] == w[1]) {
        return Err(CommandError::Invalid("bill_ids must be distinct".into()));
    }

    // Lock order: outside_payments -> bank (on commit, serializing daily
    // file_id_modifier allocation) -> bills in sorted UUID order.
    store::purchase_orders::lock_outside_payments(&mut cx.tx, cx.org).await?;
    if !cx.preview {
        store::lock_bank(&mut cx.tx, cx.org).await?;
    }

    // The NACHA export connection, beside any other paying banks.
    let c = bank::pick(cx, None, super::provider::Capability::ExportFiles).await?;
    let orig = store::nacha::get_originator(&mut cx.tx, c.id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("NACHA connection {} missing originator row", c.id))?;

    let (today_et, time_et) = us_eastern(cx.now);
    let effective_date = input
        .effective_date
        .unwrap_or_else(|| nacha::next_fed_business_day(today_et));
    nacha::validate_effective_date(effective_date, today_et)?;

    let used_modifiers = store::nacha::used_file_id_modifiers(&mut cx.tx, c.id, today_et).await?;
    let next_modifier = nacha::next_file_id_modifier(&used_modifiers)?;

    struct Candidate {
        bill: store::Bill,
        payee: store::Payee,
        recipient: store::nacha::NachaRecipient,
        payable_cents: Cents,
        first_payment: bool,
        recently_accepted: bool,
    }

    let mut candidates: Vec<Candidate> = Vec::with_capacity(ids.len());
    for id in &ids {
        let (bill, _, progress) = bills::open_bill(cx, *id).await?;
        if bill.currency != "USD" {
            return Err(CommandError::Conflict(format!(
                "bill {} ({}): NACHA batches pay USD bills only; this bill is in {} and can't be paid through any bank yet",
                bill.invoice_number, bill.id, bill.currency
            )));
        }
        bills::check_pay_step(cx, &progress).map_err(|e| bills::named_refusal(&bill, e))?;
        bills::check_multi_bill_bank_release(cx, &bill).await?;

        let payee = store::active_payee_on(&mut cx.tx, bill.vendor_id, c.id)
            .await?
            .ok_or_else(|| {
                CommandError::Conflict(format!(
                    "bill {} ({}): {} has no accepted NACHA bank details on {} yet",
                    bill.invoice_number, bill.id, bill.vendor_name, c.account_name
                ))
            })?;
        let recipient_uuid = Uuid::parse_str(&payee.recipient_id).map_err(|_| {
            CommandError::Conflict(format!(
                "bill {} ({}): {} payee is not linked to a NACHA recipient",
                bill.invoice_number, bill.id, bill.vendor_name
            ))
        })?;
        let recipient = store::nacha::get_recipient(&mut cx.tx, recipient_uuid)
            .await?
            // The stored details must be this connection's and this
            // vendor's: a payee row is never trusted to point at another
            // vendor's account.
            .filter(|r| r.connection_id == c.id && r.vendor_id == bill.vendor_id)
            .ok_or_else(|| {
                CommandError::Conflict(format!(
                    "bill {} ({}): NACHA recipient details for {} are missing",
                    bill.invoice_number, bill.id, bill.vendor_name
                ))
            })?;

        let payable_cents = bills::payable(cx, bill.id, bill.amount_cents)
            .await?
            .payable_cents;
        if payable_cents <= 0 {
            return Err(CommandError::Conflict(format!(
                "bill {} ({}) has nothing payable after disputes",
                bill.invoice_number, bill.id
            )));
        }

        let has_prior = store::nacha::has_prior_settled_payment_to_recipient(
            &mut cx.tx,
            c.id,
            &payee.recipient_id,
        )
        .await?;
        let recently_accepted = payee
            .decided_at
            .is_some_and(|at| cx.now - at <= Duration::days(RECENT_PAYEE_DAYS));

        candidates.push(Candidate {
            bill,
            payee,
            recipient,
            payable_cents,
            first_payment: !has_prior,
            recently_accepted,
        });
    }

    let total_cents: Cents = candidates.iter().map(|cand| cand.payable_cents).sum();
    let preview_bills: Vec<Value> = candidates
        .iter()
        .map(|cand| {
            json!({
                "bill_id": cand.bill.id,
                "vendor_id": cand.bill.vendor_id,
                "vendor_name": cand.bill.vendor_name,
                "invoice_number": cand.bill.invoice_number,
                "amount_cents": cand.payable_cents,
                "invoiced_cents": cand.bill.amount_cents,
                "beneficiary_name": cand.recipient.beneficiary_name,
                "routing_number": cand.recipient.routing_number,
                "destination": cand.payee.destination,
                "sec_code": cand.recipient.sec_code,
                "first_payment": cand.first_payment,
                "recently_accepted": cand.recently_accepted,
                "accepted_at": cand.payee.decided_at,
            })
        })
        .collect();
    let flagged_first = candidates.iter().filter(|x| x.first_payment).count();
    let flagged_recent = candidates.iter().filter(|x| x.recently_accepted).count();

    if cx.preview {
        return Ok(json!({
            "bank": orig.bank_name,
            "connection_id": c.id,
            "effective_date": effective_date,
            "bill_count": candidates.len(),
            "total_cents": total_cents,
            "bills": preview_bills,
            "flagged_first_payment_count": flagged_first,
            "flagged_recently_accepted_count": flagged_recent,
            "next": "confirm to generate and seal the NACHA .ach file, then download and upload it to your bank's commercial portal",
        }));
    }

    // Unseal originator and recipient numbers strictly in memory for file generation.
    let immediate_origin = vault.open_str(
        cx.org,
        &imm_origin_purpose(c.id),
        &orig.immediate_origin_sealed,
    )?;
    let company_id = vault.open_str(cx.org, &company_id_purpose(c.id), &orig.company_id_sealed)?;
    let offset =
        if orig.balanced {
            let routing = orig.offset_routing.clone().ok_or_else(|| {
                anyhow::anyhow!("balanced NACHA originator missing offset_routing")
            })?;
            let sealed = orig.offset_account_sealed.as_deref().ok_or_else(|| {
                anyhow::anyhow!("balanced NACHA originator missing offset_account")
            })?;
            let acct = vault.open_str(cx.org, &offset_purpose(c.id), sealed)?;
            let kind = orig
                .offset_account_type
                .as_deref()
                .and_then(AccountType::parse)
                .ok_or_else(|| {
                    anyhow::anyhow!("balanced NACHA originator invalid offset_account_type")
                })?;
            Some(OffsetAccount {
                routing_number: routing,
                account_number: acct,
                account_type: kind,
            })
        } else {
            None
        };

    let mut entries: Vec<Entry> = Vec::with_capacity(candidates.len());
    for cand in &candidates {
        let acct = vault.open_str(
            cx.org,
            &recipient_purpose(cand.recipient.id),
            &cand.recipient.account_number_sealed,
        )?;
        let account_type = AccountType::parse(&cand.recipient.account_type).ok_or_else(|| {
            anyhow::anyhow!(
                "NACHA recipient {} has unknown account_type {}",
                cand.recipient.id,
                cand.recipient.account_type
            )
        })?;
        let sec_code = SecCode::parse(&cand.recipient.sec_code).ok_or_else(|| {
            anyhow::anyhow!(
                "NACHA recipient {} has unknown sec_code {}",
                cand.recipient.id,
                cand.recipient.sec_code
            )
        })?;
        entries.push(Entry {
            beneficiary_name: cand.recipient.beneficiary_name.clone(),
            routing_number: cand.recipient.routing_number.clone(),
            account_number: acct,
            account_type,
            sec_code,
            amount_cents: cand.payable_cents,
            invoice_ref: cand.bill.invoice_number.clone(),
        });
    }

    let line_ending = LineEnding::parse(&orig.line_ending).unwrap_or(LineEnding::CrLf);
    let generated = nacha::generate(&FileRequest {
        originator: Originator {
            bank_name: orig.bank_name.clone(),
            destination_routing: orig.destination_routing.clone(),
            odfi_routing: orig.odfi_routing.clone(),
            immediate_origin,
            company_id,
            company_name: orig.company_name.clone(),
            entry_description: orig.entry_description.clone(),
            line_ending,
            balanced: orig.balanced,
            offset,
            include_addenda: orig.include_addenda,
        },
        entries,
        creation_date: today_et,
        creation_time: time_et,
        file_id_modifier: next_modifier,
        effective_date,
        today: today_et,
    })?;

    let sha256 = hex::encode(Sha256::digest(generated.contents.as_bytes()));
    let batch_id = Uuid::new_v4();
    let file_sealed = vault.seal(
        cx.org,
        &batch_file_purpose(batch_id),
        generated.contents.as_bytes(),
    )?;
    let modifier_str = next_modifier.to_string();
    let batch = store::nacha::insert_batch(
        &mut cx.tx,
        cx.org,
        &store::nacha::NewNachaBatch {
            id: batch_id,
            connection_id: c.id,
            creation_date: today_et,
            file_id_modifier: &modifier_str,
            effective_date,
            bill_count: candidates.len() as i32,
            total_cents,
            filename: &generated.filename,
            sha256: &sha256,
            file_sealed: &file_sealed,
            created_by: &cx.actor.name,
            created_at: cx.now,
        },
    )
    .await?;

    let suppressed = match input.send_remittance {
        Some(false) => Some(cx.actor.name.as_str()),
        _ => None,
    };
    let mut payment_rows = Vec::with_capacity(candidates.len());
    for cand in &candidates {
        store::release_bill(&mut cx.tx, cand.bill.id, &cx.actor.name, cx.now).await?;
        store::set_bill_remittance_suppression(&mut cx.tx, cand.bill.id, suppressed).await?;
        let key = format!("nacha-{}-{}", batch.id.simple(), cand.bill.id.simple());
        let row = store::insert_nacha_payment(
            &mut cx.tx,
            cx.org,
            &NewPayment {
                id: Uuid::new_v4(),
                bill_id: cand.bill.id,
                connection_id: c.id,
                payee_id: cand.payee.id,
                amount_cents: cand.payable_cents,
                method: &cand.payee.method,
                idempotency_key: &key,
                created_at: cx.now,
                created_by: &cx.actor.name,
            },
            batch.id,
        )
        .await?;
        if let Some(by) = suppressed {
            store::set_payment_remittance_suppression(&mut cx.tx, row.id, by).await?;
        }
        cx.emit(
            "bill.released",
            cand.bill.id,
            json!({
                "bill_id": cand.bill.id,
                "amount_cents": cand.payable_cents,
                "payment": {
                    "bank": "nacha",
                    "from_account": c.account_name,
                    "mode": c.mode,
                    "to": cand.payee.recipient_name,
                    "destination": cand.payee.destination,
                    "method": cand.payee.method,
                    "amount_cents": cand.payable_cents,
                    "nacha_batch_id": batch.id,
                    "effective_date": effective_date,
                },
                "card": null,
                "outside_declaration": null,
            }),
        )
        .await?;
        cx.emit(
            "payment.created",
            cand.bill.id,
            json!({
                "payment_id": row.id,
                "bill_id": cand.bill.id,
                "nacha_batch_id": batch.id,
                "amount_cents": row.amount_cents,
                "to": cand.payee.recipient_name,
                "destination": cand.payee.destination,
                "method": cand.payee.method,
                "status": row.status,
            }),
        )
        .await?;
        payment_rows.push(row);
    }

    cx.emit(
        "nacha.batch_created",
        batch.id,
        json!({
            "batch_id": batch.id,
            "connection_id": c.id,
            "creation_date": batch.creation_date,
            "file_id_modifier": batch.file_id_modifier,
            "effective_date": batch.effective_date,
            "bill_count": batch.bill_count,
            "total_cents": batch.total_cents,
            "filename": batch.filename,
            "sha256": batch.sha256,
            "bill_ids": ids,
        }),
    )
    .await?;

    Ok(json!({
        "batch": batch_summary(&batch, BatchStatus::Exported),
        "payments": payment_rows,
        "bills": preview_bills,
        "next": "download the .ach file with nacha.batch_download, upload it to your bank, then mark the batch paid once it settles",
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BatchDownload {
    batch_id: Uuid,
}

/// Issues a single-use, 60-second download ticket for an exported NACHA `.ach`
/// file and records the download event. Not blocked by a lapsed hosted plan.
pub async fn batch_download(cx: &mut Cx<'_>, input: BatchDownload) -> Result<Value, CommandError> {
    let vault = cx.nacha_vault()?;
    let batch = store::nacha::get_batch(&mut cx.tx, input.batch_id)
        .await?
        .ok_or(CommandError::NotFound("nacha batch"))?;
    let sealed = batch.file_sealed.as_deref().ok_or_else(|| {
        CommandError::Conflict(
            "this NACHA file was purged 14 days after the batch closed; its hash and totals remain on record"
                .into(),
        )
    })?;

    // Verify integrity before issuing a ticket.
    let plain = vault.open(cx.org, &batch_file_purpose(batch.id), sealed)?;
    let actual_sha = hex::encode(Sha256::digest(&plain));
    if actual_sha != batch.sha256 {
        return Err(CommandError::Internal(anyhow::anyhow!(
            "NACHA batch {} failed SHA-256 integrity check",
            batch.id
        )));
    }

    if cx.preview {
        return Ok(json!({
            "batch_id": batch.id,
            "filename": batch.filename,
            "sha256": batch.sha256,
            "download_count": batch.download_count,
        }));
    }

    let updated =
        store::nacha::record_batch_download(&mut cx.tx, batch.id, &cx.actor.name, cx.now).await?;
    let mut raw = [0u8; 32];
    getrandom::fill(&mut raw).map_err(|e| anyhow::anyhow!("no randomness: {e}"))?;
    let ticket = hex::encode(raw);
    let token_hash = crate::hash_key(&ticket);
    let expires_at = cx.now + Duration::seconds(DOWNLOAD_TICKET_SECONDS);
    store::nacha::insert_download_ticket(
        &mut cx.tx,
        cx.org,
        &token_hash,
        batch.id,
        &cx.actor.name,
        expires_at,
    )
    .await?;

    cx.emit(
        "nacha.batch_downloaded",
        batch.id,
        json!({
            "batch_id": batch.id,
            "filename": updated.filename,
            "sha256": updated.sha256,
            "download_count": updated.download_count,
            "downloaded_by": updated.downloaded_by,
        }),
    )
    .await?;

    Ok(json!({
        "batch_id": updated.id,
        "ticket": ticket,
        "filename": updated.filename,
        "sha256": updated.sha256,
        "expires_at": expires_at,
        "download_count": updated.download_count,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BatchList {
    limit: Option<i64>,
    status: Option<String>,
}

pub async fn batch_list(cx: &mut Cx<'_>, input: BatchList) -> Result<Value, CommandError> {
    let filter_status = match input.status.as_deref() {
        None => None,
        Some("exported") => Some(BatchStatus::Exported),
        Some("paid") => Some(BatchStatus::Paid),
        Some("partially_returned") => Some(BatchStatus::PartiallyReturned),
        Some("all_returned") => Some(BatchStatus::AllReturned),
        Some("cancelled") => Some(BatchStatus::Cancelled),
        Some(other) => {
            return Err(CommandError::Invalid(format!(
                "unknown NACHA batch status {other:?}"
            )));
        }
    };
    let limit = input.limit.unwrap_or(100).clamp(1, 500);
    let batches = store::nacha::list_batches(&mut cx.tx, limit).await?;
    let batch_ids: Vec<Uuid> = batches.iter().map(|b| b.id).collect();
    let pairs = if batch_ids.is_empty() {
        Vec::new()
    } else {
        store::nacha::batch_payment_statuses(&mut cx.tx, &batch_ids).await?
    };
    let mut by_batch: HashMap<Uuid, Vec<String>> = HashMap::new();
    for (bid, st) in pairs {
        by_batch.entry(bid).or_default().push(st);
    }

    let mut out = Vec::with_capacity(batches.len());
    for b in &batches {
        let statuses: Vec<&str> = by_batch
            .get(&b.id)
            .map(|v| v.iter().map(String::as_str).collect())
            .unwrap_or_default();
        let derived = BatchStatus::derive(b.cancelled_at.is_some(), &statuses);
        if filter_status.is_some_and(|want| want != derived) {
            continue;
        }
        out.push(batch_summary(b, derived));
    }
    Ok(json!({ "batches": out }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BatchGet {
    batch_id: Uuid,
}

pub async fn batch_get(cx: &mut Cx<'_>, input: BatchGet) -> Result<Value, CommandError> {
    let batch = store::nacha::read_batch(&mut cx.tx, input.batch_id)
        .await?
        .ok_or(CommandError::NotFound("nacha batch"))?;
    let payments = store::nacha_batch_payments(&mut cx.tx, batch.id).await?;
    let statuses: Vec<&str> = payments.iter().map(|p| p.status.as_str()).collect();
    let derived = BatchStatus::derive(batch.cancelled_at.is_some(), &statuses);

    let mut items = Vec::with_capacity(payments.len());
    for p in &payments {
        let bill = store::get_bill(&mut cx.tx, p.bill_id).await?;
        let payee = store::get_payee(&mut cx.tx, p.payee_id).await?;
        items.push(json!({
            "payment": p,
            "bill_id": p.bill_id,
            "vendor_id": bill.as_ref().map(|b| b.vendor_id),
            "vendor_name": bill.as_ref().map(|b| b.vendor_name.as_str()),
            "invoice_number": bill.as_ref().map(|b| b.invoice_number.as_str()),
            "bill_state": bill.as_ref().map(|b| b.state.as_str()),
            "to": payee.as_ref().map(|y| y.recipient_name.as_str()),
            "destination": payee.as_ref().map(|y| y.destination.as_str()),
        }));
    }

    Ok(json!({
        "batch": batch_summary(&batch, derived),
        "payments": items,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BatchMarkPaid {
    batch_id: Uuid,
    settled_on: Option<NaiveDate>,
}

/// Records bank settlement for the remaining `'exported'` payments in a NACHA
/// batch. Refused if the `.ach` file has never been downloaded. Not blocked by
/// a lapsed hosted plan.
pub async fn batch_mark_paid(cx: &mut Cx<'_>, input: BatchMarkPaid) -> Result<Value, CommandError> {
    let batch = store::nacha::get_batch(&mut cx.tx, input.batch_id)
        .await?
        .ok_or(CommandError::NotFound("nacha batch"))?;
    if batch.cancelled_at.is_some() {
        return Err(CommandError::Conflict(
            "this NACHA batch was cancelled and cannot be marked paid".into(),
        ));
    }
    if batch.download_count == 0 {
        return Err(CommandError::Conflict(
            "this NACHA file has never been downloaded; download and upload it to your bank before marking it paid"
                .into(),
        ));
    }

    let payments = store::nacha_batch_payments_for_update(&mut cx.tx, batch.id).await?;
    let exported: Vec<store::PaymentRow> = payments
        .iter()
        .filter(|p| p.status == "exported")
        .cloned()
        .collect();
    if exported.is_empty() {
        return Err(CommandError::Conflict(
            "no exported payments remain in this NACHA batch".into(),
        ));
    }
    let already_returned = payments.iter().filter(|p| p.status == "returned").count();
    let today_et = us_eastern(cx.now).0;
    let settled_on = input.settled_on.unwrap_or(today_et);
    // A bank can't have settled a file before it existed or after today.
    // One day's grace, so a person whose own date is already tomorrow
    // (east of US Eastern time) isn't refused for typing their today.
    if settled_on > today_et + Duration::days(1) || settled_on < batch.creation_date {
        return Err(CommandError::Invalid(format!(
            "settled_on must be between {} (when the file was created) and today",
            batch.creation_date
        )));
    }
    let settled_cents: Cents = exported.iter().map(|p| p.amount_cents).sum();

    if cx.preview {
        let mut bills_out = Vec::with_capacity(exported.len());
        for p in &exported {
            let b = store::get_bill(&mut cx.tx, p.bill_id)
                .await?
                .ok_or(CommandError::NotFound("bill"))?;
            bills_out.push(json!({
                "payment_id": p.id,
                "bill_id": b.id,
                "vendor_name": b.vendor_name,
                "invoice_number": b.invoice_number,
                "amount_cents": p.amount_cents,
            }));
        }
        return Ok(json!({
            "batch_id": batch.id,
            "filename": batch.filename,
            "settled_on": settled_on,
            "settled_count": exported.len(),
            "settled_cents": settled_cents,
            "already_returned_count": already_returned,
            "bills": bills_out,
            "next": "confirm to record that your bank settled these payments; Payvy marks the bills paid and queues remittance advice",
        }));
    }

    for p in &exported {
        let bill = store::get_bill(&mut cx.tx, p.bill_id)
            .await?
            .ok_or(CommandError::NotFound("bill"))?;
        let updated = store::update_payment(
            &mut cx.tx,
            p.id,
            &PaymentUpdate {
                status: "sent",
                request_id: None,
                transaction_id: Some(&batch.filename),
                failure: None,
                link: None,
            },
            cx.now,
        )
        .await?;
        cx.emit(
            "payment.sent",
            bill.id,
            json!({
                "payment_id": p.id,
                "bill_id": bill.id,
                "nacha_batch_id": batch.id,
                "from": "exported",
                "to": "sent",
                "transaction_id": updated.transaction_id,
            }),
        )
        .await?;
        if bill.state == State::Open {
            store::mark_paid(
                &mut cx.tx,
                bill.id,
                settled_on,
                &updated.method,
                Some(&batch.filename),
            )
            .await?;
            let amounts = super::bills::payable(cx, bill.id, bill.amount_cents).await?;
            cx.emit(
                "bill.paid",
                bill.id,
                json!({
                    "bill_id": bill.id,
                    "amount_cents": updated.amount_cents,
                    "invoiced_cents": bill.amount_cents,
                    "disputed_cents": amounts.disputed_cents,
                    "credited_cents": amounts.credited_cents,
                    "paid_on": settled_on,
                    "method": updated.method,
                    "reference": batch.filename,
                    "payment_id": p.id,
                    "nacha_batch_id": batch.id,
                    "via": "nacha",
                }),
            )
            .await?;
            super::ledger::on_payment_sent(cx, &updated, &bill, settled_on).await?;
            let suppressed = store::payment_remittance_suppression(&mut cx.tx, p.id).await?;
            super::remittances::enqueue(
                cx,
                &bill,
                "bank",
                p.id,
                Some(p.id),
                Some(&format!("Invoice {}", bill.invoice_number)),
                suppressed.as_deref(),
            )
            .await?;
        }
    }

    let updated_batch =
        store::nacha::mark_batch_settled(&mut cx.tx, batch.id, &cx.actor.name, cx.now).await?;
    let all_payments = store::nacha_batch_payments(&mut cx.tx, batch.id).await?;
    let statuses: Vec<&str> = all_payments.iter().map(|p| p.status.as_str()).collect();
    let derived = BatchStatus::derive(updated_batch.cancelled_at.is_some(), &statuses);

    cx.emit(
        "nacha.batch_marked_paid",
        batch.id,
        json!({
            "batch_id": batch.id,
            "filename": updated_batch.filename,
            "settled_on": settled_on,
            "settled_count": exported.len(),
            "settled_cents": settled_cents,
            "status": derived.as_str(),
        }),
    )
    .await?;

    Ok(json!({
        "batch": batch_summary(&updated_batch, derived),
        "settled_count": exported.len(),
        "settled_cents": settled_cents,
        "settled_on": settled_on,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PaymentReturn {
    payment_id: Uuid,
    return_code: String,
    reason: String,
}

/// Records an ACH return or pre-settlement bank rejection on a single NACHA
/// batch payment (`'exported'` or `'sent'`), reopening only that bill.
/// Not blocked by a lapsed hosted plan.
pub async fn payment_return(cx: &mut Cx<'_>, input: PaymentReturn) -> Result<Value, CommandError> {
    let return_code = input.return_code.trim().to_ascii_uppercase();
    if return_code.is_empty()
        || return_code.len() > 16
        || !return_code
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        return Err(CommandError::Invalid(
            "return_code must be 1 to 16 ASCII letters, digits, or hyphens (e.g. R01)".into(),
        ));
    }
    let reason = input.reason.trim();
    if reason.is_empty() || reason.len() > 500 {
        return Err(CommandError::Invalid(
            "reason must be 1 to 500 characters".into(),
        ));
    }

    let row = store::get_payment(&mut cx.tx, input.payment_id)
        .await?
        .ok_or(CommandError::NotFound("payment"))?;
    let batch_id = row.nacha_batch_id.ok_or_else(|| {
        CommandError::Conflict("this payment is not part of a NACHA batch".into())
    })?;
    let batch = store::nacha::get_batch(&mut cx.tx, batch_id)
        .await?
        .ok_or(CommandError::NotFound("nacha batch"))?;
    let bill = store::get_bill(&mut cx.tx, row.bill_id)
        .await?
        .ok_or(CommandError::NotFound("bill"))?;

    if !matches!(row.status.as_str(), "exported" | "sent") {
        return Err(CommandError::Conflict(format!(
            "this payment is {}; only exported or sent NACHA payments can be marked returned",
            row.status
        )));
    }

    let failure = format!("{return_code}: {reason}");
    if cx.preview {
        return Ok(json!({
            "payment_id": row.id,
            "batch_id": batch.id,
            "bill_id": bill.id,
            "vendor_name": bill.vendor_name,
            "invoice_number": bill.invoice_number,
            "amount_cents": row.amount_cents,
            "was_status": row.status,
            "return_code": return_code,
            "reason": reason,
            "will_reopen_bill": true,
            "next": "confirm to record the return and reopen this bill for release; other bills in the batch are unaffected",
        }));
    }

    let before = row.status.clone();
    let updated = store::update_payment(
        &mut cx.tx,
        row.id,
        &PaymentUpdate {
            status: "returned",
            request_id: None,
            transaction_id: None,
            failure: Some(&failure),
            link: None,
        },
        cx.now,
    )
    .await?;

    if before == "sent" {
        store::mark_remittance_payment_later(&mut cx.tx, row.id, "returned").await?;
        if bill.state == State::Paid {
            store::reopen_returned_bill(&mut cx.tx, bill.id).await?;
            super::ledger::on_payment_returned(cx, bill.id).await?;
        }
    } else {
        store::unrelease_bill(&mut cx.tx, bill.id).await?;
    }

    let all_payments = store::nacha_batch_payments(&mut cx.tx, batch.id).await?;
    let any_exported = all_payments.iter().any(|p| p.status == "exported");
    let updated_batch = if !any_exported && batch.closed_at.is_none() {
        store::nacha::mark_batch_closed(&mut cx.tx, batch.id, cx.now).await?
    } else {
        batch
    };
    let statuses: Vec<&str> = all_payments.iter().map(|p| p.status.as_str()).collect();
    let derived = BatchStatus::derive(updated_batch.cancelled_at.is_some(), &statuses);

    cx.emit(
        "payment.returned",
        bill.id,
        json!({
            "payment_id": row.id,
            "bill_id": bill.id,
            "nacha_batch_id": updated_batch.id,
            "from": before,
            "to": "returned",
            "failure": failure,
        }),
    )
    .await?;
    cx.emit(
        "bill.payment_returned",
        bill.id,
        json!({
            "bill_id": bill.id,
            "payment_id": row.id,
            "nacha_batch_id": updated_batch.id,
            "failure": failure,
        }),
    )
    .await?;
    cx.emit(
        "nacha.payment_returned",
        updated_batch.id,
        json!({
            "batch_id": updated_batch.id,
            "payment_id": row.id,
            "bill_id": bill.id,
            "return_code": return_code,
            "reason": reason,
            "was_status": before,
            "batch_status": derived.as_str(),
        }),
    )
    .await?;

    Ok(json!({
        "payment": updated,
        "batch": batch_summary(&updated_batch, derived),
        "bill_id": bill.id,
        "reopened": true,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BatchCancel {
    batch_id: Uuid,
    reason: String,
    #[serde(default)]
    confirmed_not_uploaded: bool,
}

/// Cancels an exported NACHA batch while every payment in it is still
/// `'exported'`, reopening all included bills. If the file was downloaded at
/// least once, commit requires `confirmed_not_uploaded: true`. Not blocked by
/// a lapsed hosted plan.
pub async fn batch_cancel(cx: &mut Cx<'_>, input: BatchCancel) -> Result<Value, CommandError> {
    let reason = input.reason.trim();
    if reason.is_empty() || reason.len() > 500 {
        return Err(CommandError::Invalid(
            "reason must be 1 to 500 characters".into(),
        ));
    }

    let batch = store::nacha::get_batch(&mut cx.tx, input.batch_id)
        .await?
        .ok_or(CommandError::NotFound("nacha batch"))?;
    if batch.cancelled_at.is_some() {
        return Err(CommandError::Conflict(
            "this NACHA batch is already cancelled".into(),
        ));
    }
    let payments = store::nacha_batch_payments_for_update(&mut cx.tx, batch.id).await?;
    if payments.iter().any(|p| p.status != "exported") {
        return Err(CommandError::Conflict(
            "cannot cancel a NACHA batch after payments have been marked paid or returned; record returns on individual payments instead"
                .into(),
        ));
    }

    let requires_confirm = batch.download_count > 0;
    if cx.preview {
        return Ok(json!({
            "batch_id": batch.id,
            "filename": batch.filename,
            "bill_count": batch.bill_count,
            "total_cents": batch.total_cents,
            "download_count": batch.download_count,
            "downloaded_at": batch.downloaded_at,
            "downloaded_by": batch.downloaded_by,
            "requires_upload_confirmation": requires_confirm,
            "confirmed_not_uploaded": input.confirmed_not_uploaded,
            "warning": if requires_confirm {
                Some(format!(
                    "This file was downloaded {} time(s). Cancelling reopens every bill and could pay them twice if the file was already uploaded to your bank. Pass confirmed_not_uploaded: true to confirm it was not uploaded.",
                    batch.download_count
                ))
            } else {
                None
            },
            "next": "confirm to cancel this batch and reopen every included bill for release",
        }));
    }

    if requires_confirm && !input.confirmed_not_uploaded {
        return Err(CommandError::Conflict(
            "this NACHA file was downloaded; confirm it was not uploaded to your bank by setting confirmed_not_uploaded: true"
                .into(),
        ));
    }

    for p in &payments {
        store::update_payment(
            &mut cx.tx,
            p.id,
            &PaymentUpdate {
                status: "cancelled",
                request_id: None,
                transaction_id: None,
                failure: Some(reason),
                link: None,
            },
            cx.now,
        )
        .await?;
        store::unrelease_bill(&mut cx.tx, p.bill_id).await?;
        cx.emit(
            "payment.cancelled",
            p.bill_id,
            json!({
                "payment_id": p.id,
                "bill_id": p.bill_id,
                "nacha_batch_id": batch.id,
                "from": "exported",
                "to": "cancelled",
                "failure": reason,
            }),
        )
        .await?;
    }

    let updated =
        store::nacha::mark_batch_cancelled(&mut cx.tx, batch.id, &cx.actor.name, reason, cx.now)
            .await?;
    cx.emit(
        "nacha.batch_cancelled",
        batch.id,
        json!({
            "batch_id": batch.id,
            "filename": updated.filename,
            "bill_count": updated.bill_count,
            "total_cents": updated.total_cents,
            "download_count": updated.download_count,
            "confirmed_not_uploaded": input.confirmed_not_uploaded,
            "reason": reason,
        }),
    )
    .await?;

    Ok(json!({
        "batch": batch_summary(&updated, BatchStatus::Cancelled),
        "reopened_count": payments.len(),
    }))
}
