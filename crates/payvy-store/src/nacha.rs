//! NACHA originator configuration and immutable vendor recipient bank details.
//!
//! Sealed byte fields are encrypted by the server's `BankVault` before reaching
//! Postgres and never serialized to JSON.

use chrono::{DateTime, NaiveDate, Utc};
use payvy_domain::Cents;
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

// ── Exported NACHA batches & single-use download tickets ────────────────────

#[derive(Debug, Clone, Serialize)]
pub struct NachaBatch {
    pub id: Uuid,
    pub connection_id: Uuid,
    pub creation_date: NaiveDate,
    pub file_id_modifier: String,
    pub effective_date: NaiveDate,
    pub bill_count: i32,
    pub total_cents: Cents,
    pub filename: String,
    pub sha256: String,
    #[serde(skip_serializing)]
    pub file_sealed: Option<Vec<u8>>,
    pub file_purged_at: Option<DateTime<Utc>>,
    pub download_count: i32,
    pub downloaded_at: Option<DateTime<Utc>>,
    pub downloaded_by: Option<String>,
    pub created_by: String,
    pub created_at: DateTime<Utc>,
    pub closed_at: Option<DateTime<Utc>>,
    pub settled_by: Option<String>,
    pub settled_at: Option<DateTime<Utc>>,
    pub cancelled_by: Option<String>,
    pub cancelled_at: Option<DateTime<Utc>>,
    pub cancel_reason: Option<String>,
}

pub struct NewNachaBatch<'a> {
    pub id: Uuid,
    pub connection_id: Uuid,
    pub creation_date: NaiveDate,
    pub file_id_modifier: &'a str,
    pub effective_date: NaiveDate,
    pub bill_count: i32,
    pub total_cents: Cents,
    pub filename: &'a str,
    pub sha256: &'a str,
    pub file_sealed: &'a [u8],
    pub created_by: &'a str,
    pub created_at: DateTime<Utc>,
}

macro_rules! batch_cols {
    () => {
        "id, connection_id, creation_date, file_id_modifier, effective_date, bill_count, total_cents, filename, sha256, file_sealed, file_purged_at, download_count, downloaded_at, downloaded_by, created_by, created_at, closed_at, settled_by, settled_at, cancelled_by, cancelled_at, cancel_reason"
    };
}

fn batch(r: &sqlx::postgres::PgRow) -> NachaBatch {
    let modifier: String = r.get("file_id_modifier");
    NachaBatch {
        id: r.get("id"),
        connection_id: r.get("connection_id"),
        creation_date: r.get("creation_date"),
        file_id_modifier: modifier.trim().to_owned(),
        effective_date: r.get("effective_date"),
        bill_count: r.get("bill_count"),
        total_cents: r.get("total_cents"),
        filename: r.get("filename"),
        sha256: r.get("sha256"),
        file_sealed: r.get("file_sealed"),
        file_purged_at: r.get("file_purged_at"),
        download_count: r.get("download_count"),
        downloaded_at: r.get("downloaded_at"),
        downloaded_by: r.get("downloaded_by"),
        created_by: r.get("created_by"),
        created_at: r.get("created_at"),
        closed_at: r.get("closed_at"),
        settled_by: r.get("settled_by"),
        settled_at: r.get("settled_at"),
        cancelled_by: r.get("cancelled_by"),
        cancelled_at: r.get("cancelled_at"),
        cancel_reason: r.get("cancel_reason"),
    }
}

/// File ID Modifiers already allocated for `(connection_id, creation_date)`.
pub async fn used_file_id_modifiers(
    tx: &mut Tx,
    connection_id: Uuid,
    creation_date: NaiveDate,
) -> anyhow::Result<Vec<char>> {
    let rows: Vec<String> = sqlx::query_scalar(
        "SELECT file_id_modifier FROM nacha_batches
          WHERE connection_id = $1 AND creation_date = $2",
    )
    .bind(connection_id)
    .bind(creation_date)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows
        .into_iter()
        .filter_map(|s| s.trim().chars().next())
        .collect())
}

pub async fn insert_batch(
    tx: &mut Tx,
    org_id: Uuid,
    new: &NewNachaBatch<'_>,
) -> anyhow::Result<NachaBatch> {
    let row = sqlx::query(concat!(
        "INSERT INTO nacha_batches (
            id, org_id, connection_id, creation_date, file_id_modifier, effective_date,
            bill_count, total_cents, filename, sha256, file_sealed, created_by, created_at
         ) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13)
         RETURNING ",
        batch_cols!()
    ))
    .bind(new.id)
    .bind(org_id)
    .bind(new.connection_id)
    .bind(new.creation_date)
    .bind(new.file_id_modifier)
    .bind(new.effective_date)
    .bind(new.bill_count)
    .bind(new.total_cents)
    .bind(new.filename)
    .bind(new.sha256)
    .bind(new.file_sealed)
    .bind(new.created_by)
    .bind(new.created_at)
    .fetch_one(&mut **tx)
    .await?;
    Ok(batch(&row))
}

/// Locks a batch row for update.
pub async fn get_batch(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<NachaBatch>> {
    let row = sqlx::query(concat!(
        "SELECT ",
        batch_cols!(),
        " FROM nacha_batches WHERE id = $1 FOR UPDATE"
    ))
    .bind(id)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.as_ref().map(batch))
}

/// Reads a batch without taking a row lock.
pub async fn read_batch(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<NachaBatch>> {
    let row = sqlx::query(concat!(
        "SELECT ",
        batch_cols!(),
        " FROM nacha_batches WHERE id = $1"
    ))
    .bind(id)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.as_ref().map(batch))
}

/// Newest first.
pub async fn list_batches(tx: &mut Tx, limit: i64) -> anyhow::Result<Vec<NachaBatch>> {
    let rows = sqlx::query(concat!(
        "SELECT ",
        batch_cols!(),
        " FROM nacha_batches ORDER BY created_at DESC LIMIT $1"
    ))
    .bind(limit)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.iter().map(batch).collect())
}

/// Payment statuses grouped by `nacha_batch_id` so callers can derive each
/// batch's status in one query.
pub async fn batch_payment_statuses(
    tx: &mut Tx,
    batch_ids: &[Uuid],
) -> anyhow::Result<Vec<(Uuid, String)>> {
    let rows = sqlx::query(
        "SELECT nacha_batch_id, status FROM payments
          WHERE nacha_batch_id = ANY($1)
          ORDER BY seq ASC",
    )
    .bind(batch_ids)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows
        .iter()
        .map(|r| (r.get("nacha_batch_id"), r.get("status")))
        .collect())
}

pub async fn record_batch_download(
    tx: &mut Tx,
    batch_id: Uuid,
    actor: &str,
    at: DateTime<Utc>,
) -> anyhow::Result<NachaBatch> {
    let row = sqlx::query(concat!(
        "UPDATE nacha_batches
            SET download_count = download_count + 1,
                downloaded_at = $3,
                downloaded_by = $2
          WHERE id = $1
          RETURNING ",
        batch_cols!()
    ))
    .bind(batch_id)
    .bind(actor)
    .bind(at)
    .fetch_one(&mut **tx)
    .await?;
    Ok(batch(&row))
}

pub async fn mark_batch_settled(
    tx: &mut Tx,
    batch_id: Uuid,
    actor: &str,
    at: DateTime<Utc>,
) -> anyhow::Result<NachaBatch> {
    let row = sqlx::query(concat!(
        "UPDATE nacha_batches
            SET settled_by = $2,
                settled_at = $3,
                closed_at = COALESCE(closed_at, $3)
          WHERE id = $1
          RETURNING ",
        batch_cols!()
    ))
    .bind(batch_id)
    .bind(actor)
    .bind(at)
    .fetch_one(&mut **tx)
    .await?;
    Ok(batch(&row))
}

pub async fn mark_batch_closed(
    tx: &mut Tx,
    batch_id: Uuid,
    at: DateTime<Utc>,
) -> anyhow::Result<NachaBatch> {
    let row = sqlx::query(concat!(
        "UPDATE nacha_batches
            SET closed_at = COALESCE(closed_at, $2)
          WHERE id = $1
          RETURNING ",
        batch_cols!()
    ))
    .bind(batch_id)
    .bind(at)
    .fetch_one(&mut **tx)
    .await?;
    Ok(batch(&row))
}

pub async fn mark_batch_cancelled(
    tx: &mut Tx,
    batch_id: Uuid,
    actor: &str,
    reason: &str,
    at: DateTime<Utc>,
) -> anyhow::Result<NachaBatch> {
    let row = sqlx::query(concat!(
        "UPDATE nacha_batches
            SET cancelled_by = $2,
                cancelled_at = $4,
                cancel_reason = $3,
                closed_at = COALESCE(closed_at, $4)
          WHERE id = $1
          RETURNING ",
        batch_cols!()
    ))
    .bind(batch_id)
    .bind(actor)
    .bind(reason)
    .bind(at)
    .fetch_one(&mut **tx)
    .await?;
    Ok(batch(&row))
}

pub async fn insert_download_ticket(
    tx: &mut Tx,
    org_id: Uuid,
    token_hash: &str,
    batch_id: Uuid,
    actor: &str,
    expires_at: DateTime<Utc>,
) -> anyhow::Result<()> {
    sqlx::query(
        "INSERT INTO nacha_download_tickets (token_hash, org_id, batch_id, actor, expires_at)
         VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(token_hash)
    .bind(org_id)
    .bind(batch_id)
    .bind(actor)
    .bind(expires_at)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Atomically consumes a single-use download ticket if it belongs to `(org_id, actor)`,
/// has not been used, and has not expired.
pub async fn consume_download_ticket(
    tx: &mut Tx,
    org_id: Uuid,
    token_hash: &str,
    actor: &str,
    now: DateTime<Utc>,
) -> anyhow::Result<Option<Uuid>> {
    let row = sqlx::query(
        "UPDATE nacha_download_tickets
            SET used_at = $4
          WHERE token_hash = $1
            AND org_id = $2
            AND actor = $3
            AND used_at IS NULL
            AND expires_at > $4
          RETURNING batch_id",
    )
    .bind(token_hash)
    .bind(org_id)
    .bind(actor)
    .bind(now)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.map(|r| r.get("batch_id")))
}

/// Whether this immutable NACHA recipient (`nacha_recipients.id`) has ever had
/// a settled (`status = 'sent'`) payment on this connection.
pub async fn has_prior_settled_payment_to_recipient(
    tx: &mut Tx,
    connection_id: Uuid,
    recipient_id: &str,
) -> anyhow::Result<bool> {
    let exists: bool = sqlx::query_scalar(
        "SELECT EXISTS (
            SELECT 1
              FROM payments p
              JOIN vendor_payees vp ON vp.id = p.payee_id
             WHERE vp.connection_id = $1
               AND vp.recipient_id = $2
               AND p.status = 'sent'
         )",
    )
    .bind(connection_id)
    .bind(recipient_id)
    .fetch_one(&mut **tx)
    .await?;
    Ok(exists)
}

/// Exported NACHA batches with remaining `'exported'` payments whose effective
/// date is strictly earlier than `cutoff_effective_date` (e.g. > 5 days ago).
pub async fn stale_batches(
    tx: &mut Tx,
    cutoff_effective_date: NaiveDate,
) -> anyhow::Result<Vec<NachaBatch>> {
    let rows = sqlx::query(concat!(
        "SELECT ",
        batch_cols!(),
        " FROM nacha_batches b
          WHERE b.cancelled_at IS NULL
            AND b.effective_date < $1
            AND EXISTS (
                SELECT 1 FROM payments p
                 WHERE p.nacha_batch_id = b.id AND p.status = 'exported'
            )
          ORDER BY b.effective_date ASC, b.created_at ASC"
    ))
    .bind(cutoff_effective_date)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.iter().map(batch).collect())
}

/// Clears `file_sealed` on batches closed on or before `cutoff_closed_at`,
/// keeping `sha256`, totals, and audit metadata intact.
pub async fn purge_expired_files(
    tx: &mut Tx,
    cutoff_closed_at: DateTime<Utc>,
    purged_at: DateTime<Utc>,
) -> anyhow::Result<u64> {
    let res = sqlx::query(
        "UPDATE nacha_batches
            SET file_sealed = NULL,
                file_purged_at = $2
          WHERE closed_at IS NOT NULL
            AND file_sealed IS NOT NULL
            AND closed_at <= $1",
    )
    .bind(cutoff_closed_at)
    .bind(purged_at)
    .execute(&mut **tx)
    .await?;
    Ok(res.rows_affected())
}
