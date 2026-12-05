//! Bill disputes: part of a bill withheld with a reason. The bill keeps
//! the invoiced amount; what is paid is derived (see
//! payvy_domain::bills::payable_cents). At most one open dispute per
//! bill, by unique partial index.

use crate::Tx;
use chrono::{DateTime, Utc};
use serde::Serialize;
use sqlx::{Row, postgres::PgRow};
use uuid::Uuid;

#[derive(Debug, Clone, Serialize)]
pub struct Dispute {
    pub id: Uuid,
    pub bill_id: Uuid,
    pub disputed_cents: i64,
    pub reason: String,
    pub evidence_document_id: Option<Uuid>,
    pub status: String,
    pub outcome: Option<String>,
    pub note: Option<String>,
    pub opened_by: String,
    pub opened_at: DateTime<Utc>,
    pub closed_by: Option<String>,
    pub closed_at: Option<DateTime<Utc>>,
    /// The bill made for the withheld part when the dispute was
    /// withdrawn after this bill had been paid short.
    pub remainder_bill_id: Option<Uuid>,
}

impl Dispute {
    /// Whether this dispute still reduces what its bill pays: open,
    /// closed as written off or credited, or withdrawn after the bill
    /// was paid short (the rest is then a bill of its own).
    pub fn counts(&self) -> bool {
        self.status == "open"
            || matches!(self.outcome.as_deref(), Some("written_off" | "credited"))
            || self.remainder_bill_id.is_some()
    }
}

fn dispute(r: &PgRow) -> Dispute {
    Dispute {
        id: r.get("id"),
        bill_id: r.get("bill_id"),
        disputed_cents: r.get("disputed_cents"),
        reason: r.get("reason"),
        evidence_document_id: r.get("evidence_document_id"),
        status: r.get("status"),
        outcome: r.get("outcome"),
        note: r.get("note"),
        opened_by: r.get("opened_by"),
        opened_at: r.get("opened_at"),
        closed_by: r.get("closed_by"),
        closed_at: r.get("closed_at"),
        remainder_bill_id: r.get("remainder_bill_id"),
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn open_dispute(
    tx: &mut Tx,
    org: Uuid,
    bill_id: Uuid,
    disputed_cents: i64,
    reason: &str,
    evidence_document_id: Option<Uuid>,
    by: &str,
    now: DateTime<Utc>,
) -> anyhow::Result<Dispute> {
    let row = sqlx::query(concat!(
        "INSERT INTO bill_disputes (id, org_id, bill_id, disputed_cents, reason, evidence_document_id, status, opened_by, opened_at) ",
        "VALUES ($1,$2,$3,$4,$5,$6,'open',$7,$8) RETURNING ",
        "id, bill_id, disputed_cents, reason, evidence_document_id, status, outcome, note, opened_by, opened_at, closed_by, closed_at, remainder_bill_id"
    ))
    .bind(Uuid::new_v4())
    .bind(org)
    .bind(bill_id)
    .bind(disputed_cents)
    .bind(reason)
    .bind(evidence_document_id)
    .bind(by)
    .bind(now)
    .fetch_one(&mut **tx)
    .await?;
    Ok(dispute(&row))
}

pub async fn dispute_by_id(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<Dispute>> {
    let row = sqlx::query("SELECT id, bill_id, disputed_cents, reason, evidence_document_id, status, outcome, note, opened_by, opened_at, closed_by, closed_at, remainder_bill_id FROM bill_disputes WHERE id=$1")
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
    Ok(row.as_ref().map(dispute))
}

pub async fn lock_dispute(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<Dispute>> {
    let row = sqlx::query("SELECT id, bill_id, disputed_cents, reason, evidence_document_id, status, outcome, note, opened_by, opened_at, closed_by, closed_at, remainder_bill_id FROM bill_disputes WHERE id=$1 FOR UPDATE")
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
    Ok(row.as_ref().map(dispute))
}

pub async fn open_for_bill(tx: &mut Tx, bill_id: Uuid) -> anyhow::Result<Option<Dispute>> {
    let row = sqlx::query("SELECT id, bill_id, disputed_cents, reason, evidence_document_id, status, outcome, note, opened_by, opened_at, closed_by, closed_at, remainder_bill_id FROM bill_disputes WHERE bill_id=$1 AND status='open'")
        .bind(bill_id)
        .fetch_optional(&mut **tx)
        .await?;
    Ok(row.as_ref().map(dispute))
}

/// The dispute that still reduces what this bill pays, if any.
pub async fn counting_for_bill(tx: &mut Tx, bill_id: Uuid) -> anyhow::Result<Option<Dispute>> {
    let row = sqlx::query("SELECT id, bill_id, disputed_cents, reason, evidence_document_id, status, outcome, note, opened_by, opened_at, closed_by, closed_at, remainder_bill_id FROM bill_disputes WHERE bill_id=$1 AND (status='open' OR outcome IN ('written_off','credited') OR remainder_bill_id IS NOT NULL) ORDER BY (status='open') DESC, opened_at DESC LIMIT 1")
        .bind(bill_id)
        .fetch_optional(&mut **tx)
        .await?;
    Ok(row.as_ref().map(dispute))
}

/// The open dispute, else the most recently closed one.
pub async fn current_for_bill(tx: &mut Tx, bill_id: Uuid) -> anyhow::Result<Option<Dispute>> {
    let row = sqlx::query("SELECT id, bill_id, disputed_cents, reason, evidence_document_id, status, outcome, note, opened_by, opened_at, closed_by, closed_at, remainder_bill_id FROM bill_disputes WHERE bill_id=$1 ORDER BY (status='open') DESC, opened_at DESC LIMIT 1")
        .bind(bill_id)
        .fetch_optional(&mut **tx)
        .await?;
    Ok(row.as_ref().map(dispute))
}

/// Cents that still reduce what this bill pays (see `Dispute::counts`).
/// A bill has at most one such dispute.
pub async fn counting_disputed_cents(tx: &mut Tx, bill_id: Uuid) -> anyhow::Result<i64> {
    Ok(sqlx::query_scalar(
        "SELECT COALESCE(sum(disputed_cents),0)::bigint FROM bill_disputes \
         WHERE bill_id=$1 AND (status='open' OR outcome IN ('written_off','credited') OR remainder_bill_id IS NOT NULL)",
    )
    .bind(bill_id)
    .fetch_one(&mut **tx)
    .await?)
}

// Only disputed bills need a special amount. Pass those sparse adjustments
// into SQL so paging, sort and aggregates all consume the domain calculation.
pub async fn disputed_payables(tx: &mut Tx) -> anyhow::Result<(Vec<Uuid>, Vec<i64>)> {
    disputed_payables_for(tx, None).await
}

pub async fn disputed_payables_for(
    tx: &mut Tx,
    bills: Option<&[Uuid]>,
) -> anyhow::Result<(Vec<Uuid>, Vec<i64>)> {
    let rows = sqlx::query("SELECT b.id,b.amount_cents,sum(d.disputed_cents)::bigint AS disputed
        FROM bill_disputes d JOIN bills b ON b.id=d.bill_id
        WHERE (d.status='open' OR d.outcome IN ('written_off','credited') OR d.remainder_bill_id IS NOT NULL)
          AND ($1::uuid[] IS NULL OR b.id=ANY($1)) GROUP BY b.id").bind(bills).fetch_all(&mut **tx).await?;
    Ok(rows
        .iter()
        .map(|r| {
            (
                r.get::<Uuid, _>("id"),
                payvy_domain::bills::payable_cents(r.get("amount_cents"), r.get("disputed")),
            )
        })
        .unzip())
}

pub async fn close_dispute(
    tx: &mut Tx,
    id: Uuid,
    outcome: &str,
    note: Option<&str>,
    by: &str,
    now: DateTime<Utc>,
) -> anyhow::Result<Option<Dispute>> {
    let row = sqlx::query(concat!(
        "UPDATE bill_disputes SET status='closed', outcome=$2, note=$3, closed_by=$4, closed_at=$5 WHERE id=$1 RETURNING ",
        "id, bill_id, disputed_cents, reason, evidence_document_id, status, outcome, note, opened_by, opened_at, closed_by, closed_at, remainder_bill_id"
    ))
    .bind(id)
    .bind(outcome)
    .bind(note)
    .bind(by)
    .bind(now)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.as_ref().map(dispute))
}

pub async fn list_disputes(
    tx: &mut Tx,
    vendor_id: Option<Uuid>,
    status: Option<&str>,
    limit: i64,
) -> anyhow::Result<Vec<Dispute>> {
    let rows = sqlx::query(
        "SELECT d.id, d.bill_id, d.disputed_cents, d.reason, d.evidence_document_id, d.status, d.outcome, d.note, d.opened_by, d.opened_at, d.closed_by, d.closed_at, d.remainder_bill_id \
         FROM bill_disputes d JOIN bills b ON b.id = d.bill_id \
         WHERE ($1::uuid IS NULL OR b.vendor_id=$1) AND ($2::text IS NULL OR d.status=$2) \
         ORDER BY d.opened_at DESC, d.id DESC LIMIT $3",
    )
    .bind(vendor_id)
    .bind(status)
    .bind(limit)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.iter().map(dispute).collect())
}

/// (count, total cents) of a vendor's open disputes.
pub async fn open_dispute_totals(tx: &mut Tx, vendor_id: Uuid) -> anyhow::Result<(i64, i64)> {
    let row = sqlx::query(
        "SELECT count(*)::bigint AS n, COALESCE(sum(d.disputed_cents),0)::bigint AS total \
         FROM bill_disputes d JOIN bills b ON b.id = d.bill_id \
         WHERE b.vendor_id=$1 AND d.status='open'",
    )
    .bind(vendor_id)
    .fetch_one(&mut **tx)
    .await?;
    Ok((row.get("n"), row.get("total")))
}

/// Records the bill made for the withheld part of a dispute withdrawn
/// after its bill was paid short. From then on the dispute counts
/// again: the original bill was paid less than invoiced.
pub async fn set_dispute_remainder(
    tx: &mut Tx,
    id: Uuid,
    remainder_bill_id: Uuid,
) -> anyhow::Result<()> {
    sqlx::query("UPDATE bill_disputes SET remainder_bill_id=$2 WHERE id=$1")
        .bind(id)
        .bind(remainder_bill_id)
        .execute(&mut **tx)
        .await?;
    Ok(())
}
