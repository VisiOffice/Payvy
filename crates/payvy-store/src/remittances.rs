//! Remittance emails to vendors: the company setting (on the
//! notification_settings row), and one durable outbox row per payment,
//! however the payment was made. At most one row per payment source,
//! ever: the unique (org, kind, source) is what refreshing, webhook
//! nudges and worker ticks replay against.

use crate::Tx;
use chrono::{DateTime, Utc};
use serde::Serialize;
use sqlx::{Row, postgres::PgRow};
use uuid::Uuid;

#[derive(Debug, Default, Serialize)]
pub struct RemittanceSettings {
    pub enabled: bool,
    pub reply_to: Option<String>,
    pub updated_at: Option<DateTime<Utc>>,
    pub updated_by: Option<String>,
}

pub async fn remittance_settings(tx: &mut Tx, org: Uuid) -> anyhow::Result<RemittanceSettings> {
    let row = sqlx::query(
        "SELECT remittances, remittance_reply_to, updated_at, updated_by FROM notification_settings WHERE org_id = $1",
    )
    .bind(org)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(match row {
        Some(r) => RemittanceSettings {
            enabled: r.get("remittances"),
            reply_to: r.get("remittance_reply_to"),
            updated_at: r.get("updated_at"),
            updated_by: r.get("updated_by"),
        },
        None => RemittanceSettings::default(),
    })
}

pub async fn set_remittance_settings(
    tx: &mut Tx,
    org: Uuid,
    enabled: bool,
    reply_to: Option<&str>,
    now: DateTime<Utc>,
    actor: &str,
) -> anyhow::Result<()> {
    sqlx::query(
        "INSERT INTO notification_settings (org_id, remittances, remittance_reply_to, updated_at, updated_by) \
         VALUES ($1,$2,$3,$4,$5) \
         ON CONFLICT (org_id) DO UPDATE SET remittances=$2, remittance_reply_to=$3, updated_at=$4, updated_by=$5",
    )
    .bind(org)
    .bind(enabled)
    .bind(reply_to)
    .bind(now)
    .bind(actor)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

#[derive(Debug, Serialize)]
pub struct Remittance {
    pub id: Uuid,
    pub kind: String,
    pub source_id: Uuid,
    pub payment_id: Option<Uuid>,
    pub bill_id: Uuid,
    pub vendor_id: Uuid,
    pub email: String,
    pub bank_memo: Option<String>,
    pub suppressed_by: Option<String>,
    pub status: String,
    pub attempts: i32,
    pub created_at: DateTime<Utc>,
    pub next_attempt_at: DateTime<Utc>,
    pub attempted_at: Option<DateTime<Utc>>,
    pub finished_at: Option<DateTime<Utc>>,
    pub reason: Option<String>,
    pub payment_later: Option<String>,
    /// The payment group this row advises for, when one email covers
    /// several bills paid as one payment.
    pub group_id: Option<Uuid>,
}

fn remittance(r: &PgRow) -> Remittance {
    Remittance {
        id: r.get("id"),
        kind: r.get("kind"),
        source_id: r.get("source_id"),
        payment_id: r.get("payment_id"),
        bill_id: r.get("bill_id"),
        vendor_id: r.get("vendor_id"),
        email: r.get("email"),
        bank_memo: r.get("bank_memo"),
        suppressed_by: r.get("suppressed_by"),
        status: r.get("status"),
        attempts: r.get("attempts"),
        created_at: r.get("created_at"),
        next_attempt_at: r.get("next_attempt_at"),
        attempted_at: r.get("attempted_at"),
        finished_at: r.get("finished_at"),
        reason: r.get("reason"),
        payment_later: r.get("payment_later"),
        group_id: r.get("group_id"),
    }
}

pub struct NewRemittance<'a> {
    pub id: Uuid,
    pub kind: &'a str,
    pub source_id: Uuid,
    pub payment_id: Option<Uuid>,
    pub bill_id: Uuid,
    pub vendor_id: Uuid,
    pub email: &'a str,
    pub bank_memo: Option<&'a str>,
    pub suppressed_by: Option<&'a str>,
    pub status: &'a str,
    pub reason: Option<&'a str>,
    pub now: DateTime<Utc>,
    pub group_id: Option<Uuid>,
}

/// False when a row for this payment already exists: replays add nothing.
pub async fn insert_remittance(
    tx: &mut Tx,
    org: Uuid,
    n: &NewRemittance<'_>,
) -> anyhow::Result<bool> {
    let done = sqlx::query(
        "INSERT INTO remittances (id, org_id, kind, source_id, payment_id, bill_id, vendor_id, \
         email, bank_memo, suppressed_by, status, created_at, next_attempt_at, reason, finished_at, group_id) \
         VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$12,$13, \
         CASE WHEN $11 = 'cancelled' THEN $12 END, $14) ON CONFLICT DO NOTHING",
    )
    .bind(n.id)
    .bind(org)
    .bind(n.kind)
    .bind(n.source_id)
    .bind(n.payment_id)
    .bind(n.bill_id)
    .bind(n.vendor_id)
    .bind(n.email)
    .bind(n.bank_memo)
    .bind(n.suppressed_by)
    .bind(n.status)
    .bind(n.now)
    .bind(n.reason)
    .bind(n.group_id)
    .execute(&mut **tx)
    .await?;
    Ok(done.rows_affected() == 1)
}

pub async fn remittance_get(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<Remittance>> {
    let row = sqlx::query("SELECT id, kind, source_id, payment_id, bill_id, vendor_id, email, bank_memo, suppressed_by, status, attempts, created_at, next_attempt_at, attempted_at, finished_at, reason, payment_later, group_id FROM remittances WHERE id=$1")
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
    Ok(row.as_ref().map(remittance))
}

pub async fn remittance_lock(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<Remittance>> {
    let row = sqlx::query("SELECT id, kind, source_id, payment_id, bill_id, vendor_id, email, bank_memo, suppressed_by, status, attempts, created_at, next_attempt_at, attempted_at, finished_at, reason, payment_later, group_id FROM remittances WHERE id=$1 FOR UPDATE")
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
    Ok(row.as_ref().map(remittance))
}

pub async fn remittance_history(tx: &mut Tx, bill: Uuid) -> anyhow::Result<Vec<Remittance>> {
    let rows = sqlx::query("SELECT id, kind, source_id, payment_id, bill_id, vendor_id, email, bank_memo, suppressed_by, status, attempts, created_at, next_attempt_at, attempted_at, finished_at, reason, payment_later, group_id FROM remittances WHERE bill_id=$1 OR group_id IN (SELECT group_id FROM payments WHERE bill_id=$1 AND group_id IS NOT NULL) OR (kind='card' AND source_id IN (SELECT charge_id FROM card_charge_bills WHERE bill_id=$1)) ORDER BY created_at DESC, id DESC LIMIT 50")
    .bind(bill)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.iter().map(remittance).collect())
}

pub async fn claim_remittance(tx: &mut Tx, id: Uuid, now: DateTime<Utc>) -> anyhow::Result<()> {
    sqlx::query("UPDATE remittances SET status='sending', attempts=attempts+1, attempted_at=$2, reason=NULL WHERE id=$1")
        .bind(id)
        .bind(now)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

pub async fn finish_remittance(
    tx: &mut Tx,
    id: Uuid,
    status: &str,
    reason: Option<&str>,
    now: DateTime<Utc>,
    retry: Option<DateTime<Utc>>,
) -> anyhow::Result<()> {
    sqlx::query("UPDATE remittances SET status=$2, reason=$3, finished_at=$4, next_attempt_at=COALESCE($5,next_attempt_at) WHERE id=$1")
        .bind(id)
        .bind(status)
        .bind(reason)
        .bind(if retry.is_some() { None } else { Some(now) })
        .bind(retry)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

pub async fn remittances_due(tx: &mut Tx, now: DateTime<Utc>) -> anyhow::Result<Vec<Uuid>> {
    Ok(sqlx::query_scalar("SELECT id FROM remittances WHERE (status='queued' AND next_attempt_at <= $1) OR (status='sending' AND attempted_at <= $1 - interval '5 minutes') ORDER BY next_attempt_at, id LIMIT 50")
        .bind(now)
        .fetch_all(&mut **tx)
        .await?)
}

/// A bank payment that changed after its remittance: keep the row's
/// delivery status, and record what later happened to the payment.
pub async fn mark_remittance_payment_later(
    tx: &mut Tx,
    payment_id: Uuid,
    later: &str,
) -> anyhow::Result<bool> {
    let done = sqlx::query(
        "UPDATE remittances SET payment_later=$2 WHERE kind='bank' AND source_id=$1 AND status IN ('sent','logged')",
    )
    .bind(payment_id)
    .bind(later)
    .execute(&mut **tx)
    .await?;
    Ok(done.rows_affected() == 1)
}

/// A person chose, as a payment settled, not to email its remittance:
/// cancel its still-queued row and say who turned it off.
pub async fn suppress_remittance_for_source(
    tx: &mut Tx,
    kind: &str,
    source_id: Uuid,
    by: &str,
    now: DateTime<Utc>,
) -> anyhow::Result<bool> {
    let done = sqlx::query(
        "UPDATE remittances SET status='cancelled', reason='opted_out', suppressed_by=$3, finished_at=$4 \
         WHERE kind=$1 AND source_id=$2 AND status='queued'",
    )
    .bind(kind)
    .bind(source_id)
    .bind(by)
    .bind(now)
    .execute(&mut **tx)
    .await?;
    Ok(done.rows_affected() == 1)
}

/// The release-time "don't email a remittance" choice, kept on the
/// bill for a card charge that pairs with it later. Set at every
/// release (the releaser's name, or cleared when they leave it on).
pub async fn set_bill_remittance_suppression(
    tx: &mut Tx,
    bill_id: Uuid,
    by: Option<&str>,
) -> anyhow::Result<()> {
    sqlx::query("UPDATE bills SET remittance_suppressed_by=$2 WHERE id=$1")
        .bind(bill_id)
        .bind(by)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

pub async fn bill_remittance_suppression(
    tx: &mut Tx,
    bill_id: Uuid,
) -> anyhow::Result<Option<String>> {
    Ok(
        sqlx::query_scalar("SELECT remittance_suppressed_by FROM bills WHERE id=$1")
            .bind(bill_id)
            .fetch_optional(&mut **tx)
            .await?
            .flatten(),
    )
}

pub async fn set_payment_remittance_suppression(
    tx: &mut Tx,
    payment_id: Uuid,
    by: &str,
) -> anyhow::Result<()> {
    sqlx::query("UPDATE payments SET remittance_suppressed_by=$2 WHERE id=$1")
        .bind(payment_id)
        .bind(by)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

pub async fn payment_remittance_suppression(
    tx: &mut Tx,
    payment_id: Uuid,
) -> anyhow::Result<Option<String>> {
    Ok(
        sqlx::query_scalar("SELECT remittance_suppressed_by FROM payments WHERE id=$1")
            .bind(payment_id)
            .fetch_optional(&mut **tx)
            .await?
            .flatten(),
    )
}
