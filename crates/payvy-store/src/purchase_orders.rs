//! Purchase orders, revisions, lines and the allocation ledger.
//! Every query runs inside the caller's org-scoped transaction (RLS).

use chrono::{DateTime, NaiveDate, Utc};
use payvy_domain::Cents;
use payvy_domain::purchase_orders::Amounts;
use serde::Serialize;
use serde_json::Value;
use sqlx::Row;
use sqlx::postgres::PgRow;
use uuid::Uuid;

use crate::Tx;

#[derive(Debug, Clone, Serialize)]
pub struct Revision {
    pub id: Uuid,
    pub revision: i32,
    pub authorized_cents: Cents,
    pub overage_cents_cap: Option<Cents>,
    pub overage_percent_bp: Option<i32>,
    pub allowance_cents: Cents,
    pub reason: Option<String>,
    pub created_by: String,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PurchaseOrder {
    pub id: Uuid,
    pub vendor_id: Uuid,
    pub vendor_name: String,
    pub po_number: String,
    pub status: String,
    pub currency: String,
    pub owner: Option<String>,
    pub activated_by: Option<String>,
    pub external_source: Option<String>,
    pub external_id: Option<String>,
    pub site_id: Option<Uuid>,
    pub site_assigned_manually: bool,
    pub service_address: Option<String>,
    pub period_start: Option<NaiveDate>,
    pub period_end: Option<NaiveDate>,
    pub vendor_reference: Option<String>,
    pub metadata: Value,
    pub final_period: bool,
    /// Last `po.upsert` body. A person editing the PO clears it.
    #[serde(skip)]
    pub body_hash: Option<String>,
    /// A person edited this PO. A later sync that would change it is refused.
    #[serde(skip)]
    pub person_hold: bool,
    pub lifecycle_reason: Option<String>,
    pub created_by: String,
    pub created_at: DateTime<Utc>,
    #[serde(skip)]
    pub revision: Option<Revision>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PoLine {
    pub id: Uuid,
    pub revision_id: Uuid,
    pub position: i32,
    pub description: String,
    pub quantity: Option<f64>,
    pub unit: Option<String>,
    pub unit_price_cents: Option<Cents>,
    pub amount_cents: Cents,
    pub account: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Allocation {
    pub id: Uuid,
    pub po_id: Uuid,
    pub revision_id: Uuid,
    pub bill_id: Option<Uuid>,
    pub amount_cents: Cents,
    pub state: String,
    pub kind: String,
    pub release_reason: Option<String>,
}

fn revision(r: &PgRow) -> Revision {
    Revision {
        id: r.get("rid"),
        revision: r.get("revision"),
        authorized_cents: r.get("authorized_cents"),
        overage_cents_cap: r.get("overage_cents_cap"),
        overage_percent_bp: r.get("overage_percent_bp"),
        allowance_cents: r.get("allowance_cents"),
        reason: r.get("rreason"),
        created_by: r.get("rcreated_by"),
        created_at: r.get("rcreated_at"),
    }
}

fn po(r: &PgRow) -> PurchaseOrder {
    let rev = r.get::<Option<Uuid>, _>("rid").map(|_| revision(r));
    PurchaseOrder {
        id: r.get("id"),
        vendor_id: r.get("vendor_id"),
        vendor_name: r.get("vendor_name"),
        po_number: r.get("po_number"),
        status: r.get("status"),
        currency: r.get("currency"),
        owner: r.get("owner"),
        activated_by: r.get("activated_by"),
        external_source: r.get("external_source"),
        external_id: r.get("external_id"),
        site_id: r.get("site_id"),
        site_assigned_manually: r.get("site_assigned_manually"),
        service_address: r.get("service_address"),
        period_start: r.get("period_start"),
        period_end: r.get("period_end"),
        vendor_reference: r.get("vendor_reference"),
        metadata: r.get("metadata"),
        final_period: r.get("final_period"),
        body_hash: r.get("body_hash"),
        person_hold: r.get("person_hold"),
        lifecycle_reason: r.get("lifecycle_reason"),
        created_by: r.get("created_by"),
        created_at: r.get("created_at"),
        revision: rev,
    }
}

macro_rules! po_query {
    ($tail:literal) => { concat!("SELECT p.id, p.vendor_id, v.name AS vendor_name, p.po_number, p.status, p.currency, p.owner, p.activated_by, p.external_source, p.external_id, p.site_id, p.site_assigned_manually,p.service_address, p.period_start, p.period_end, p.vendor_reference, p.metadata, p.final_period, p.body_hash, p.person_hold, p.lifecycle_reason, p.created_by, p.created_at, r.id AS rid, r.revision, r.authorized_cents, r.overage_cents_cap, r.overage_percent_bp, r.allowance_cents, r.reason AS rreason, r.created_by AS rcreated_by, r.created_at AS rcreated_at", " FROM purchase_orders p JOIN vendors v ON v.id = p.vendor_id LEFT JOIN LATERAL (SELECT * FROM po_revisions WHERE po_id = p.id ORDER BY revision DESC LIMIT 1) r ON true", $tail) };
}

pub async fn get_po(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<PurchaseOrder>> {
    let row = sqlx::query(po_query!(" WHERE p.id = $1"))
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
    Ok(row.as_ref().map(po))
}

pub async fn list_pos(tx: &mut Tx, vendor_id: Option<Uuid>) -> anyhow::Result<Vec<PurchaseOrder>> {
    list_pos_filtered(
        tx,
        vendor_id,
        None,
        &[],
        &payvy_domain::custom_fields::CustomFilterSlots::default(),
    )
    .await
}

pub async fn list_pos_filtered(
    tx: &mut Tx,
    vendor_id: Option<Uuid>,
    q: Option<&str>,
    text_keys: &[String],
    slots: &payvy_domain::custom_fields::CustomFilterSlots,
) -> anyhow::Result<Vec<PurchaseOrder>> {
    let rows = sqlx::query(po_query!(
        " WHERE ($1::uuid IS NULL OR p.vendor_id = $1)
            AND ($2::text IS NULL OR strpos(lower(p.po_number), lower($2)) > 0
                 OR strpos(lower(v.name), lower($2)) > 0
                 OR strpos(lower(coalesce(p.service_address, '')), lower($2)) > 0
                 OR strpos(lower(coalesce(p.vendor_reference, '')), lower($2)) > 0
                 OR EXISTS (
                     SELECT 1 FROM unnest($3::text[]) AS tk
                     WHERE jsonb_typeof(p.metadata->tk) = 'string'
                       AND strpos(lower(p.metadata->>tk), lower($2)) > 0
                 ))
            AND ($4::text IS NULL OR (p.metadata ? $4 AND (p.metadata->>$4) = ANY($5::text[])))
            AND ($6::text IS NULL OR (p.metadata ? $6 AND (p.metadata->>$6) = ANY($7::text[])))
            AND ($8::text IS NULL OR (p.metadata ? $8 AND (p.metadata->>$8) = ANY($9::text[])))
          ORDER BY p.created_at"
    ))
    .bind(vendor_id)
    .bind(q)
    .bind(text_keys)
    .bind(slots.key(0))
    .bind(slots.vals(0))
    .bind(slots.key(1))
    .bind(slots.vals(1))
    .bind(slots.key(2))
    .bind(slots.vals(2))
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.iter().map(po).collect())
}

/// Lock PO rows in a consistent (sorted) order; multi-PO splits are atomic.
pub async fn lock_pos(tx: &mut Tx, ids: &[Uuid]) -> anyhow::Result<Vec<PurchaseOrder>> {
    let mut sorted = ids.to_vec();
    sorted.sort();
    sorted.dedup();
    let mut out = Vec::new();
    for id in sorted {
        let locked = sqlx::query("SELECT id FROM purchase_orders WHERE id = $1 FOR UPDATE")
            .bind(id)
            .fetch_optional(&mut **tx)
            .await?;
        if locked.is_none() {
            return Ok(out);
        }
        if let Some(p) = get_po(tx, id).await? {
            out.push(p);
        }
    }
    Ok(out)
}

/// `lock_pos` without waiting: None when another transaction holds any of
/// them. For work that can be skipped and done at the next chance, taken
/// while already holding another PO, where waiting could deadlock.
pub async fn try_lock_pos(tx: &mut Tx, ids: &[Uuid]) -> anyhow::Result<Option<Vec<PurchaseOrder>>> {
    let mut sorted = ids.to_vec();
    sorted.sort();
    sorted.dedup();
    let mut out = Vec::new();
    for id in sorted {
        let locked =
            sqlx::query("SELECT id FROM purchase_orders WHERE id = $1 FOR UPDATE SKIP LOCKED")
                .bind(id)
                .fetch_optional(&mut **tx)
                .await?;
        if locked.is_none() {
            return Ok(None);
        }
        if let Some(p) = get_po(tx, id).await? {
            out.push(p);
        }
    }
    Ok(Some(out))
}

pub struct NewPo<'a> {
    pub vendor_id: Uuid,
    pub po_number: &'a str,
    pub currency: &'a str,
    pub owner: Option<&'a str>,
    pub external_source: Option<&'a str>,
    pub external_id: Option<&'a str>,
    pub service_address: Option<&'a str>,
    pub period_start: Option<NaiveDate>,
    pub period_end: Option<NaiveDate>,
    pub created_by: &'a str,
}

pub async fn insert_po(
    tx: &mut Tx,
    org: Uuid,
    n: &NewPo<'_>,
    now: DateTime<Utc>,
) -> anyhow::Result<Uuid> {
    let id = Uuid::new_v4();
    sqlx::query("INSERT INTO purchase_orders (id, org_id, vendor_id, po_number, currency, owner, external_source, external_id, service_address, period_start, period_end, created_by, created_at, updated_at) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$13)")
        .bind(id).bind(org).bind(n.vendor_id).bind(n.po_number).bind(n.currency).bind(n.owner)
        .bind(n.external_source).bind(n.external_id).bind(n.service_address)
        .bind(n.period_start).bind(n.period_end).bind(n.created_by).bind(now)
        .execute(&mut **tx).await?;
    Ok(id)
}

#[derive(Clone)]
pub struct NewLine {
    pub description: String,
    pub quantity: Option<f64>,
    pub unit: Option<String>,
    pub unit_price_cents: Option<Cents>,
    pub amount_cents: Cents,
    pub account: Option<String>,
}

#[allow(clippy::too_many_arguments)]
pub async fn insert_revision(
    tx: &mut Tx,
    org: Uuid,
    po_id: Uuid,
    rev_no: i32,
    authorized: Cents,
    dollar_cap: Option<Cents>,
    percent_bp: Option<i32>,
    allowance: Cents,
    reason: Option<&str>,
    lines: &[NewLine],
    by: &str,
    now: DateTime<Utc>,
) -> anyhow::Result<Uuid> {
    let id = Uuid::new_v4();
    sqlx::query("INSERT INTO po_revisions (id, org_id, po_id, revision, authorized_cents, overage_cents_cap, overage_percent_bp, allowance_cents, reason, created_by, created_at) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11)")
        .bind(id).bind(org).bind(po_id).bind(rev_no).bind(authorized).bind(dollar_cap)
        .bind(percent_bp).bind(allowance).bind(reason).bind(by).bind(now)
        .execute(&mut **tx).await?;
    for (i, l) in lines.iter().enumerate() {
        sqlx::query("INSERT INTO po_lines (id, org_id, po_id, revision_id, position, description, quantity, unit, unit_price_cents, amount_cents, account) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11)")
            .bind(Uuid::new_v4()).bind(org).bind(po_id).bind(id).bind(i as i32 + 1)
            .bind(&l.description).bind(l.quantity).bind(&l.unit).bind(l.unit_price_cents)
            .bind(l.amount_cents).bind(&l.account).execute(&mut **tx).await?;
    }
    sqlx::query("UPDATE purchase_orders SET updated_at = $2 WHERE id = $1")
        .bind(po_id)
        .bind(now)
        .execute(&mut **tx)
        .await?;
    Ok(id)
}

fn po_line(r: &PgRow) -> PoLine {
    PoLine {
        id: r.get("id"),
        revision_id: r.get("revision_id"),
        position: r.get("position"),
        description: r.get("description"),
        quantity: r.get("quantity"),
        unit: r.get("unit"),
        unit_price_cents: r.get("unit_price_cents"),
        amount_cents: r.get("amount_cents"),
        account: r.get("account"),
    }
}

pub async fn lines_for(tx: &mut Tx, revision_id: Uuid) -> anyhow::Result<Vec<PoLine>> {
    let rows = sqlx::query("SELECT id, revision_id, position, description, quantity, unit, unit_price_cents, amount_cents, account FROM po_lines WHERE revision_id = $1 ORDER BY position")
        .bind(revision_id).fetch_all(&mut **tx).await?;
    Ok(rows.iter().map(po_line).collect())
}

pub async fn set_status(
    tx: &mut Tx,
    id: Uuid,
    status: &str,
    activated_by: Option<&str>,
    reason: Option<&str>,
    now: DateTime<Utc>,
) -> anyhow::Result<()> {
    sqlx::query("UPDATE purchase_orders SET status = $2, activated_by = coalesce($3, activated_by), lifecycle_reason = $4, updated_at = $5 WHERE id = $1")
        .bind(id).bind(status).bind(activated_by).bind(reason).bind(now).execute(&mut **tx).await?;
    Ok(())
}

pub async fn amounts(tx: &mut Tx, p: &PurchaseOrder) -> anyhow::Result<Amounts> {
    let rev = p.revision.as_ref();
    let row = sqlx::query("SELECT coalesce(sum(amount_cents) FILTER (WHERE state = 'reserved'),0)::bigint AS reserved, coalesce(sum(amount_cents) FILTER (WHERE state = 'consumed'),0)::bigint AS consumed FROM po_allocations WHERE po_id = $1")
        .bind(p.id).fetch_one(&mut **tx).await?;
    Ok(Amounts {
        authorized_cents: rev.map_or(0, |r| r.authorized_cents),
        reserved_cents: row.get("reserved"),
        consumed_cents: row.get("consumed"),
        allowance_cents: rev.map_or(0, |r| r.allowance_cents),
    })
}

fn alloc(r: &PgRow) -> Allocation {
    Allocation {
        id: r.get("id"),
        po_id: r.get("po_id"),
        revision_id: r.get("revision_id"),
        bill_id: r.get("bill_id"),
        amount_cents: r.get("amount_cents"),
        state: r.get("state"),
        kind: r.get("kind"),
        release_reason: r.get("release_reason"),
    }
}

pub async fn allocations_for(tx: &mut Tx, po_id: Uuid) -> anyhow::Result<Vec<Allocation>> {
    let rows = sqlx::query("SELECT id, po_id, revision_id, bill_id, amount_cents, state, kind, release_reason FROM po_allocations WHERE po_id = $1 ORDER BY created_at")
        .bind(po_id).fetch_all(&mut **tx).await?;
    Ok(rows.iter().map(alloc).collect())
}

/// Lock a bill's live allocation rows for the rest of the transaction,
/// in a stable order. Held across the payment gate's check, a concurrent
/// allocation_reverse (whose UPDATE needs these rows) waits, and its
/// change is then visible to the gate's re-read — never the other way.
pub async fn lock_allocations_for_bill(
    tx: &mut Tx,
    bill_id: Uuid,
) -> anyhow::Result<Vec<Allocation>> {
    let rows = sqlx::query("SELECT id, po_id, revision_id, bill_id, amount_cents, state, kind, release_reason FROM po_allocations WHERE bill_id = $1 AND state <> 'released' ORDER BY seq FOR UPDATE")
        .bind(bill_id).fetch_all(&mut **tx).await?;
    Ok(rows.iter().map(alloc).collect())
}

pub async fn allocations_for_bill(tx: &mut Tx, bill_id: Uuid) -> anyhow::Result<Vec<Allocation>> {
    let rows = sqlx::query("SELECT id, po_id, revision_id, bill_id, amount_cents, state, kind, release_reason FROM po_allocations WHERE bill_id = $1 AND state <> 'released' ORDER BY created_at")
        .bind(bill_id).fetch_all(&mut **tx).await?;
    Ok(rows.iter().map(alloc).collect())
}

#[allow(clippy::too_many_arguments)]
pub async fn insert_allocation(
    tx: &mut Tx,
    org: Uuid,
    po_id: Uuid,
    revision_id: Uuid,
    bill_id: Option<Uuid>,
    amount: Cents,
    state: &str,
    kind: &str,
    actor: &str,
    ext_source: Option<&str>,
    ext_id: Option<&str>,
    source_alloc: Option<&str>,
    now: DateTime<Utc>,
) -> anyhow::Result<Uuid> {
    let id = Uuid::new_v4();
    sqlx::query("INSERT INTO po_allocations (id, org_id, po_id, revision_id, bill_id, amount_cents, state, kind, source_actor, source_external_source, source_external_id, source_allocation_id, created_at, accepted_at, accepted_by) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13, CASE WHEN $7 = 'consumed' THEN $13 END, CASE WHEN $7 = 'consumed' THEN $9 END)")
        .bind(id).bind(org).bind(po_id).bind(revision_id).bind(bill_id).bind(amount)
        .bind(state).bind(kind).bind(actor).bind(ext_source).bind(ext_id).bind(source_alloc).bind(now)
        .execute(&mut **tx).await?;
    Ok(id)
}

pub async fn get_allocation(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<Allocation>> {
    let row = sqlx::query("SELECT id, po_id, revision_id, bill_id, amount_cents, state, kind, release_reason FROM po_allocations WHERE id = $1")
        .bind(id).fetch_optional(&mut **tx).await?;
    Ok(row.as_ref().map(alloc))
}

pub async fn set_allocation_state(
    tx: &mut Tx,
    id: Uuid,
    state: &str,
    by: &str,
    reason: Option<&str>,
    now: DateTime<Utc>,
) -> anyhow::Result<()> {
    sqlx::query("UPDATE po_allocations SET state = $2, accepted_at = CASE WHEN $2 = 'consumed' THEN $3 END, accepted_by = CASE WHEN $2 = 'consumed' THEN $4 END, released_at = CASE WHEN $2 = 'released' THEN $3 END, released_by = CASE WHEN $2 = 'released' THEN $4 END, release_reason = CASE WHEN $2 = 'released' THEN $5 END WHERE id = $1")
        .bind(id).bind(state).bind(now).bind(by).bind(reason).execute(&mut **tx).await?;
    Ok(())
}

#[derive(Default, Debug, Clone, Serialize)]
pub struct VendorSettings {
    pub require_po: bool,
    pub require_funding: bool,
    pub overage_cents_cap: Option<Cents>,
    pub overage_percent_bp: Option<i32>,
}

pub async fn vendor_settings(tx: &mut Tx, vendor_id: Uuid) -> anyhow::Result<VendorSettings> {
    let row = sqlx::query("SELECT require_po, require_funding, overage_cents_cap, overage_percent_bp FROM vendor_po_settings WHERE vendor_id = $1")
        .bind(vendor_id).fetch_optional(&mut **tx).await?;
    Ok(match row {
        Some(r) => VendorSettings {
            require_po: r.get("require_po"),
            require_funding: r.get("require_funding"),
            overage_cents_cap: r.get("overage_cents_cap"),
            overage_percent_bp: r.get("overage_percent_bp"),
        },
        None => VendorSettings {
            require_po: false,
            require_funding: false,
            overage_cents_cap: None,
            overage_percent_bp: None,
        },
    })
}

pub async fn set_vendor_settings(
    tx: &mut Tx,
    org: Uuid,
    vendor_id: Uuid,
    s: &VendorSettings,
    by: &str,
    now: DateTime<Utc>,
) -> anyhow::Result<()> {
    sqlx::query("INSERT INTO vendor_po_settings (id, org_id, vendor_id, require_po, require_funding, overage_cents_cap, overage_percent_bp, updated_by, updated_at) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9) ON CONFLICT (org_id, vendor_id) DO UPDATE SET require_po = $4, require_funding = $5, overage_cents_cap = $6, overage_percent_bp = $7, updated_by = $8, updated_at = $9")
        .bind(Uuid::new_v4()).bind(org).bind(vendor_id).bind(s.require_po).bind(s.require_funding).bind(s.overage_cents_cap).bind(s.overage_percent_bp).bind(by).bind(now)
        .execute(&mut **tx).await?;
    Ok(())
}

pub async fn po_by_number(tx: &mut Tx, po_number: &str) -> anyhow::Result<Option<PurchaseOrder>> {
    let row = sqlx::query("SELECT id FROM purchase_orders WHERE po_number = $1")
        .bind(po_number)
        .fetch_optional(&mut **tx)
        .await?;
    match row {
        Some(r) => get_po(tx, r.get("id")).await,
        None => Ok(None),
    }
}

pub async fn po_by_external(
    tx: &mut Tx,
    source: &str,
    ext_id: &str,
) -> anyhow::Result<Option<PurchaseOrder>> {
    let row = sqlx::query(
        "SELECT id FROM purchase_orders WHERE external_source = $1 AND external_id = $2",
    )
    .bind(source)
    .bind(ext_id)
    .fetch_optional(&mut **tx)
    .await?;
    match row {
        Some(r) => get_po(tx, r.get("id")).await,
        None => Ok(None),
    }
}

pub async fn update_po_details(
    tx: &mut Tx,
    id: Uuid,
    owner: Option<&str>,
    service_address: Option<&str>,
    period_start: Option<NaiveDate>,
    period_end: Option<NaiveDate>,
    now: DateTime<Utc>,
) -> anyhow::Result<()> {
    sqlx::query("UPDATE purchase_orders SET owner = $2, service_address = $3, period_start = $4, period_end = $5, updated_at = $6 WHERE id = $1")
        .bind(id).bind(owner).bind(service_address).bind(period_start).bind(period_end).bind(now)
        .execute(&mut **tx).await?;
    Ok(())
}

#[derive(Debug, Clone, Serialize)]
pub struct Override {
    pub id: Uuid,
    pub bill_id: Uuid,
    pub exception_kind: String,
    pub authorized_excess_cents: Cents,
    pub bill_amount_cents: Cents,
    pub fingerprint: String,
    pub reason: String,
    pub created_by: String,
}

#[allow(clippy::too_many_arguments)]
pub async fn insert_override(
    tx: &mut Tx,
    org: Uuid,
    bill_id: Uuid,
    kind: &str,
    excess: Cents,
    bill_amount: Cents,
    fingerprint: &str,
    reason: &str,
    by: &str,
    now: DateTime<Utc>,
) -> anyhow::Result<Uuid> {
    let id = Uuid::new_v4();
    sqlx::query("INSERT INTO po_overrides (id, org_id, bill_id, exception_kind, authorized_excess_cents, bill_amount_cents, fingerprint, reason, created_by, created_at) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10)")
        .bind(id).bind(org).bind(bill_id).bind(kind).bind(excess).bind(bill_amount).bind(fingerprint).bind(reason).bind(by).bind(now)
        .execute(&mut **tx).await?;
    Ok(id)
}

fn bill_override(r: &PgRow) -> Override {
    Override {
        id: r.get("id"),
        bill_id: r.get("bill_id"),
        exception_kind: r.get("exception_kind"),
        authorized_excess_cents: r.get("authorized_excess_cents"),
        bill_amount_cents: r.get("bill_amount_cents"),
        fingerprint: r.get("fingerprint"),
        reason: r.get("reason"),
        created_by: r.get("created_by"),
    }
}

/// Every override ever recorded for this bill, newest first.
pub async fn overrides_for_bill(tx: &mut Tx, bill_id: Uuid) -> anyhow::Result<Vec<Override>> {
    let rows = sqlx::query("SELECT id, bill_id, exception_kind, authorized_excess_cents, bill_amount_cents, fingerprint, reason, created_by FROM po_overrides WHERE bill_id = $1 ORDER BY created_at DESC")
        .bind(bill_id).fetch_all(&mut **tx).await?;
    Ok(rows.iter().map(bill_override).collect())
}

pub async fn latest_override(tx: &mut Tx, bill_id: Uuid) -> anyhow::Result<Option<Override>> {
    let row = sqlx::query("SELECT id, bill_id, exception_kind, authorized_excess_cents, bill_amount_cents, fingerprint, reason, created_by FROM po_overrides WHERE bill_id = $1 ORDER BY created_at DESC LIMIT 1")
        .bind(bill_id).fetch_optional(&mut **tx).await?;
    Ok(row.map(|r| Override {
        id: r.get("id"),
        bill_id: r.get("bill_id"),
        exception_kind: r.get("exception_kind"),
        authorized_excess_cents: r.get("authorized_excess_cents"),
        bill_amount_cents: r.get("bill_amount_cents"),
        fingerprint: r.get("fingerprint"),
        reason: r.get("reason"),
        created_by: r.get("created_by"),
    }))
}

pub async fn bill_has_signal(tx: &mut Tx, bill_id: Uuid, key: &str) -> anyhow::Result<bool> {
    let row = sqlx::query("SELECT id FROM signals WHERE bill_id = $1 AND key = $2")
        .bind(bill_id)
        .bind(key)
        .fetch_optional(&mut **tx)
        .await?;
    Ok(row.is_some())
}

/// Release every live allocation for a bill (bill rejected/voided). Returns
/// the allocations released so the caller can emit one event each.
pub async fn reverse_allocations_for_bill(
    tx: &mut Tx,
    bill_id: Uuid,
    by: &str,
    reason: &str,
    now: DateTime<Utc>,
) -> anyhow::Result<Vec<Allocation>> {
    let allocs = allocations_for_bill(tx, bill_id).await?;
    for a in &allocs {
        set_allocation_state(tx, a.id, "released", by, Some(reason), now).await?;
    }
    Ok(allocs)
}

/// The company-wide purchase-orders switch. No row means off.
#[derive(Debug, Clone, Serialize)]
pub struct CompanySettings {
    pub enabled: bool,
    pub updated_at: Option<DateTime<Utc>>,
    pub updated_by: Option<String>,
}

pub async fn company_settings(tx: &mut Tx) -> anyhow::Result<CompanySettings> {
    let row = sqlx::query("SELECT enabled, updated_at, updated_by FROM po_company_settings")
        .fetch_optional(&mut **tx)
        .await?;
    Ok(match row {
        Some(r) => CompanySettings {
            enabled: r.get("enabled"),
            updated_at: Some(r.get("updated_at")),
            updated_by: Some(r.get("updated_by")),
        },
        None => CompanySettings {
            enabled: false,
            updated_at: None,
            updated_by: None,
        },
    })
}

pub async fn set_company_settings(
    tx: &mut Tx,
    org: Uuid,
    enabled: bool,
    by: &str,
    now: DateTime<Utc>,
) -> anyhow::Result<()> {
    sqlx::query("INSERT INTO po_company_settings (org_id, enabled, updated_at, updated_by) VALUES ($1, $2, $3, $4) ON CONFLICT (org_id) DO UPDATE SET enabled = $2, updated_at = $3, updated_by = $4")
        .bind(org).bind(enabled).bind(now).bind(by)
        .execute(&mut **tx).await?;
    Ok(())
}

/// Serializes changes to the switch, so a no-op is judged against the
/// value that is really there.
pub async fn lock_company_settings(tx: &mut Tx, org: Uuid) -> anyhow::Result<()> {
    sqlx::query(
        "SELECT pg_advisory_xact_lock(hashtextextended('payvy.po_settings.' || $1::text, 0))",
    )
    .bind(org)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

// ── The enumerated policy registry ───────────────────────────────────────

#[derive(Debug, Clone, Serialize)]
pub struct PolicyVersion {
    pub site_expectation: String,
    pub site_grace_days: i32,
    pub site_tolerance_cents: i64,
    pub id: Uuid,
    /// None for the company default policy; Some(vendor_id) for a vendor's own policy.
    pub vendor_id: Option<Uuid>,
    pub version: i32,
    pub status: String,
    /// flag_only | require_full_cover (payvy-domain::purchase_orders::OverPeriod)
    pub over_period: String,
    /// flag_only | enforce (payvy-domain::purchase_orders::QuantityMatching)
    pub quantity_matching: String,
    /// person_confirms | accept_from_source (payvy-domain::purchase_orders::PaidOutside)
    pub paid_outside: String,
    /// plain | suggest | auto (payvy-domain::purchase_orders::PoMatching)
    pub matching: String,
    /// invoice_date | nearest_start (payvy-domain::purchase_orders::PeriodRule)
    pub period_rule: String,
    /// settled | held (payvy-domain::purchase_orders::FundingCounts)
    pub funding_counts: String,
    pub reason: Option<String>,
    pub created_by: String,
    pub created_at: DateTime<Utc>,
}

fn policy_version(r: &PgRow) -> PolicyVersion {
    PolicyVersion {
        site_expectation: r.get("site_expectation"),
        site_grace_days: r.get("site_grace_days"),
        site_tolerance_cents: r.get("site_tolerance_cents"),
        id: r.get("id"),
        vendor_id: r.get("vendor_id"),
        version: r.get("version"),
        status: r.get("status"),
        over_period: r.get("over_period"),
        quantity_matching: r.get("quantity_matching"),
        paid_outside: r.get("paid_outside"),
        matching: r.get("matching"),
        period_rule: r.get("period_rule"),
        funding_counts: r.get("funding_counts"),
        reason: r.get("reason"),
        created_by: r.get("created_by"),
        created_at: r.get("created_at"),
    }
}

macro_rules! policy_cols {
    () => {
        "id, vendor_id, version, status, over_period, quantity_matching, paid_outside, matching, period_rule, funding_counts, site_expectation, site_grace_days, site_tolerance_cents, reason, created_by, created_at"
    };
}

/// The active policy version for one scope: a vendor (`Some(vendor_id)`),
/// or the company default (`None`).
pub async fn current_policy(
    tx: &mut Tx,
    vendor_id: Option<Uuid>,
) -> anyhow::Result<Option<PolicyVersion>> {
    let row = match vendor_id {
        Some(vid) => {
            sqlx::query(concat!(
                "SELECT ",
                policy_cols!(),
                " FROM vendor_po_policies WHERE vendor_id = $1 AND status = 'active'"
            ))
            .bind(vid)
            .fetch_optional(&mut **tx)
            .await?
        }
        None => {
            sqlx::query(concat!(
                "SELECT ",
                policy_cols!(),
                " FROM vendor_po_policies WHERE vendor_id IS NULL AND status = 'active'"
            ))
            .fetch_optional(&mut **tx)
            .await?
        }
    };
    Ok(row.as_ref().map(policy_version))
}

/// The policy version in force for `vendor_id`: its own active version,
/// else the company default active version, else None (built-in defaults).
pub async fn effective_policy(
    tx: &mut Tx,
    vendor_id: Uuid,
) -> anyhow::Result<Option<PolicyVersion>> {
    if let Some(v) = current_policy(tx, Some(vendor_id)).await? {
        return Ok(Some(v));
    }
    current_policy(tx, None).await
}

pub async fn policy_by_id(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<PolicyVersion>> {
    let row = sqlx::query(concat!(
        "SELECT ",
        policy_cols!(),
        " FROM vendor_po_policies WHERE id = $1"
    ))
    .bind(id)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.as_ref().map(policy_version))
}

/// Serialize concurrent updates to the company default PO policy.
pub async fn lock_default_policy(tx: &mut Tx, org: Uuid) -> anyhow::Result<()> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("po_policy_default:{org}"))
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// A person's change: the active version for this scope (vendor or company
/// default) is superseded and a new one takes its place. Old versions are
/// never edited, so a bill's pin keeps meaning what it meant when the bill
/// was created.
#[allow(clippy::too_many_arguments)]
pub async fn set_policy(
    tx: &mut Tx,
    org: Uuid,
    vendor_id: Option<Uuid>,
    over_period: &str,
    quantity_matching: &str,
    paid_outside: &str,
    matching: &str,
    period_rule: &str,
    funding_counts: &str,
    site_expectation: &str,
    site_grace_days: i32,
    site_tolerance_cents: i64,
    reason: Option<&str>,
    by: &str,
    now: DateTime<Utc>,
) -> anyhow::Result<PolicyVersion> {
    // Serialize policy changes per scope: two first-ever sets would
    // otherwise both compute version 1 and one would fail on the unique
    // constraint instead of superseding (or refusing) cleanly.
    let version: i32 = match vendor_id {
        Some(vid) => {
            sqlx::query("SELECT id FROM vendors WHERE id = $1 FOR UPDATE")
                .bind(vid)
                .execute(&mut **tx)
                .await?;
            sqlx::query(
                "UPDATE vendor_po_policies SET status = 'superseded' WHERE vendor_id = $1 AND status = 'active'",
            )
            .bind(vid)
            .execute(&mut **tx)
            .await?;
            sqlx::query(
                "SELECT COALESCE(MAX(version), 0) + 1 AS v FROM vendor_po_policies WHERE vendor_id = $1",
            )
            .bind(vid)
            .fetch_one(&mut **tx)
            .await?
            .get("v")
        }
        None => {
            lock_default_policy(tx, org).await?;
            sqlx::query(
                "UPDATE vendor_po_policies SET status = 'superseded' WHERE vendor_id IS NULL AND status = 'active'",
            )
            .execute(&mut **tx)
            .await?;
            sqlx::query(
                "SELECT COALESCE(MAX(version), 0) + 1 AS v FROM vendor_po_policies WHERE vendor_id IS NULL",
            )
            .fetch_one(&mut **tx)
            .await?
            .get("v")
        }
    };
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO vendor_po_policies (id, org_id, vendor_id, version, status, over_period, quantity_matching, paid_outside, matching, period_rule, funding_counts, reason, created_by, created_at, site_expectation, site_grace_days, site_tolerance_cents) VALUES ($1,$2,$3,$4,'active',$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16)",
    )
    .bind(id)
    .bind(org)
    .bind(vendor_id)
    .bind(version)
    .bind(over_period)
    .bind(quantity_matching)
    .bind(paid_outside)
    .bind(matching)
    .bind(period_rule)
    .bind(funding_counts)
    .bind(reason)
    .bind(by)
    .bind(now)
    .bind(site_expectation)
    .bind(site_grace_days)
    .bind(site_tolerance_cents)
    .execute(&mut **tx)
    .await?;
    policy_by_id(tx, id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("the policy version just written is missing"))
}

/// One bill's stake in a PO: when it first allocated, how much of the
/// bill this PO carries (the split share), and its lines.
#[derive(Debug, Clone)]
pub struct AllocatedBill {
    pub bill_id: Uuid,
    pub first_seq: i64,
    pub allocated_cents: Cents,
    /// The bill's live allocations across every PO: the denominator of
    /// its split share, so an unallocated remainder never shrinks it.
    pub total_allocated_cents: Cents,
    pub bill_amount_cents: Cents,
    pub lines: Vec<payvy_domain::bills::Line>,
}

/// Every bill with a live (not released) allocation to this PO, once each
/// (a bill may hold several allocations), in first-allocation order.
pub async fn allocated_bill_lines(tx: &mut Tx, po_id: Uuid) -> anyhow::Result<Vec<AllocatedBill>> {
    Ok(allocated_lines_by_po(tx, &[po_id])
        .await?
        .remove(&po_id)
        .unwrap_or_default())
}

async fn allocated_lines_by_po(
    tx: &mut Tx,
    po_ids: &[Uuid],
) -> anyhow::Result<std::collections::HashMap<Uuid, Vec<AllocatedBill>>> {
    let rows = sqlx::query(
        "WITH per_bill AS (\
             SELECT a.po_id,a.bill_id, min(a.seq) AS first_seq, sum(a.amount_cents)::bigint AS allocated, \
                    (SELECT sum(x.amount_cents)::bigint FROM po_allocations x \
                      WHERE x.bill_id = a.bill_id AND x.state <> 'released') AS total_allocated \
             FROM po_allocations a \
             WHERE a.po_id = ANY($1) AND a.state <> 'released' AND a.bill_id IS NOT NULL \
             GROUP BY a.po_id,a.bill_id) \
         SELECT pb.po_id,pb.bill_id AS bill_id, pb.first_seq AS first_seq, pb.allocated AS allocated, pb.total_allocated AS total_allocated, \
                b.amount_cents AS bill_amount, bl.description, bl.amount_cents, bl.account, \
                bl.quantity_micro, bl.unit, bl.unit_price_cents \
         FROM per_bill pb \
         JOIN bills b ON b.id = pb.bill_id \
         JOIN bill_lines bl ON bl.bill_id = pb.bill_id \
         ORDER BY pb.po_id,pb.first_seq, pb.bill_id, bl.position",
    )
    .bind(po_ids)
    .fetch_all(&mut **tx)
    .await?;
    let mut grouped = std::collections::HashMap::<Uuid, Vec<AllocatedBill>>::new();
    for r in &rows {
        let bill_id: Uuid = r.get("bill_id");
        let micro: Option<i64> = r.get("quantity_micro");
        let line = payvy_domain::bills::Line {
            description: r.get("description"),
            amount_cents: r.get("amount_cents"),
            account: r.get("account"),
            quantity: micro.map(payvy_domain::invoice_evidence::format_micro),
            unit: r.get("unit"),
            unit_price_cents: r.get("unit_price_cents"),
        };
        let out = grouped.entry(r.get("po_id")).or_default();
        match out.last_mut().filter(|b| b.bill_id == bill_id) {
            Some(b) => b.lines.push(line),
            None => out.push(AllocatedBill {
                bill_id,
                first_seq: r.get("first_seq"),
                allocated_cents: r.get("allocated"),
                total_allocated_cents: r.get("total_allocated"),
                bill_amount_cents: r.get("bill_amount"),
                lines: vec![line],
            }),
        }
    }
    Ok(grouped)
}

/// Lock the PO with this external id, if it exists.
pub async fn lock_po_by_external(
    tx: &mut Tx,
    source: &str,
    ext_id: &str,
) -> anyhow::Result<Option<PurchaseOrder>> {
    let row = sqlx::query(
        "SELECT id FROM purchase_orders WHERE external_source = $1 AND external_id = $2 FOR UPDATE",
    )
    .bind(source)
    .bind(ext_id)
    .fetch_optional(&mut **tx)
    .await?;
    match row {
        Some(r) => get_po(tx, r.get("id")).await,
        None => Ok(None),
    }
}

pub struct FeedFields<'a> {
    pub owner: Option<&'a str>,
    /// When false, an update leaves the stored owner alone. An omitted
    /// owner and an owner sent as empty both arrive as `None`, so the
    /// caller says which one this request was.
    pub write_owner: bool,
    pub service_address: Option<&'a str>,
    pub period_start: Option<NaiveDate>,
    pub period_end: Option<NaiveDate>,
    pub vendor_reference: Option<&'a str>,
    pub metadata: &'a Value,
    pub final_period: bool,
    pub body_hash: Option<&'a str>,
}

pub struct NewFeedPo<'a> {
    pub vendor_id: Uuid,
    pub po_number: &'a str,
    pub external_source: &'a str,
    pub external_id: &'a str,
    pub created_by: &'a str,
    pub feed: FeedFields<'a>,
}

/// Insert a PO. `None` means another transaction already holds this external id.
pub async fn insert_feed_po(
    tx: &mut Tx,
    org: Uuid,
    po: &NewFeedPo<'_>,
    now: DateTime<Utc>,
) -> anyhow::Result<Option<Uuid>> {
    let id = Uuid::new_v4();
    let row = sqlx::query(
        "INSERT INTO purchase_orders (id, org_id, vendor_id, po_number, owner, external_source, external_id, service_address, period_start, period_end, vendor_reference, metadata, final_period, body_hash, created_by, created_at, updated_at) \
         VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16,$16) \
         ON CONFLICT (org_id, external_source, external_id) WHERE external_source IS NOT NULL DO NOTHING \
         RETURNING id",
    )
    .bind(id)
    .bind(org)
    .bind(po.vendor_id)
    .bind(po.po_number)
    .bind(po.feed.owner)
    .bind(po.external_source)
    .bind(po.external_id)
    .bind(po.feed.service_address)
    .bind(po.feed.period_start)
    .bind(po.feed.period_end)
    .bind(po.feed.vendor_reference)
    .bind(po.feed.metadata)
    .bind(po.feed.final_period)
    .bind(po.feed.body_hash)
    .bind(po.created_by)
    .bind(now)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.map(|r| r.get("id")))
}

pub async fn update_feed(
    tx: &mut Tx,
    id: Uuid,
    feed: &FeedFields<'_>,
    now: DateTime<Utc>,
) -> anyhow::Result<()> {
    sqlx::query(
        "UPDATE purchase_orders SET owner = CASE WHEN $2 THEN $3 ELSE owner END, service_address = $4, period_start = $5, period_end = $6, vendor_reference = $7, metadata = $8, final_period = $9, body_hash = $10, updated_at = $11 WHERE id = $1",
    )
    .bind(id)
    .bind(feed.write_owner)
    .bind(feed.owner)
    .bind(feed.service_address)
    .bind(feed.period_start)
    .bind(feed.period_end)
    .bind(feed.vendor_reference)
    .bind(feed.metadata)
    .bind(feed.final_period)
    .bind(feed.body_hash)
    .bind(now)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// A person's edit is no longer the last synced body, and a later sync cannot change it.
pub async fn hold_for_person(tx: &mut Tx, id: Uuid, now: DateTime<Utc>) -> anyhow::Result<()> {
    sqlx::query(
        "UPDATE purchase_orders SET body_hash = NULL, person_hold = true, updated_at = $2 WHERE id = $1",
    )
    .bind(id)
    .bind(now)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// A person lifted the hold. The stored body hash stays unset until the next sync.
pub async fn clear_person_hold(tx: &mut Tx, id: Uuid, now: DateTime<Utc>) -> anyhow::Result<()> {
    sqlx::query("UPDATE purchase_orders SET person_hold = false, updated_at = $2 WHERE id = $1")
        .bind(id)
        .bind(now)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

#[derive(Debug, Clone)]
pub struct SourceAuth {
    pub id: Uuid,
    pub source: String,
    pub key_id: Uuid,
    pub max_cents: Cents,
    pub owner: String,
    pub authorized_by: String,
    pub revoked_at: Option<DateTime<Utc>>,
}

fn source_auth_row(r: &PgRow) -> SourceAuth {
    SourceAuth {
        id: r.get("id"),
        source: r.get("source"),
        key_id: r.get("key_id"),
        max_cents: r.get("max_cents"),
        owner: r.get("owner"),
        authorized_by: r.get("authorized_by"),
        revoked_at: r.get("revoked_at"),
    }
}

/// Active authorizations for this key and vendor. The caller picks the
/// one whose stored source matches. A revoked key matches nothing.
/// The authorization rows are locked for the transaction, so a feed
/// write checked against this list settles before or after a concurrent
/// add/remove of vendors, never in the middle of it.
pub async fn active_auths_for_key(
    tx: &mut Tx,
    key_id: Uuid,
    vendor_id: Uuid,
) -> anyhow::Result<Vec<SourceAuth>> {
    let rows = sqlx::query(
        "SELECT a.id, a.source, a.key_id, a.max_cents, a.owner, a.authorized_by, a.revoked_at \
         FROM po_source_authorizations a \
         JOIN po_source_authorization_vendors v ON v.authorization_id = a.id \
         JOIN api_keys k ON k.id = a.key_id AND k.revoked_at IS NULL \
         WHERE a.revoked_at IS NULL AND a.key_id = $1 AND v.vendor_id = $2 \
         FOR UPDATE OF a",
    )
    .bind(key_id)
    .bind(vendor_id)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.iter().map(source_auth_row).collect())
}

/// This key may close or cancel a PO of this source and vendor.
pub async fn key_can_end(
    tx: &mut Tx,
    key_id: Uuid,
    source: &str,
    vendor_id: Uuid,
) -> anyhow::Result<bool> {
    let row = sqlx::query(
        "SELECT 1 AS ok FROM po_source_authorizations a \
         JOIN po_source_authorization_vendors v ON v.authorization_id = a.id \
         JOIN api_keys k ON k.id = a.key_id AND k.revoked_at IS NULL \
         WHERE a.revoked_at IS NULL AND a.key_id = $1 AND a.source = $2 AND v.vendor_id = $3 \
         LIMIT 1",
    )
    .bind(key_id)
    .bind(source)
    .bind(vendor_id)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.is_some())
}

/// Some unrevoked authorization already covers this source.
pub async fn source_has_active_auth(tx: &mut Tx, source: &str) -> anyhow::Result<bool> {
    let row = sqlx::query(
        "SELECT 1 AS ok FROM po_source_authorizations \
         WHERE revoked_at IS NULL AND source = $1 LIMIT 1",
    )
    .bind(source)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.is_some())
}

pub async fn source_auth(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<SourceAuth>> {
    let row = sqlx::query(
        "SELECT id, source, key_id, max_cents, owner, authorized_by, revoked_at FROM po_source_authorizations WHERE id = $1",
    )
    .bind(id)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.as_ref().map(source_auth_row))
}

pub async fn lock_vendors(tx: &mut Tx, vendor_ids: &[Uuid]) -> anyhow::Result<usize> {
    let rows = sqlx::query("SELECT id FROM vendors WHERE id = ANY($1) ORDER BY id FOR UPDATE")
        .bind(vendor_ids)
        .fetch_all(&mut **tx)
        .await?;
    Ok(rows.len())
}

/// Vendors in `vendor_ids` that already have an active authorization for `source`.
pub async fn vendors_already_authorized(
    tx: &mut Tx,
    source: &str,
    vendor_ids: &[Uuid],
) -> anyhow::Result<Vec<Uuid>> {
    let rows = sqlx::query(
        "SELECT v.vendor_id FROM po_source_authorizations a \
         JOIN po_source_authorization_vendors v ON v.authorization_id = a.id \
         WHERE a.revoked_at IS NULL AND a.source = $1 AND v.vendor_id = ANY($2) \
         FOR UPDATE OF a",
    )
    .bind(source)
    .bind(vendor_ids)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.iter().map(|r| r.get("vendor_id")).collect())
}

pub struct NewSourceAuth<'a> {
    pub source: &'a str,
    pub key_id: Uuid,
    pub max_cents: Cents,
    pub owner: &'a str,
    pub vendor_ids: &'a [Uuid],
    pub by: &'a str,
}

pub async fn insert_source_auth(
    tx: &mut Tx,
    org: Uuid,
    auth: &NewSourceAuth<'_>,
    now: DateTime<Utc>,
) -> anyhow::Result<Uuid> {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO po_source_authorizations (id, org_id, source, key_id, max_cents, owner, authorized_by, created_at) VALUES ($1,$2,$3,$4,$5,$6,$7,$8)",
    )
    .bind(id)
    .bind(org)
    .bind(auth.source)
    .bind(auth.key_id)
    .bind(auth.max_cents)
    .bind(auth.owner)
    .bind(auth.by)
    .bind(now)
    .execute(&mut **tx)
    .await?;
    for vendor_id in auth.vendor_ids {
        sqlx::query(
            "INSERT INTO po_source_authorization_vendors (org_id, authorization_id, vendor_id) VALUES ($1,$2,$3)",
        )
        .bind(org)
        .bind(id)
        .bind(vendor_id)
        .execute(&mut **tx)
        .await?;
    }
    Ok(id)
}

/// A standing authorization as Settings > Purchase orders lists it.
#[derive(Debug, Clone, serde::Serialize)]
pub struct SourceAuthListing {
    pub id: Uuid,
    pub source: String,
    pub key_id: Uuid,
    /// The key's actor, and whether the key itself was revoked since.
    pub key_actor: Option<String>,
    pub key_revoked: bool,
    pub vendors: Vec<SourceAuthVendor>,
    pub max_cents: Cents,
    pub owner: String,
    pub authorized_by: String,
    pub created_at: DateTime<Utc>,
    pub revoked_at: Option<DateTime<Utc>>,
    pub revoked_by: Option<String>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct SourceAuthVendor {
    pub id: Uuid,
    pub name: String,
}

/// Every authorization, standing ones first, newest first.
pub async fn list_source_auths(tx: &mut Tx) -> anyhow::Result<Vec<SourceAuthListing>> {
    let rows = sqlx::query(
        "SELECT a.id, a.source, a.key_id, k.actor AS key_actor, \
                (k.id IS NULL OR k.revoked_at IS NOT NULL) AS key_revoked, \
                a.max_cents, a.owner, a.authorized_by, a.created_at, a.revoked_at, a.revoked_by, \
                coalesce(array_agg(vd.id ORDER BY vd.name) FILTER (WHERE vd.id IS NOT NULL), '{}') AS vendor_ids, \
                coalesce(array_agg(vd.name ORDER BY vd.name) FILTER (WHERE vd.id IS NOT NULL), '{}') AS vendor_names \
         FROM po_source_authorizations a \
         LEFT JOIN api_keys k ON k.id = a.key_id \
         LEFT JOIN po_source_authorization_vendors v ON v.authorization_id = a.id \
         LEFT JOIN vendors vd ON vd.id = v.vendor_id \
         GROUP BY a.id, k.id \
         ORDER BY (a.revoked_at IS NULL) DESC, a.created_at DESC, a.id",
    )
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows
        .iter()
        .map(|r| {
            let ids: Vec<Uuid> = r.get("vendor_ids");
            let names: Vec<String> = r.get("vendor_names");
            SourceAuthListing {
                id: r.get("id"),
                source: r.get("source"),
                key_id: r.get("key_id"),
                key_actor: r.get("key_actor"),
                key_revoked: r.get("key_revoked"),
                vendors: ids
                    .into_iter()
                    .zip(names)
                    .map(|(id, name)| SourceAuthVendor { id, name })
                    .collect(),
                max_cents: r.get("max_cents"),
                owner: r.get("owner"),
                authorized_by: r.get("authorized_by"),
                created_at: r.get("created_at"),
                revoked_at: r.get("revoked_at"),
                revoked_by: r.get("revoked_by"),
            }
        })
        .collect())
}

/// Lock one authorization row for the rest of the transaction, before
/// any vendor rows are locked: a feed write locks the authorization and
/// then takes key-share locks on vendor rows as it inserts a purchase
/// order, so this order (authorization first, vendors second) is the
/// one order both sides use. An upsert racing a removal is created
/// under the old vendor list or refused under the new one, never
/// created after the removal commits.
pub async fn lock_source_auth(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<SourceAuth>> {
    let row = sqlx::query(
        "SELECT id, source, key_id, max_cents, owner, authorized_by, revoked_at FROM po_source_authorizations WHERE id = $1 FOR UPDATE",
    )
    .bind(id)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.as_ref().map(source_auth_row))
}

/// Standing authorizations this key holds for this source, whichever
/// vendors they name, with their rows locked for the transaction.
pub async fn lock_auths_for_key_source(
    tx: &mut Tx,
    key_id: Uuid,
    source: &str,
) -> anyhow::Result<Vec<SourceAuth>> {
    let rows = sqlx::query(
        "SELECT a.id, a.source, a.key_id, a.max_cents, a.owner, a.authorized_by, a.revoked_at \
         FROM po_source_authorizations a \
         JOIN api_keys k ON k.id = a.key_id AND k.revoked_at IS NULL \
         WHERE a.revoked_at IS NULL AND a.key_id = $1 AND a.source = $2 \
         ORDER BY a.id FOR UPDATE OF a",
    )
    .bind(key_id)
    .bind(source)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.iter().map(source_auth_row).collect())
}

/// Among already-locked authorizations, the one naming this vendor, if
/// any. Call this only after `lock_auths_for_key_source`: as a separate
/// statement it reads a snapshot taken after any removal that held the
/// lock has committed, which a single join-and-lock statement cannot.
pub async fn auth_among_covering(
    tx: &mut Tx,
    auth_ids: &[Uuid],
    vendor_id: Uuid,
) -> anyhow::Result<Option<SourceAuth>> {
    let row = sqlx::query(
        "SELECT a.id, a.source, a.key_id, a.max_cents, a.owner, a.authorized_by, a.revoked_at \
         FROM po_source_authorizations a \
         JOIN po_source_authorization_vendors v ON v.authorization_id = a.id \
         WHERE a.id = ANY($1) AND v.vendor_id = $2",
    )
    .bind(auth_ids)
    .bind(vendor_id)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.as_ref().map(source_auth_row))
}

/// The vendors named on one authorization.
pub async fn auth_vendor_ids(tx: &mut Tx, auth_id: Uuid) -> anyhow::Result<Vec<Uuid>> {
    let rows = sqlx::query(
        "SELECT vendor_id FROM po_source_authorization_vendors WHERE authorization_id = $1 ORDER BY vendor_id",
    )
    .bind(auth_id)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.iter().map(|r| r.get("vendor_id")).collect())
}

/// Vendors in `vendor_ids` named on another standing authorization of
/// the same source: (vendor_id, authorization_id).
pub async fn vendors_on_other_auth(
    tx: &mut Tx,
    source: &str,
    exclude_auth_id: Uuid,
    vendor_ids: &[Uuid],
) -> anyhow::Result<Vec<(Uuid, Uuid)>> {
    let rows = sqlx::query(
        "SELECT v.vendor_id, a.id AS auth_id FROM po_source_authorizations a \
         JOIN po_source_authorization_vendors v ON v.authorization_id = a.id \
         WHERE a.revoked_at IS NULL AND a.source = $1 AND a.id <> $2 AND v.vendor_id = ANY($3)",
    )
    .bind(source)
    .bind(exclude_auth_id)
    .bind(vendor_ids)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows
        .iter()
        .map(|r| (r.get("vendor_id"), r.get("auth_id")))
        .collect())
}

pub async fn add_auth_vendors(
    tx: &mut Tx,
    org: Uuid,
    auth_id: Uuid,
    vendor_ids: &[Uuid],
) -> anyhow::Result<()> {
    for vendor_id in vendor_ids {
        sqlx::query(
            "INSERT INTO po_source_authorization_vendors (org_id, authorization_id, vendor_id) VALUES ($1,$2,$3)",
        )
        .bind(org)
        .bind(auth_id)
        .bind(vendor_id)
        .execute(&mut **tx)
        .await?;
    }
    Ok(())
}

pub async fn remove_auth_vendors(
    tx: &mut Tx,
    auth_id: Uuid,
    vendor_ids: &[Uuid],
) -> anyhow::Result<u64> {
    let done = sqlx::query(
        "DELETE FROM po_source_authorization_vendors WHERE authorization_id = $1 AND vendor_id = ANY($2)",
    )
    .bind(auth_id)
    .bind(vendor_ids)
    .execute(&mut **tx)
    .await?;
    Ok(done.rows_affected())
}

/// How many of the source's POs that are not closed or canceled belong
/// to these vendors: what the key can no longer touch once they go.
pub async fn count_open_pos_of_vendors(
    tx: &mut Tx,
    source: &str,
    vendor_ids: &[Uuid],
) -> anyhow::Result<i64> {
    let row = sqlx::query(
        "SELECT count(*)::bigint AS n FROM purchase_orders \
         WHERE external_source = $1 AND vendor_id = ANY($2) AND status NOT IN ('closed', 'canceled')",
    )
    .bind(source)
    .bind(vendor_ids)
    .fetch_one(&mut **tx)
    .await?;
    Ok(row.get("n"))
}

/// `Ok(Some(true))` when this call revoked it. `Ok(Some(false))` when it was already revoked.
/// `Ok(None)` when the id is unknown.
pub async fn revoke_source_auth(
    tx: &mut Tx,
    id: Uuid,
    by: &str,
    now: DateTime<Utc>,
) -> anyhow::Result<Option<bool>> {
    let updated = sqlx::query(
        "UPDATE po_source_authorizations SET revoked_at = $2, revoked_by = $3 WHERE id = $1 AND revoked_at IS NULL RETURNING id",
    )
    .bind(id)
    .bind(now)
    .bind(by)
    .fetch_optional(&mut **tx)
    .await?;
    if updated.is_some() {
        return Ok(Some(true));
    }
    Ok(source_auth(tx, id).await?.map(|_| false))
}

#[derive(Debug, Clone)]
pub struct VendorLink {
    pub vendor_id: Uuid,
    pub source: String,
    pub external_id: String,
}

pub async fn vendor_links_touching(
    tx: &mut Tx,
    source: &str,
    vendor_id: Uuid,
    external_id: &str,
) -> anyhow::Result<Vec<VendorLink>> {
    let rows = sqlx::query(
        "SELECT vendor_id, source, external_id FROM vendor_external_ids \
         WHERE source = $1 AND (vendor_id = $2 OR external_id = $3)",
    )
    .bind(source)
    .bind(vendor_id)
    .bind(external_id)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows
        .iter()
        .map(|r| VendorLink {
            vendor_id: r.get("vendor_id"),
            source: r.get("source"),
            external_id: r.get("external_id"),
        })
        .collect())
}

pub async fn insert_vendor_link(
    tx: &mut Tx,
    org: Uuid,
    vendor_id: Uuid,
    source: &str,
    external_id: &str,
    by: &str,
    now: DateTime<Utc>,
) -> anyhow::Result<()> {
    sqlx::query(
        "INSERT INTO vendor_external_ids (id, org_id, vendor_id, source, external_id, linked_by, linked_at) VALUES ($1,$2,$3,$4,$5,$6,$7)",
    )
    .bind(Uuid::new_v4())
    .bind(org)
    .bind(vendor_id)
    .bind(source)
    .bind(external_id)
    .bind(by)
    .bind(now)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// A vendor's bills that automatic matching may still place: open, not yet
/// released, and with no live allocation. Oldest first, locked; a bill
/// another transaction holds is skipped (it is being changed now, and
/// waiting on it while holding a PO could deadlock with `po.match_apply`).
pub async fn unmatched_open_bills(tx: &mut Tx, vendor_id: Uuid) -> anyhow::Result<Vec<Uuid>> {
    let rows = sqlx::query(
        "SELECT b.id FROM bills b
         WHERE b.vendor_id = $1 AND b.state = 'open' AND b.released_at IS NULL
           AND NOT EXISTS (SELECT 1 FROM po_allocations a WHERE a.bill_id = b.id AND a.state <> 'released')
         ORDER BY b.created_at
         FOR UPDATE OF b SKIP LOCKED",
    )
    .bind(vendor_id)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.iter().map(|r| r.get("id")).collect())
}

// ── Paid outside Payvy declarations ─────────────────────────────────────────

#[derive(Debug, Clone, Serialize)]
pub struct OutsidePayment {
    pub id: Uuid,
    pub po_id: Uuid,
    pub vendor_id: Uuid,
    pub amount_cents: Cents,
    pub method: String,
    pub paid_on: NaiveDate,
    pub reference: Option<String>,
    pub note: String,
    pub invoice_number: Option<String>,
    pub declared_by: String,
    pub declared_by_source: bool,
    pub declared_at: DateTime<Utc>,
    pub status: String,
    pub confirmed_by: Option<String>,
    pub confirmed_at: Option<DateTime<Utc>>,
    pub withdrawn_by: Option<String>,
    pub withdrawn_at: Option<DateTime<Utc>>,
    pub withdrawn_reason: Option<String>,
    pub bill_id: Option<Uuid>,
}

macro_rules! outside_payment_cols {
    () => {
        "id, po_id, vendor_id, amount_cents, method, paid_on, reference, note, invoice_number, \
         declared_by, declared_by_source, declared_at, status, confirmed_by, confirmed_at, \
         withdrawn_by, withdrawn_at, withdrawn_reason, bill_id"
    };
}

fn outside_payment(r: &PgRow) -> OutsidePayment {
    OutsidePayment {
        id: r.get("id"),
        po_id: r.get("po_id"),
        vendor_id: r.get("vendor_id"),
        amount_cents: r.get("amount_cents"),
        method: r.get("method"),
        paid_on: r.get("paid_on"),
        reference: r.get("reference"),
        note: r.get("note"),
        invoice_number: r.get("invoice_number"),
        declared_by: r.get("declared_by"),
        declared_by_source: r.get("declared_by_source"),
        declared_at: r.get("declared_at"),
        status: r.get("status"),
        confirmed_by: r.get("confirmed_by"),
        confirmed_at: r.get("confirmed_at"),
        withdrawn_by: r.get("withdrawn_by"),
        withdrawn_at: r.get("withdrawn_at"),
        withdrawn_reason: r.get("withdrawn_reason"),
        bill_id: r.get("bill_id"),
    }
}

pub struct NewOutsidePayment<'a> {
    pub po_id: Uuid,
    pub vendor_id: Uuid,
    pub amount_cents: Cents,
    pub method: &'a str,
    pub paid_on: NaiveDate,
    pub reference: Option<&'a str>,
    pub note: &'a str,
    pub invoice_number: Option<&'a str>,
    pub declared_by: &'a str,
    pub declared_by_source: bool,
    pub declared_at: DateTime<Utc>,
}

/// Lock outside-payment declarations per org so a concurrent `po.declare_paid`
/// and `payments::submit` cannot race.
pub async fn lock_outside_payments(tx: &mut Tx, org: Uuid) -> anyhow::Result<()> {
    sqlx::query(
        "SELECT pg_advisory_xact_lock(hashtextextended('payvy.po_outside_payments.' || $1::text, 0))",
    )
    .bind(org)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

pub async fn insert_outside_payment(
    tx: &mut Tx,
    org_id: Uuid,
    new: &NewOutsidePayment<'_>,
) -> anyhow::Result<OutsidePayment> {
    let row = sqlx::query(concat!(
        "INSERT INTO po_outside_payments (id, org_id, po_id, vendor_id, amount_cents, method, \
         paid_on, reference, note, invoice_number, declared_by, declared_by_source, declared_at, status) \
         VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,'declared') RETURNING ",
        outside_payment_cols!()
    ))
    .bind(Uuid::new_v4())
    .bind(org_id)
    .bind(new.po_id)
    .bind(new.vendor_id)
    .bind(new.amount_cents)
    .bind(new.method)
    .bind(new.paid_on)
    .bind(new.reference)
    .bind(new.note)
    .bind(new.invoice_number)
    .bind(new.declared_by)
    .bind(new.declared_by_source)
    .bind(new.declared_at)
    .fetch_one(&mut **tx)
    .await?;
    Ok(outside_payment(&row))
}

pub async fn lock_outside_payment(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<OutsidePayment>> {
    let row = sqlx::query(concat!(
        "SELECT ",
        outside_payment_cols!(),
        " FROM po_outside_payments WHERE id = $1 FOR UPDATE"
    ))
    .bind(id)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.as_ref().map(outside_payment))
}

pub async fn outside_payments_for_po(
    tx: &mut Tx,
    po_id: Uuid,
) -> anyhow::Result<Vec<OutsidePayment>> {
    let rows = sqlx::query(concat!(
        "SELECT ",
        outside_payment_cols!(),
        " FROM po_outside_payments WHERE po_id = $1 ORDER BY declared_at, id"
    ))
    .bind(po_id)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.iter().map(outside_payment).collect())
}

// ── Customer funding on a PO ────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize)]
pub struct FundingRow {
    pub id: Uuid,
    pub po_id: Uuid,
    pub event_key: String,
    pub status: String,
    pub received_cents: Cents,
    pub due_cents: Option<Cents>,
    pub funded_on: NaiveDate,
    pub method: Option<String>,
    pub reference: Option<String>,
    pub note: Option<String>,
    pub recorded_by: String,
    pub recorded_at: DateTime<Utc>,
    /// When an update last took this row from full to partial.
    pub downgraded_at: Option<DateTime<Utc>>,
    pub withdrawn_by: Option<String>,
    pub withdrawn_at: Option<DateTime<Utc>>,
    pub withdrawn_reason: Option<String>,
}

macro_rules! funding_cols {
    () => {
        "id, po_id, event_key, status, received_cents, due_cents, funded_on, method, reference, \
         note, recorded_by, recorded_at, downgraded_at, withdrawn_by, withdrawn_at, withdrawn_reason"
    };
}

fn funding_row(r: &PgRow) -> FundingRow {
    FundingRow {
        id: r.get("id"),
        po_id: r.get("po_id"),
        event_key: r.get("event_key"),
        status: r.get("status"),
        received_cents: r.get("received_cents"),
        due_cents: r.get("due_cents"),
        funded_on: r.get("funded_on"),
        method: r.get("method"),
        reference: r.get("reference"),
        note: r.get("note"),
        recorded_by: r.get("recorded_by"),
        recorded_at: r.get("recorded_at"),
        downgraded_at: r.get("downgraded_at"),
        withdrawn_by: r.get("withdrawn_by"),
        withdrawn_at: r.get("withdrawn_at"),
        withdrawn_reason: r.get("withdrawn_reason"),
    }
}

pub struct NewFunding<'a> {
    pub po_id: Uuid,
    pub event_key: &'a str,
    pub status: &'a str,
    pub received_cents: Cents,
    pub due_cents: Option<Cents>,
    pub funded_on: NaiveDate,
    pub method: Option<&'a str>,
    pub reference: Option<&'a str>,
    pub note: Option<&'a str>,
    pub recorded_by: &'a str,
    pub recorded_at: DateTime<Utc>,
}

pub async fn funding_for_po(tx: &mut Tx, po_id: Uuid) -> anyhow::Result<Vec<FundingRow>> {
    let rows = sqlx::query(concat!(
        "SELECT ",
        funding_cols!(),
        " FROM po_funding WHERE po_id = $1 ORDER BY recorded_at, id"
    ))
    .bind(po_id)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.iter().map(funding_row).collect())
}

pub async fn funding_for_pos(tx: &mut Tx, po_ids: &[Uuid]) -> anyhow::Result<Vec<FundingRow>> {
    let rows = sqlx::query(concat!(
        "SELECT ",
        funding_cols!(),
        " FROM po_funding WHERE po_id = ANY($1) ORDER BY recorded_at, id"
    ))
    .bind(po_ids)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.iter().map(funding_row).collect())
}

pub async fn funding_by_key(
    tx: &mut Tx,
    po_id: Uuid,
    event_key: &str,
    lock: bool,
) -> anyhow::Result<Option<FundingRow>> {
    let row = if lock {
        sqlx::query(concat!(
            "SELECT ",
            funding_cols!(),
            " FROM po_funding WHERE po_id = $1 AND event_key = $2 FOR UPDATE"
        ))
        .bind(po_id)
        .bind(event_key)
        .fetch_optional(&mut **tx)
        .await?
    } else {
        sqlx::query(concat!(
            "SELECT ",
            funding_cols!(),
            " FROM po_funding WHERE po_id = $1 AND event_key = $2"
        ))
        .bind(po_id)
        .bind(event_key)
        .fetch_optional(&mut **tx)
        .await?
    };
    Ok(row.as_ref().map(funding_row))
}

pub async fn insert_funding(
    tx: &mut Tx,
    org: Uuid,
    n: &NewFunding<'_>,
) -> anyhow::Result<FundingRow> {
    let row = sqlx::query(concat!(
        "INSERT INTO po_funding (id, org_id, po_id, event_key, status, received_cents, due_cents, \
         funded_on, method, reference, note, recorded_by, recorded_at) \
         VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13) RETURNING ",
        funding_cols!()
    ))
    .bind(Uuid::new_v4())
    .bind(org)
    .bind(n.po_id)
    .bind(n.event_key)
    .bind(n.status)
    .bind(n.received_cents)
    .bind(n.due_cents)
    .bind(n.funded_on)
    .bind(n.method)
    .bind(n.reference)
    .bind(n.note)
    .bind(n.recorded_by)
    .bind(n.recorded_at)
    .fetch_one(&mut **tx)
    .await?;
    Ok(funding_row(&row))
}

/// `downgraded_at` is set when this update takes the row from full to
/// partial; otherwise the stored value stands.
pub async fn update_funding(
    tx: &mut Tx,
    id: Uuid,
    n: &NewFunding<'_>,
    downgraded_at: Option<DateTime<Utc>>,
) -> anyhow::Result<FundingRow> {
    let row = sqlx::query(concat!(
        "UPDATE po_funding SET status = $2, received_cents = $3, due_cents = $4, funded_on = $5, \
         method = $6, reference = $7, note = $8, \
         downgraded_at = COALESCE($9, downgraded_at) WHERE id = $1 RETURNING ",
        funding_cols!()
    ))
    .bind(id)
    .bind(n.status)
    .bind(n.received_cents)
    .bind(n.due_cents)
    .bind(n.funded_on)
    .bind(n.method)
    .bind(n.reference)
    .bind(n.note)
    .bind(downgraded_at)
    .fetch_one(&mut **tx)
    .await?;
    Ok(funding_row(&row))
}

pub async fn withdraw_funding(
    tx: &mut Tx,
    id: Uuid,
    by: &str,
    at: DateTime<Utc>,
    reason: &str,
) -> anyhow::Result<FundingRow> {
    let row = sqlx::query(concat!(
        "UPDATE po_funding SET withdrawn_by = $2, withdrawn_at = $3, withdrawn_reason = $4 \
         WHERE id = $1 RETURNING ",
        funding_cols!()
    ))
    .bind(id)
    .bind(by)
    .bind(at)
    .bind(reason)
    .fetch_one(&mut **tx)
    .await?;
    Ok(funding_row(&row))
}

/// Bills with a live (not released) allocation on this PO.
pub async fn bills_allocated_to_po(tx: &mut Tx, po_id: Uuid) -> anyhow::Result<Vec<Uuid>> {
    let ids = sqlx::query_scalar(
        "SELECT DISTINCT bill_id FROM po_allocations WHERE po_id = $1 AND state <> 'released' ORDER BY bill_id",
    )
    .bind(po_id)
    .fetch_all(&mut **tx)
    .await?;
    Ok(ids)
}

pub async fn live_outside_payments_for_po(
    tx: &mut Tx,
    po_id: Uuid,
) -> anyhow::Result<Vec<OutsidePayment>> {
    let rows = sqlx::query(concat!(
        "SELECT ",
        outside_payment_cols!(),
        " FROM po_outside_payments \
         WHERE po_id = $1 AND status IN ('declared', 'confirmed') AND bill_id IS NULL \
         ORDER BY declared_at, id"
    ))
    .bind(po_id)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.iter().map(outside_payment).collect())
}

pub async fn outside_payment_for_bill(
    tx: &mut Tx,
    bill_id: Uuid,
) -> anyhow::Result<Option<OutsidePayment>> {
    let row = sqlx::query(concat!(
        "SELECT ",
        outside_payment_cols!(),
        " FROM po_outside_payments WHERE bill_id = $1"
    ))
    .bind(bill_id)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.as_ref().map(outside_payment))
}

pub async fn has_duplicate_outside_payment(
    tx: &mut Tx,
    po_id: Uuid,
    amount_cents: Cents,
    method: &str,
    paid_on: NaiveDate,
    reference: Option<&str>,
) -> anyhow::Result<bool> {
    let row = sqlx::query(
        "SELECT 1 FROM po_outside_payments \
         WHERE po_id = $1 AND amount_cents = $2 AND method = $3 AND paid_on = $4 \
           AND reference IS NOT DISTINCT FROM $5 AND status <> 'withdrawn' \
         LIMIT 1",
    )
    .bind(po_id)
    .bind(amount_cents)
    .bind(method)
    .bind(paid_on)
    .bind(reference)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.is_some())
}

pub async fn confirm_outside_payment(
    tx: &mut Tx,
    id: Uuid,
    by: &str,
    now: DateTime<Utc>,
) -> anyhow::Result<OutsidePayment> {
    let row = sqlx::query(concat!(
        "UPDATE po_outside_payments \
         SET status = 'confirmed', confirmed_by = $2, confirmed_at = $3 \
         WHERE id = $1 RETURNING ",
        outside_payment_cols!()
    ))
    .bind(id)
    .bind(by)
    .bind(now)
    .fetch_one(&mut **tx)
    .await?;
    Ok(outside_payment(&row))
}

pub async fn withdraw_outside_payment(
    tx: &mut Tx,
    id: Uuid,
    by: &str,
    reason: &str,
    now: DateTime<Utc>,
) -> anyhow::Result<OutsidePayment> {
    let row = sqlx::query(concat!(
        "UPDATE po_outside_payments \
         SET status = 'withdrawn', withdrawn_by = $2, withdrawn_at = $3, withdrawn_reason = $4 \
         WHERE id = $1 RETURNING ",
        outside_payment_cols!()
    ))
    .bind(id)
    .bind(by)
    .bind(now)
    .bind(reason)
    .fetch_one(&mut **tx)
    .await?;
    Ok(outside_payment(&row))
}

pub async fn set_outside_payment_bill(
    tx: &mut Tx,
    id: Uuid,
    bill_id: Uuid,
) -> anyhow::Result<OutsidePayment> {
    let row = sqlx::query(concat!(
        "UPDATE po_outside_payments SET bill_id = $2 WHERE id = $1 RETURNING ",
        outside_payment_cols!()
    ))
    .bind(id)
    .bind(bill_id)
    .fetch_one(&mut **tx)
    .await?;
    Ok(outside_payment(&row))
}

/// Open bills of the PO's vendor that have a live (reserved or consumed)
/// allocation on `po_id`, for outside-payment pairing.
#[derive(Debug, Clone)]
pub struct PoOpenBill {
    pub bill_id: Uuid,
    pub amount_cents: Cents,
    pub invoice_number: String,
}

pub async fn open_bills_on_po(
    tx: &mut Tx,
    po_id: Uuid,
    vendor_id: Uuid,
) -> anyhow::Result<Vec<PoOpenBill>> {
    let rows = sqlx::query(
        "SELECT DISTINCT b.id AS bill_id, b.amount_cents, b.invoice_number \
         FROM bills b \
         JOIN po_allocations a ON a.bill_id = b.id \
         WHERE a.po_id = $1 AND a.state <> 'released' \
           AND b.vendor_id = $2 AND b.state = 'open' \
           AND NOT EXISTS (SELECT 1 FROM po_outside_payments op WHERE op.bill_id = b.id) \
         ORDER BY b.id",
    )
    .bind(po_id)
    .bind(vendor_id)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| PoOpenBill {
            bill_id: r.get("bill_id"),
            amount_cents: r.get("amount_cents"),
            invoice_number: r.get("invoice_number"),
        })
        .collect())
}

// ── Learned vendor field examples ───────────────────────────────────────────

#[derive(Debug, Clone, Serialize)]
pub struct VendorFieldExample {
    pub id: Uuid,
    pub vendor_id: Uuid,
    pub bill_id: Uuid,
    pub document_id: Option<Uuid>,
    pub po_id: Option<Uuid>,
    pub field: String,
    pub quote: String,
    pub value: String,
    pub page: Option<i32>,
    pub grounded: bool,
    pub source: String,
    pub created_by: String,
    pub created_at: DateTime<Utc>,
    pub retired_by: Option<String>,
    pub retired_at: Option<DateTime<Utc>>,
    pub retired_reason: Option<String>,
}

macro_rules! field_example_cols {
    () => {
        "id, vendor_id, bill_id, document_id, po_id, field, quote, value, page, grounded, \
         source, created_by, created_at, retired_by, retired_at, retired_reason"
    };
}

fn field_example(r: &PgRow) -> VendorFieldExample {
    VendorFieldExample {
        id: r.get("id"),
        vendor_id: r.get("vendor_id"),
        bill_id: r.get("bill_id"),
        document_id: r.get("document_id"),
        po_id: r.get("po_id"),
        field: r.get("field"),
        quote: r.get("quote"),
        value: r.get("value"),
        page: r.get("page"),
        grounded: r.get("grounded"),
        source: r.get("source"),
        created_by: r.get("created_by"),
        created_at: r.get("created_at"),
        retired_by: r.get("retired_by"),
        retired_at: r.get("retired_at"),
        retired_reason: r.get("retired_reason"),
    }
}

pub struct NewVendorFieldExample<'a> {
    pub vendor_id: Uuid,
    pub bill_id: Uuid,
    pub document_id: Option<Uuid>,
    pub po_id: Option<Uuid>,
    pub field: &'a str,
    pub quote: &'a str,
    pub value: &'a str,
    pub page: Option<i32>,
    pub grounded: bool,
    pub source: &'a str,
    pub created_by: &'a str,
    pub created_at: DateTime<Utc>,
}

pub async fn insert_vendor_field_example(
    tx: &mut Tx,
    org_id: Uuid,
    new: &NewVendorFieldExample<'_>,
) -> anyhow::Result<VendorFieldExample> {
    let row = sqlx::query(concat!(
        "INSERT INTO vendor_field_examples (id, org_id, vendor_id, bill_id, document_id, po_id, \
         field, quote, value, page, grounded, source, created_by, created_at) \
         VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14) RETURNING ",
        field_example_cols!()
    ))
    .bind(Uuid::new_v4())
    .bind(org_id)
    .bind(new.vendor_id)
    .bind(new.bill_id)
    .bind(new.document_id)
    .bind(new.po_id)
    .bind(new.field)
    .bind(new.quote)
    .bind(new.value)
    .bind(new.page)
    .bind(new.grounded)
    .bind(new.source)
    .bind(new.created_by)
    .bind(new.created_at)
    .fetch_one(&mut **tx)
    .await?;
    Ok(field_example(&row))
}

pub async fn list_live_vendor_field_examples(
    tx: &mut Tx,
    vendor_id: Uuid,
) -> anyhow::Result<Vec<VendorFieldExample>> {
    let rows = sqlx::query(concat!(
        "SELECT ",
        field_example_cols!(),
        " FROM vendor_field_examples WHERE vendor_id = $1 AND retired_at IS NULL \
         ORDER BY created_at DESC, id"
    ))
    .bind(vendor_id)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.iter().map(field_example).collect())
}

pub async fn get_vendor_field_example(
    tx: &mut Tx,
    id: Uuid,
) -> anyhow::Result<Option<VendorFieldExample>> {
    let row = sqlx::query(concat!(
        "SELECT ",
        field_example_cols!(),
        " FROM vendor_field_examples WHERE id = $1 FOR UPDATE"
    ))
    .bind(id)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.as_ref().map(field_example))
}

pub async fn has_live_vendor_field_example_on_bill(
    tx: &mut Tx,
    bill_id: Uuid,
    field: &str,
    value: &str,
) -> anyhow::Result<bool> {
    let row = sqlx::query(
        "SELECT 1 FROM vendor_field_examples \
         WHERE bill_id = $1 AND field = $2 AND value = $3 AND retired_at IS NULL \
         LIMIT 1",
    )
    .bind(bill_id)
    .bind(field)
    .bind(value)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.is_some())
}

pub async fn retire_vendor_field_example(
    tx: &mut Tx,
    id: Uuid,
    by: &str,
    reason: &str,
    now: DateTime<Utc>,
) -> anyhow::Result<VendorFieldExample> {
    let row = sqlx::query(concat!(
        "UPDATE vendor_field_examples \
         SET retired_by = $2, retired_at = $3, retired_reason = $4 \
         WHERE id = $1 RETURNING ",
        field_example_cols!()
    ))
    .bind(id)
    .bind(by)
    .bind(now)
    .bind(reason)
    .fetch_one(&mut **tx)
    .await?;
    Ok(field_example(&row))
}

// ── PO match suggestions (Phase 2) ──────────────────────────────────────────

#[derive(Debug, Clone, Serialize)]
pub struct PoMatchSuggestion {
    pub id: Uuid,
    pub bill_id: Uuid,
    pub po_id: Option<Uuid>,
    pub verified: bool,
    pub evidence: Value,
    pub reason: Option<String>,
    /// open | applied | accepted | rejected | superseded
    pub status: String,
    pub decided_by: Option<String>,
    pub decided_at: Option<DateTime<Utc>>,
    pub decision_reason: Option<String>,
    pub chosen_po_id: Option<Uuid>,
    pub candidate_fingerprint: String,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub reading_id: Option<Uuid>,
    pub error: Option<String>,
    pub created_by: String,
    pub created_at: DateTime<Utc>,
}

fn po_match_suggestion(r: &PgRow) -> PoMatchSuggestion {
    PoMatchSuggestion {
        id: r.get("id"),
        bill_id: r.get("bill_id"),
        po_id: r.get("po_id"),
        verified: r.get("verified"),
        evidence: r.get("evidence"),
        reason: r.get("reason"),
        status: r.get("status"),
        decided_by: r.get("decided_by"),
        decided_at: r.get("decided_at"),
        decision_reason: r.get("decision_reason"),
        chosen_po_id: r.get("chosen_po_id"),
        candidate_fingerprint: r.get("candidate_fingerprint"),
        provider: r.get("provider"),
        model: r.get("model"),
        reading_id: r.get("reading_id"),
        error: r.get("error"),
        created_by: r.get("created_by"),
        created_at: r.get("created_at"),
    }
}

macro_rules! suggestion_cols {
    () => {
        "id, bill_id, po_id, verified, evidence, reason, status, decided_by, decided_at, \
         decision_reason, chosen_po_id, candidate_fingerprint, provider, model, reading_id, \
         error, created_by, created_at"
    };
}

pub struct NewPoMatchSuggestion<'a> {
    pub bill_id: Uuid,
    pub po_id: Option<Uuid>,
    pub verified: bool,
    pub evidence: &'a Value,
    pub reason: Option<&'a str>,
    pub status: &'a str,
    pub decided_by: Option<&'a str>,
    pub decided_at: Option<DateTime<Utc>>,
    pub candidate_fingerprint: &'a str,
    pub provider: Option<&'a str>,
    pub model: Option<&'a str>,
    pub reading_id: Option<Uuid>,
    pub error: Option<&'a str>,
    pub created_by: &'a str,
    pub created_at: DateTime<Utc>,
}

/// Inserts a suggestion row for a bill, first superseding any earlier `open`
/// suggestion on the same bill.
pub async fn insert_po_match_suggestion(
    tx: &mut Tx,
    org: Uuid,
    new: &NewPoMatchSuggestion<'_>,
) -> anyhow::Result<PoMatchSuggestion> {
    sqlx::query(
        "UPDATE po_match_suggestions SET status = 'superseded' \
         WHERE bill_id = $1 AND status = 'open'",
    )
    .bind(new.bill_id)
    .execute(&mut **tx)
    .await?;
    let id = Uuid::new_v4();
    let row = sqlx::query(concat!(
        "INSERT INTO po_match_suggestions \
         (id, org_id, bill_id, po_id, verified, evidence, reason, status, decided_by, decided_at, \
          candidate_fingerprint, provider, model, reading_id, error, created_by, created_at) \
         VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16,$17) RETURNING ",
        suggestion_cols!()
    ))
    .bind(id)
    .bind(org)
    .bind(new.bill_id)
    .bind(new.po_id)
    .bind(new.verified)
    .bind(new.evidence)
    .bind(new.reason)
    .bind(new.status)
    .bind(new.decided_by)
    .bind(new.decided_at)
    .bind(new.candidate_fingerprint)
    .bind(new.provider)
    .bind(new.model)
    .bind(new.reading_id)
    .bind(new.error)
    .bind(new.created_by)
    .bind(new.created_at)
    .fetch_one(&mut **tx)
    .await?;
    Ok(po_match_suggestion(&row))
}

pub async fn list_po_match_suggestions_for_bill(
    tx: &mut Tx,
    bill_id: Uuid,
) -> anyhow::Result<Vec<PoMatchSuggestion>> {
    let rows = sqlx::query(concat!(
        "SELECT ",
        suggestion_cols!(),
        " FROM po_match_suggestions WHERE bill_id = $1 ORDER BY created_at DESC, id DESC"
    ))
    .bind(bill_id)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.iter().map(po_match_suggestion).collect())
}

pub async fn open_po_match_suggestion_for_bill(
    tx: &mut Tx,
    bill_id: Uuid,
) -> anyhow::Result<Option<PoMatchSuggestion>> {
    let row = sqlx::query(concat!(
        "SELECT ",
        suggestion_cols!(),
        " FROM po_match_suggestions WHERE bill_id = $1 AND status = 'open' LIMIT 1"
    ))
    .bind(bill_id)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.as_ref().map(po_match_suggestion))
}

pub async fn latest_applied_po_match_suggestion_for_bill(
    tx: &mut Tx,
    bill_id: Uuid,
) -> anyhow::Result<Option<PoMatchSuggestion>> {
    let row = sqlx::query(concat!(
        "SELECT ",
        suggestion_cols!(),
        " FROM po_match_suggestions WHERE bill_id = $1 AND status = 'applied' \
         ORDER BY created_at DESC, id DESC LIMIT 1"
    ))
    .bind(bill_id)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.as_ref().map(po_match_suggestion))
}

pub async fn open_po_match_suggestions_for_bills(
    tx: &mut Tx,
    bill_ids: &[Uuid],
) -> anyhow::Result<Vec<PoMatchSuggestion>> {
    if bill_ids.is_empty() {
        return Ok(Vec::new());
    }
    let rows = sqlx::query(concat!(
        "SELECT ",
        suggestion_cols!(),
        " FROM po_match_suggestions WHERE bill_id = ANY($1) AND status = 'open'"
    ))
    .bind(bill_ids)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.iter().map(po_match_suggestion).collect())
}

pub async fn get_po_match_suggestion(
    tx: &mut Tx,
    id: Uuid,
) -> anyhow::Result<Option<PoMatchSuggestion>> {
    let row = sqlx::query(concat!(
        "SELECT ",
        suggestion_cols!(),
        " FROM po_match_suggestions WHERE id = $1"
    ))
    .bind(id)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.as_ref().map(po_match_suggestion))
}

pub async fn decide_po_match_suggestion(
    tx: &mut Tx,
    id: Uuid,
    status: &str,
    by: &str,
    now: DateTime<Utc>,
    decision_reason: Option<&str>,
    chosen_po_id: Option<Uuid>,
) -> anyhow::Result<PoMatchSuggestion> {
    let row = sqlx::query(concat!(
        "UPDATE po_match_suggestions \
         SET status = $2, decided_by = $3, decided_at = $4, decision_reason = $5, chosen_po_id = $6 \
         WHERE id = $1 RETURNING ",
        suggestion_cols!()
    ))
    .bind(id)
    .bind(status)
    .bind(by)
    .bind(now)
    .bind(decision_reason)
    .bind(chosen_po_id)
    .fetch_one(&mut **tx)
    .await?;
    Ok(po_match_suggestion(&row))
}

pub async fn supersede_open_po_match_suggestion(tx: &mut Tx, bill_id: Uuid) -> anyhow::Result<()> {
    sqlx::query(
        "UPDATE po_match_suggestions SET status = 'superseded' \
         WHERE bill_id = $1 AND status = 'open'",
    )
    .bind(bill_id)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Cursor for paging `bills_needing_po_suggestion` across worker ticks:
/// `(last_tried_at, received_at, bill_id)`.
pub type PoSuggestionCursor = (Option<DateTime<Utc>>, DateTime<Utc>, Uuid);

/// Open, unallocated bills with a filed document, either no open suggestion or
/// an open suggestion older than a newly created, activated, or revised active
/// PO on their vendor, fewer than `max_attempts` prior attempts, a non-`plain`
/// pinned matching policy (no pin reads default `'suggest'`), and at least one
/// active PO on their vendor. Ordered never-tried first
/// (`last_tried_at ASC NULLS FIRST`), then oldest `received_at`, then `id`.
/// `after` advances past already-seen rows across ticks so skipped bills never
/// starve newer ones.
pub async fn bills_needing_po_suggestion(
    tx: &mut Tx,
    limit: i64,
    max_attempts: i64,
    after: Option<PoSuggestionCursor>,
) -> anyhow::Result<Vec<(Uuid, Option<DateTime<Utc>>, DateTime<Utc>)>> {
    let has_after = after.is_some();
    let after_tried = after.and_then(|(t, _, _)| t);
    let after_received = after.map(|(_, r, _)| r);
    let after_id = after.map(|(_, _, id)| id);
    let rows = sqlx::query(
        "WITH candidates AS ( \
             SELECT b.id, \
                    b.received_at, \
                    (SELECT MAX(s.created_at) FROM po_match_suggestions s WHERE s.bill_id = b.id) AS last_tried_at \
             FROM bills b \
             WHERE b.state = 'open' \
               AND b.released_at IS NULL \
               AND EXISTS (SELECT 1 FROM documents d WHERE d.bill_id = b.id) \
               AND COALESCE((SELECT p.matching FROM vendor_po_policies p WHERE p.id = b.policy_version_id), 'suggest') <> 'plain' \
               AND (SELECT COUNT(*) FROM po_match_suggestions s WHERE s.bill_id = b.id) < $2 \
               AND NOT EXISTS ( \
                   SELECT 1 FROM po_allocations a \
                   WHERE a.bill_id = b.id AND a.state <> 'released' \
               ) \
               AND NOT EXISTS ( \
                   SELECT 1 FROM po_match_suggestions s \
                   WHERE s.bill_id = b.id \
                     AND s.status = 'open' \
                     AND NOT EXISTS ( \
                         SELECT 1 FROM purchase_orders p \
                         WHERE p.vendor_id = b.vendor_id \
                           AND p.status = 'active' \
                           AND ( \
                               p.created_at > s.created_at \
                               OR p.updated_at > s.created_at \
                               OR EXISTS ( \
                                   SELECT 1 FROM po_revisions r \
                                   WHERE r.po_id = p.id \
                                     AND r.created_at > s.created_at \
                               ) \
                           ) \
                     ) \
               ) \
               AND EXISTS ( \
                   SELECT 1 FROM purchase_orders p \
                   WHERE p.vendor_id = b.vendor_id AND p.status = 'active' \
               ) \
         ) \
         SELECT id, last_tried_at, received_at \
         FROM candidates \
         WHERE NOT $3::boolean \
            OR ( \
                CASE \
                    WHEN $4::timestamptz IS NULL THEN \
                        last_tried_at IS NOT NULL \
                        OR (received_at, id) > ($5::timestamptz, $6::uuid) \
                    ELSE \
                        last_tried_at IS NOT NULL \
                        AND (last_tried_at, received_at, id) > ($4::timestamptz, $5::timestamptz, $6::uuid) \
                END \
            ) \
         ORDER BY last_tried_at ASC NULLS FIRST, received_at ASC, id ASC \
         LIMIT $1",
    )
    .bind(limit)
    .bind(max_attempts)
    .bind(has_after)
    .bind(after_tried)
    .bind(after_received)
    .bind(after_id)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| (r.get("id"), r.get("last_tried_at"), r.get("received_at")))
        .collect())
}

pub mod bill_inputs;

pub async fn set_reference(tx: &mut Tx, id: Uuid, reference: &str) -> anyhow::Result<()> {
    sqlx::query("UPDATE purchase_orders SET vendor_reference=$2 WHERE id=$1")
        .bind(id)
        .bind(reference)
        .execute(&mut **tx)
        .await?;
    Ok(())
}
