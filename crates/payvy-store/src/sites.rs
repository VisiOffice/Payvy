use crate::Tx;
use chrono::{DateTime, Utc};
use payvy_domain::purchase_orders::{reference_key, street_key};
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

/// A present address always decides, even if it has no usable key.
pub fn plain_site<'a>(
    sites: &'a [Site],
    address: Option<&str>,
    reference: Option<&str>,
) -> Option<&'a Site> {
    let street = address.and_then(street_key);
    let reference = reference.map(reference_key).filter(|s| !s.is_empty());
    let mut found = sites.iter().filter(|s| {
        s.retired_at.is_none()
            && if address.is_some() {
                street.as_ref() == Some(&s.street_key)
            } else {
                reference.is_some() && reference == s.reference_key
            }
    });
    let first = found.next()?;
    found.next().is_none().then_some(first)
}

pub async fn get(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<Site>> {
    Ok(sqlx::query_as("SELECT * FROM sites WHERE id=$1")
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?)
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
    .await?)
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
    pub po_id: Option<Uuid>,
    pub po_number: Option<String>,
    pub invoice_date: Option<chrono::NaiveDate>,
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
    let mut rows: Vec<PeriodRow> = sqlx::query_as("SELECT DISTINCT p.site_id,p.id AS po_id,p.po_number,p.period_start,p.period_end,
        b.id AS bill_id,b.invoice_date,b.invoice_number,b.state,coalesce(d.payable,b.amount_cents) AS amount_cents,b.paid_on,b.paid_method
        FROM purchase_orders p LEFT JOIN po_allocations a ON a.po_id=p.id AND a.state <> 'released'
        LEFT JOIN bills b ON b.id=a.bill_id AND b.vendor_id=p.vendor_id
        LEFT JOIN unnest($2::uuid[],$3::bigint[]) d(id,payable) ON d.id=b.id
        WHERE p.site_id=ANY($1) ORDER BY p.site_id,po_id,bill_id")
        .bind(ids).bind(&adjusted_ids).bind(&payables).fetch_all(&mut **tx).await?;
    // An unallocated invoice may inform an expectation if its own hints
    // identify one live site. It does not acquire a site or a card scope.
    let live: Vec<Site> = sqlx::query_as("SELECT * FROM sites WHERE retired_at IS NULL AND vendor_id IN
        (SELECT vendor_id FROM sites WHERE id=ANY($1) AND expectation IS NOT NULL AND retired_at IS NULL)")
        .bind(ids).fetch_all(&mut **tx).await?;
    let mut by_vendor = std::collections::HashMap::<_, Vec<Site>>::new();
    for site in live {
        by_vendor.entry(site.vendor_id).or_default().push(site);
    }
    let vendors: Vec<_> = by_vendor.keys().copied().collect();
    if !vendors.is_empty() {
        #[derive(sqlx::FromRow)]
        struct Unallocated {
            vendor_id: Uuid,
            service_address: Option<String>,
            po_reference: Option<String>,
            bill_id: Uuid,
            invoice_date: chrono::NaiveDate,
            invoice_number: String,
            state: String,
            amount_cents: i64,
            paid_on: Option<chrono::NaiveDate>,
            paid_method: Option<String>,
        }
        let bills = sqlx::query_as::<_,Unallocated>("SELECT b.vendor_id,b.service_address,b.po_reference,
            b.id AS bill_id,b.invoice_date,b.invoice_number,b.state,coalesce(d.payable,b.amount_cents) AS amount_cents,b.paid_on,b.paid_method
            FROM bills b LEFT JOIN unnest($2::uuid[],$3::bigint[]) d(id,payable) ON d.id=b.id
            WHERE b.vendor_id=ANY($1) AND b.state IN ('open','paid') AND (b.service_address IS NOT NULL OR b.po_reference IS NOT NULL)
            AND NOT EXISTS (SELECT 1 FROM po_allocations a WHERE a.bill_id=b.id AND a.state <> 'released')
            ORDER BY b.invoice_date,b.id")
            .bind(&vendors).bind(&adjusted_ids).bind(&payables).fetch_all(&mut **tx).await?;
        for bill in bills {
            if let Some(site) = plain_site(
                &by_vendor[&bill.vendor_id],
                bill.service_address.as_deref(),
                bill.po_reference.as_deref(),
            ) && site.expectation.is_some()
                && ids.contains(&site.id)
            {
                rows.push(PeriodRow {
                    site_id: site.id,
                    po_id: None,
                    po_number: None,
                    period_start: None,
                    period_end: None,
                    bill_id: Some(bill.bill_id),
                    invoice_date: Some(bill.invoice_date),
                    invoice_number: Some(bill.invoice_number),
                    state: Some(bill.state),
                    amount_cents: Some(bill.amount_cents),
                    paid_on: bill.paid_on,
                    paid_method: bill.paid_method,
                });
            }
        }
    }
    Ok(rows)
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
        .await?)
}

pub async fn expected(tx: &mut Tx) -> anyhow::Result<Vec<Site>> {
    Ok(sqlx::query_as("SELECT * FROM sites WHERE expectation IS NOT NULL AND retired_at IS NULL ORDER BY vendor_id,name").fetch_all(&mut **tx).await?)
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
