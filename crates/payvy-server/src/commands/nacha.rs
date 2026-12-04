//! NACHA batch ACH file export connection and immutable vendor recipients.
//!
//! Vendor bank account numbers and originator IDs are sealed via the server's
//! [`BankVault`](crate::secrets::BankVault) (`PAYVY_NACHA_KEY`) before hitting
//! Postgres, and are never returned in a result, event, error, or log.

use payvy_domain::nacha::{
    self, AccountType, DEFAULT_ENTRY_DESCRIPTION, LineEnding, NachaError, SecCode,
};
use payvy_store::{self as store, NewConnection, NewPayee};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use super::{CommandError, Cx, bank};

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

    let previous = store::live_paying_connection(&mut cx.tx).await?;
    let detaches = match &previous {
        Some(prev) => {
            let (payees, cards) = store::connection_dependents(&mut cx.tx, prev.id).await?;
            Some(json!({
                "accepted_payees": payees,
                "cards_on_file": cards,
                "note": "retiring the previous connection stops those payees and cards from applying",
            }))
        }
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

    let replaced = store::retire_paying_connection(&mut cx.tx, cx.now, &cx.actor.name).await?;
    if let Some(old) = &previous {
        bank::remove_webhook(cx, old).await;
    }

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
            "replaced_previous": replaced,
        }),
    )
    .await?;

    let mut out = json!({
        "connection": c,
        "nacha": orig,
        "how_payments_work": "Approved bills are exported into a standard 94-character NACHA .ach file for upload to your bank's commercial portal.",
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
    let c = bank::live(cx).await?;
    if c.provider != "nacha" {
        return Err(CommandError::Conflict(
            "adding NACHA bank details requires an active NACHA connection".into(),
        ));
    }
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
