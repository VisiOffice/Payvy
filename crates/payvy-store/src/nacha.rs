//! NACHA originator configuration and immutable vendor recipient bank details.
//!
//! Sealed byte fields are encrypted by the server's `BankVault` before reaching
//! Postgres and never serialized to JSON.

use chrono::{DateTime, Utc};
use serde::Serialize;
use sqlx::Row;
use uuid::Uuid;

use crate::Tx;

#[derive(Debug, Clone, Serialize)]
pub struct NachaOriginator {
    pub connection_id: Uuid,
    pub bank_name: String,
    pub destination_routing: String,
    pub odfi_routing: String,
    #[serde(skip_serializing)]
    pub immediate_origin_sealed: Vec<u8>,
    pub immediate_origin_last_four: String,
    #[serde(skip_serializing)]
    pub company_id_sealed: Vec<u8>,
    pub company_id_last_four: String,
    pub company_name: String,
    pub entry_description: String,
    pub default_sec_code: String,
    pub line_ending: String,
    pub balanced: bool,
    pub offset_routing: Option<String>,
    #[serde(skip_serializing)]
    pub offset_account_sealed: Option<Vec<u8>>,
    pub offset_account_last_four: Option<String>,
    pub offset_account_type: Option<String>,
    pub include_addenda: bool,
}

pub struct NewNachaOriginator<'a> {
    pub connection_id: Uuid,
    pub bank_name: &'a str,
    pub destination_routing: &'a str,
    pub odfi_routing: &'a str,
    pub immediate_origin_sealed: &'a [u8],
    pub immediate_origin_last_four: &'a str,
    pub company_id_sealed: &'a [u8],
    pub company_id_last_four: &'a str,
    pub company_name: &'a str,
    pub entry_description: &'a str,
    pub default_sec_code: &'a str,
    pub line_ending: &'a str,
    pub balanced: bool,
    pub offset_routing: Option<&'a str>,
    pub offset_account_sealed: Option<&'a [u8]>,
    pub offset_account_last_four: Option<&'a str>,
    pub offset_account_type: Option<&'a str>,
    pub include_addenda: bool,
}

fn originator(r: &sqlx::postgres::PgRow) -> NachaOriginator {
    NachaOriginator {
        connection_id: r.get("connection_id"),
        bank_name: r.get("bank_name"),
        destination_routing: r.get("destination_routing"),
        odfi_routing: r.get("odfi_routing"),
        immediate_origin_sealed: r.get("immediate_origin_sealed"),
        immediate_origin_last_four: r.get("immediate_origin_last_four"),
        company_id_sealed: r.get("company_id_sealed"),
        company_id_last_four: r.get("company_id_last_four"),
        company_name: r.get("company_name"),
        entry_description: r.get("entry_description"),
        default_sec_code: r.get("default_sec_code"),
        line_ending: r.get("line_ending"),
        balanced: r.get("balanced"),
        offset_routing: r.get("offset_routing"),
        offset_account_sealed: r.get("offset_account_sealed"),
        offset_account_last_four: r.get("offset_account_last_four"),
        offset_account_type: r.get("offset_account_type"),
        include_addenda: r.get("include_addenda"),
    }
}

macro_rules! originator_cols {
    () => {
        "connection_id, bank_name, destination_routing, odfi_routing, immediate_origin_sealed, immediate_origin_last_four, company_id_sealed, company_id_last_four, company_name, entry_description, default_sec_code, line_ending, balanced, offset_routing, offset_account_sealed, offset_account_last_four, offset_account_type, include_addenda"
    };
}

pub async fn insert_originator(
    tx: &mut Tx,
    org_id: Uuid,
    new: &NewNachaOriginator<'_>,
) -> anyhow::Result<NachaOriginator> {
    let row = sqlx::query(concat!(
        "INSERT INTO nacha_originators (
            connection_id, org_id, bank_name, destination_routing, odfi_routing,
            immediate_origin_sealed, immediate_origin_last_four, company_id_sealed, company_id_last_four,
            company_name, entry_description, default_sec_code, line_ending, balanced,
            offset_routing, offset_account_sealed, offset_account_last_four, offset_account_type, include_addenda
         ) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16,$17,$18,$19)
         RETURNING ",
        originator_cols!()
    ))
    .bind(new.connection_id)
    .bind(org_id)
    .bind(new.bank_name)
    .bind(new.destination_routing)
    .bind(new.odfi_routing)
    .bind(new.immediate_origin_sealed)
    .bind(new.immediate_origin_last_four)
    .bind(new.company_id_sealed)
    .bind(new.company_id_last_four)
    .bind(new.company_name)
    .bind(new.entry_description)
    .bind(new.default_sec_code)
    .bind(new.line_ending)
    .bind(new.balanced)
    .bind(new.offset_routing)
    .bind(new.offset_account_sealed)
    .bind(new.offset_account_last_four)
    .bind(new.offset_account_type)
    .bind(new.include_addenda)
    .fetch_one(&mut **tx)
    .await?;
    Ok(originator(&row))
}

pub async fn get_originator(
    tx: &mut Tx,
    connection_id: Uuid,
) -> anyhow::Result<Option<NachaOriginator>> {
    let row = sqlx::query(concat!(
        "SELECT ",
        originator_cols!(),
        " FROM nacha_originators WHERE connection_id = $1"
    ))
    .bind(connection_id)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.as_ref().map(originator))
}

#[derive(Debug, Clone, Serialize)]
pub struct NachaRecipient {
    pub id: Uuid,
    pub connection_id: Uuid,
    pub vendor_id: Uuid,
    pub beneficiary_name: String,
    pub routing_number: String,
    #[serde(skip_serializing)]
    pub account_number_sealed: Vec<u8>,
    pub account_last_four: String,
    pub account_type: String,
    pub sec_code: String,
    pub created_by: String,
    pub created_at: DateTime<Utc>,
}

pub struct NewNachaRecipient<'a> {
    pub id: Uuid,
    pub connection_id: Uuid,
    pub vendor_id: Uuid,
    pub beneficiary_name: &'a str,
    pub routing_number: &'a str,
    pub account_number_sealed: &'a [u8],
    pub account_last_four: &'a str,
    pub account_type: &'a str,
    pub sec_code: &'a str,
    pub created_by: &'a str,
    pub created_at: DateTime<Utc>,
}

macro_rules! recipient_cols {
    () => {
        "id, connection_id, vendor_id, beneficiary_name, routing_number, account_number_sealed, account_last_four, account_type, sec_code, created_by, created_at"
    };
}

fn recipient(r: &sqlx::postgres::PgRow) -> NachaRecipient {
    NachaRecipient {
        id: r.get("id"),
        connection_id: r.get("connection_id"),
        vendor_id: r.get("vendor_id"),
        beneficiary_name: r.get("beneficiary_name"),
        routing_number: r.get("routing_number"),
        account_number_sealed: r.get("account_number_sealed"),
        account_last_four: r.get("account_last_four"),
        account_type: r.get("account_type"),
        sec_code: r.get("sec_code"),
        created_by: r.get("created_by"),
        created_at: r.get("created_at"),
    }
}

pub async fn insert_recipient(
    tx: &mut Tx,
    org_id: Uuid,
    new: &NewNachaRecipient<'_>,
) -> anyhow::Result<NachaRecipient> {
    let row = sqlx::query(concat!(
        "INSERT INTO nacha_recipients (
            id, org_id, connection_id, vendor_id, beneficiary_name, routing_number,
            account_number_sealed, account_last_four, account_type, sec_code, created_by, created_at
         ) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12)
         RETURNING ",
        recipient_cols!()
    ))
    .bind(new.id)
    .bind(org_id)
    .bind(new.connection_id)
    .bind(new.vendor_id)
    .bind(new.beneficiary_name)
    .bind(new.routing_number)
    .bind(new.account_number_sealed)
    .bind(new.account_last_four)
    .bind(new.account_type)
    .bind(new.sec_code)
    .bind(new.created_by)
    .bind(new.created_at)
    .fetch_one(&mut **tx)
    .await?;
    Ok(recipient(&row))
}

pub async fn get_recipient(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<NachaRecipient>> {
    let row = sqlx::query(concat!(
        "SELECT ",
        recipient_cols!(),
        " FROM nacha_recipients WHERE id = $1"
    ))
    .bind(id)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.as_ref().map(recipient))
}

pub async fn vendor_recipients(
    tx: &mut Tx,
    vendor_id: Uuid,
) -> anyhow::Result<Vec<NachaRecipient>> {
    let rows = sqlx::query(concat!(
        "SELECT ",
        recipient_cols!(),
        " FROM nacha_recipients WHERE vendor_id = $1 ORDER BY created_at DESC"
    ))
    .bind(vendor_id)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.iter().map(recipient).collect())
}
