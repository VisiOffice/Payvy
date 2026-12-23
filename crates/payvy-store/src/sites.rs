use crate::Tx;
use chrono::{DateTime, Utc};
use payvy_domain::sites::Expectation;
use serde::Serialize;
pub use sqlx::types::Json;
use uuid::Uuid;

#[derive(Clone, Debug, Serialize, sqlx::FromRow)]
pub struct Site {
    pub id: Uuid,
    pub vendor_id: Uuid,
    pub name: String,
    pub service_address: String,
    pub street_key: String,
    pub vendor_reference: Option<String>,
    pub reference_key: Option<String>,
    pub expectation: Option<Json<Expectation>>,
    pub ledger_segment_ids: Vec<String>,
    pub ledger_connection_id: Option<Uuid>,
    pub retired_at: Option<DateTime<Utc>>,
    pub retired_by: Option<String>,
    pub retirement_reason: Option<String>,
}

/// A site's street key as the current rule reads its address. The column is
/// written when the site is saved; a row saved under an older rule would
/// otherwise stop matching the keys computed now.
fn rekeyed(mut s: Site) -> Site {
    if let Some(key) = payvy_domain::purchase_orders::street_key(&s.service_address) {
        s.street_key = key;
    }
    s
}

pub async fn get(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<Site>> {
    Ok(sqlx::query_as("SELECT * FROM sites WHERE id=$1")
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?
        .map(rekeyed))
}

pub async fn live_address_exists(tx: &mut Tx, vendor: Uuid, street: &str) -> anyhow::Result<bool> {
    Ok(sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM sites WHERE vendor_id=$1 AND street_key=$2 AND retired_at IS NULL)").bind(vendor).bind(street).fetch_one(&mut **tx).await?)
}

pub async fn list(tx: &mut Tx, vendor: Uuid) -> anyhow::Result<Vec<Site>> {
    Ok(sqlx::query_as(
        "SELECT * FROM sites WHERE vendor_id=$1 ORDER BY retired_at NULLS FIRST,lower(name),id",
    )
    .bind(vendor)
    .fetch_all(&mut **tx)
    .await?
    .into_iter()
    .map(rekeyed)
    .collect())
}

pub async fn save(tx: &mut Tx, org: Uuid, s: &Site) -> Result<(), sqlx::Error> {
    sqlx::query("INSERT INTO sites(id,org_id,vendor_id,name,service_address,street_key,vendor_reference,reference_key,expectation,ledger_segment_ids,ledger_connection_id)
        VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11)
        ON CONFLICT(id) DO UPDATE SET name=EXCLUDED.name,vendor_reference=EXCLUDED.vendor_reference,reference_key=EXCLUDED.reference_key,
        expectation=EXCLUDED.expectation,ledger_segment_ids=EXCLUDED.ledger_segment_ids,ledger_connection_id=EXCLUDED.ledger_connection_id,
        retired_at=$12,retired_by=$13,retirement_reason=$14")
        .bind(s.id).bind(org).bind(s.vendor_id).bind(&s.name).bind(&s.service_address).bind(&s.street_key)
        .bind(&s.vendor_reference).bind(&s.reference_key).bind(&s.expectation).bind(&s.ledger_segment_ids).bind(s.ledger_connection_id)
        .bind(s.retired_at).bind(&s.retired_by).bind(&s.retirement_reason).execute(&mut **tx).await?;
    Ok(())
}

pub async fn set_po(tx: &mut Tx, id: Uuid, site: Option<Uuid>, manual: bool) -> anyhow::Result<()> {
    sqlx::query("UPDATE purchase_orders SET site_id=$2,site_assigned_manually=$3 WHERE id=$1")
        .bind(id)
        .bind(site)
        .bind(manual)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

pub async fn card_sites(tx: &mut Tx, card: Uuid) -> anyhow::Result<Vec<Uuid>> {
    Ok(sqlx::query_scalar(
        "SELECT site_id FROM vendor_card_sites WHERE vendor_card_id=$1 ORDER BY site_id",
    )
    .bind(card)
    .fetch_all(&mut **tx)
    .await?)
}

#[derive(sqlx::FromRow, Debug, Clone, Serialize)]
pub struct PeriodRow {
    pub site_id: Uuid,
    pub po_id: Uuid,
    pub po_number: String,
    pub period_start: Option<chrono::NaiveDate>,
    pub period_end: Option<chrono::NaiveDate>,
    pub bill_id: Option<Uuid>,
    pub invoice_number: Option<String>,
    pub state: Option<String>,
    pub amount_cents: Option<i64>,
    pub paid_on: Option<chrono::NaiveDate>,
    pub paid_method: Option<String>,
}

pub async fn period_rows(tx: &mut Tx, ids: &[Uuid]) -> anyhow::Result<Vec<PeriodRow>> {
    if ids.is_empty() {
        return Ok(vec![]);
    }
    let (adjusted_ids, payables) = crate::payables::adjusted_payables(tx, None).await?;
    Ok(sqlx::query_as("SELECT DISTINCT p.site_id,p.id AS po_id,p.po_number,p.period_start,p.period_end,
        b.id AS bill_id,b.invoice_number,b.state,coalesce(d.payable,b.amount_cents) AS amount_cents,b.paid_on,b.paid_method
        FROM purchase_orders p LEFT JOIN po_allocations a ON a.po_id=p.id AND a.state <> 'released'
        LEFT JOIN bills b ON b.id=a.bill_id AND b.vendor_id=p.vendor_id
        LEFT JOIN unnest($2::uuid[],$3::bigint[]) d(id,payable) ON d.id=b.id
        WHERE p.site_id=ANY($1) ORDER BY p.site_id,po_id,bill_id")
        .bind(ids).bind(adjusted_ids).bind(payables).fetch_all(&mut **tx).await?)
}
#[derive(sqlx::FromRow)]
pub struct SiteSettings {
    pub id: Uuid,
    pub last_four: Option<String>,
    pub grace: i32,
    pub tolerance: i64,
}

pub async fn settings(
    tx: &mut Tx,
    ids: &[Uuid],
) -> anyhow::Result<std::collections::HashMap<Uuid, SiteSettings>> {
    let rows = sqlx::query_as::<_, SiteSettings>(
        "SELECT s.id, c.last_four, COALESCE(p.site_grace_days, 10) AS grace,
            COALESCE(p.site_tolerance_cents, 0) AS tolerance FROM sites s
         LEFT JOIN vendor_po_policies p ON p.vendor_id=s.vendor_id AND p.status='active'
         LEFT JOIN vendor_card_sites sc ON sc.site_id=s.id
         LEFT JOIN (vendor_cards c JOIN bank_connections k ON k.id=c.connection_id
            AND k.retired_at IS NULL AND k.mode <> 'read_only')
            ON c.id=sc.vendor_card_id AND c.status='active'
         WHERE s.id=ANY($1)",
    )
    .bind(ids)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.into_iter().map(|r| (r.id, r)).collect())
}

pub async fn by_ids(tx: &mut Tx, ids: &[Uuid]) -> anyhow::Result<Vec<Site>> {
    Ok(sqlx::query_as("SELECT * FROM sites WHERE id=ANY($1)")
        .bind(ids)
        .fetch_all(&mut **tx)
        .await?
        .into_iter()
        .map(rekeyed)
        .collect())
}

pub async fn expected(tx: &mut Tx) -> anyhow::Result<Vec<Site>> {
    Ok(sqlx::query_as("SELECT * FROM sites WHERE expectation IS NOT NULL AND retired_at IS NULL ORDER BY vendor_id,name").fetch_all(&mut **tx).await?.into_iter().map(rekeyed).collect())
}
pub async fn card_id(tx: &mut Tx, site: Uuid) -> anyhow::Result<Option<Uuid>> {
    Ok(
        sqlx::query_scalar("SELECT vendor_card_id FROM vendor_card_sites WHERE site_id=$1")
            .bind(site)
            .fetch_optional(&mut **tx)
            .await?,
    )
}

pub async fn card_scope(tx: &mut Tx, card: Uuid) -> anyhow::Result<Vec<(Uuid, String)>> {
    Ok(sqlx::query_as("SELECT s.id,s.name FROM vendor_card_sites l JOIN sites s ON s.id=l.site_id WHERE l.vendor_card_id=$1 ORDER BY s.name,s.id")
        .bind(card).fetch_all(&mut **tx).await?)
}

/// A site nothing points at: no purchase order is attached to it and no card
/// is scoped to it. Only such a site can be deleted.
pub async fn unused(tx: &mut Tx, id: Uuid) -> anyhow::Result<bool> {
    Ok(sqlx::query_scalar(
        "SELECT NOT EXISTS (SELECT 1 FROM purchase_orders WHERE site_id=$1)
            AND NOT EXISTS (SELECT 1 FROM vendor_card_sites WHERE site_id=$1)",
    )
    .bind(id)
    .fetch_one(&mut **tx)
    .await?)
}

pub async fn delete(tx: &mut Tx, id: Uuid) -> anyhow::Result<()> {
    sqlx::query("DELETE FROM sites WHERE id=$1")
        .bind(id)
        .execute(&mut **tx)
        .await?;
    Ok(())
}
