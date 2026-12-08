//! Postgres queries for vendor documents, document requests, expiry reports,
//! and sealed vendor taxpayer IDs (migration 0069).

use std::fmt;

use chrono::{DateTime, NaiveDate, Utc};
use serde::Serialize;
use sqlx::Row;
use sqlx::postgres::PgRow;
use uuid::Uuid;

use crate::Tx;
use crate::requests::{VendorDocument, doc as doc_from_row};

macro_rules! vdoc_cols {
    () => {
        "id, request_id, vendor_id, document_id, field_id, kind, filename, content_type, size_bytes, sha256, storage_key, expires_on, note, status, accepted_by, accepted_at, rejected_by, rejected_at, rejection_reason, superseded_by, superseded_at, removed_by, removed_at, uploaded_by, uploaded_at"
    };
}

macro_rules! vdoc_cols_aliased {
    () => {
        "vd.id, vd.request_id, vd.vendor_id, vd.document_id, vd.field_id, vd.kind, vd.filename, vd.content_type, vd.size_bytes, vd.sha256, vd.storage_key, vd.expires_on, vd.note, vd.status, vd.accepted_by, vd.accepted_at, vd.rejected_by, vd.rejected_at, vd.rejection_reason, vd.superseded_by, vd.superseded_at, vd.removed_by, vd.removed_at, vd.uploaded_by, vd.uploaded_at"
    };
}

macro_rules! req_cols {
    () => {
        "id, vendor_id, kind, due_on, note, status, created_by, created_at, fulfilled_by_document_id, fulfilled_at, cancelled_by, cancelled_at"
    };
}

pub struct NewFiledVendorDocument<'a> {
    pub vendor_id: Uuid,
    pub document_id: Uuid,
    pub kind: &'a str,
    pub filename: &'a str,
    pub content_type: &'a str,
    pub size_bytes: i64,
    pub sha256: &'a str,
    pub storage_key: &'a str,
    pub expires_on: Option<NaiveDate>,
    pub note: Option<&'a str>,
    pub uploaded_by: &'a str,
    pub uploaded_at: DateTime<Utc>,
}

/// Inserts a new `vendor_documents` row in `submitted` status backed by an
/// uploaded `documents` row. Returns `None` if that `document_id` already
/// backs a live vendor document.
pub async fn file_document(
    tx: &mut Tx,
    org_id: Uuid,
    d: NewFiledVendorDocument<'_>,
) -> anyhow::Result<Option<VendorDocument>> {
    let row = sqlx::query(concat!(
        "INSERT INTO vendor_documents
            (id, org_id, vendor_id, document_id, kind, filename, content_type, size_bytes, sha256, storage_key, expires_on, note, status, uploaded_by, uploaded_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, 'submitted', $13, $14)
         ON CONFLICT (org_id, document_id) WHERE document_id IS NOT NULL AND removed_at IS NULL DO NOTHING
         RETURNING ",
        vdoc_cols!()
    ))
    .bind(Uuid::new_v4())
    .bind(org_id)
    .bind(d.vendor_id)
    .bind(d.document_id)
    .bind(d.kind)
    .bind(d.filename)
    .bind(d.content_type)
    .bind(d.size_bytes)
    .bind(d.sha256)
    .bind(d.storage_key)
    .bind(d.expires_on)
    .bind(d.note)
    .bind(d.uploaded_by)
    .bind(d.uploaded_at)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.as_ref().map(doc_from_row))
}

pub async fn get_for_update(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<VendorDocument>> {
    let row = sqlx::query(concat!(
        "SELECT ",
        vdoc_cols!(),
        " FROM vendor_documents WHERE id = $1 FOR UPDATE"
    ))
    .bind(id)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.as_ref().map(doc_from_row))
}

pub async fn list_for_vendor(
    tx: &mut Tx,
    vendor_id: Uuid,
    kind: Option<&str>,
    status: Option<&str>,
    include_removed: bool,
) -> anyhow::Result<Vec<VendorDocument>> {
    let rows = sqlx::query(concat!(
        "SELECT ",
        vdoc_cols!(),
        " FROM vendor_documents
         WHERE vendor_id = $1
           AND ($2::text IS NULL OR kind = $2)
           AND ($3::text IS NULL OR status = $3)
           AND ($4::boolean OR removed_at IS NULL)
         ORDER BY
           CASE status WHEN 'accepted' THEN 0 WHEN 'submitted' THEN 1 WHEN 'superseded' THEN 2 ELSE 3 END,
           uploaded_at DESC, id DESC"
    ))
    .bind(vendor_id)
    .bind(kind)
    .bind(status)
    .bind(include_removed)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.iter().map(doc_from_row).collect())
}

pub async fn find_accepted_for_kind(
    tx: &mut Tx,
    vendor_id: Uuid,
    kind: &str,
) -> anyhow::Result<Option<VendorDocument>> {
    let row = sqlx::query(concat!(
        "SELECT ",
        vdoc_cols!(),
        " FROM vendor_documents
         WHERE vendor_id = $1 AND kind = $2 AND status = 'accepted' AND removed_at IS NULL
         FOR UPDATE"
    ))
    .bind(vendor_id)
    .bind(kind)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.as_ref().map(doc_from_row))
}

pub async fn supersede(
    tx: &mut Tx,
    old_id: Uuid,
    new_id: Uuid,
    at: DateTime<Utc>,
) -> anyhow::Result<()> {
    sqlx::query(
        "UPDATE vendor_documents
         SET status = 'superseded', superseded_by = $2, superseded_at = $3
         WHERE id = $1 AND status = 'accepted' AND removed_at IS NULL",
    )
    .bind(old_id)
    .bind(new_id)
    .bind(at)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

pub async fn accept(
    tx: &mut Tx,
    id: Uuid,
    accepted_by: &str,
    accepted_at: DateTime<Utc>,
    expires_on: Option<NaiveDate>,
) -> anyhow::Result<VendorDocument> {
    let row = sqlx::query(concat!(
        "UPDATE vendor_documents
         SET status = 'accepted', accepted_by = $2, accepted_at = $3, expires_on = $4
         WHERE id = $1
         RETURNING ",
        vdoc_cols!()
    ))
    .bind(id)
    .bind(accepted_by)
    .bind(accepted_at)
    .bind(expires_on)
    .fetch_one(&mut **tx)
    .await?;
    Ok(doc_from_row(&row))
}

pub async fn reject(
    tx: &mut Tx,
    id: Uuid,
    rejected_by: &str,
    rejected_at: DateTime<Utc>,
    reason: &str,
) -> anyhow::Result<VendorDocument> {
    let row = sqlx::query(concat!(
        "UPDATE vendor_documents
         SET status = 'rejected', rejected_by = $2, rejected_at = $3, rejection_reason = $4
         WHERE id = $1
         RETURNING ",
        vdoc_cols!()
    ))
    .bind(id)
    .bind(rejected_by)
    .bind(rejected_at)
    .bind(reason)
    .fetch_one(&mut **tx)
    .await?;
    Ok(doc_from_row(&row))
}

pub async fn remove(
    tx: &mut Tx,
    id: Uuid,
    removed_by: &str,
    removed_at: DateTime<Utc>,
) -> anyhow::Result<VendorDocument> {
    let row = sqlx::query(concat!(
        "UPDATE vendor_documents
         SET removed_by = $2, removed_at = $3
         WHERE id = $1
         RETURNING ",
        vdoc_cols!()
    ))
    .bind(id)
    .bind(removed_by)
    .bind(removed_at)
    .fetch_one(&mut **tx)
    .await?;
    Ok(doc_from_row(&row))
}

pub struct ExpiringVendorDocument {
    pub vendor_name: String,
    pub doc: VendorDocument,
}

/// Live accepted vendor documents whose `expires_on <= cutoff`.
pub async fn list_expiring(
    tx: &mut Tx,
    cutoff: NaiveDate,
    vendor_id: Option<Uuid>,
    kind: Option<&str>,
) -> anyhow::Result<Vec<ExpiringVendorDocument>> {
    let rows = sqlx::query(concat!(
        "SELECT v.name AS vendor_name, ",
        vdoc_cols_aliased!(),
        " FROM vendor_documents vd
         JOIN vendors v ON v.org_id = vd.org_id AND v.id = vd.vendor_id
         WHERE vd.vendor_id IS NOT NULL
           AND vd.status = 'accepted'
           AND vd.removed_at IS NULL
           AND vd.expires_on IS NOT NULL
           AND vd.expires_on <= $1
           AND ($2::uuid IS NULL OR vd.vendor_id = $2)
           AND ($3::text IS NULL OR vd.kind = $3)
         ORDER BY vd.expires_on ASC, v.name ASC, vd.id ASC"
    ))
    .bind(cutoff)
    .bind(vendor_id)
    .bind(kind)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows
        .iter()
        .map(|r| ExpiringVendorDocument {
            vendor_name: r.get("vendor_name"),
            doc: doc_from_row(r),
        })
        .collect())
}

// ── Document requests ───────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize)]
pub struct VendorDocumentRequest {
    pub id: Uuid,
    pub vendor_id: Uuid,
    pub kind: String,
    pub due_on: Option<NaiveDate>,
    pub note: Option<String>,
    pub status: String,
    pub created_by: String,
    pub created_at: DateTime<Utc>,
    pub fulfilled_by_document_id: Option<Uuid>,
    pub fulfilled_at: Option<DateTime<Utc>>,
    pub cancelled_by: Option<String>,
    pub cancelled_at: Option<DateTime<Utc>>,
}

fn req_from_row(r: &PgRow) -> VendorDocumentRequest {
    VendorDocumentRequest {
        id: r.get("id"),
        vendor_id: r.get("vendor_id"),
        kind: r.get("kind"),
        due_on: r.get("due_on"),
        note: r.get("note"),
        status: r.get("status"),
        created_by: r.get("created_by"),
        created_at: r.get("created_at"),
        fulfilled_by_document_id: r.get("fulfilled_by_document_id"),
        fulfilled_at: r.get("fulfilled_at"),
        cancelled_by: r.get("cancelled_by"),
        cancelled_at: r.get("cancelled_at"),
    }
}

/// Inserts an open document request. Returns `None` if an open request of the
/// same kind already exists on this vendor.
#[allow(clippy::too_many_arguments)]
pub async fn insert_request(
    tx: &mut Tx,
    org_id: Uuid,
    vendor_id: Uuid,
    kind: &str,
    due_on: Option<NaiveDate>,
    note: Option<&str>,
    created_by: &str,
    created_at: DateTime<Utc>,
) -> anyhow::Result<Option<VendorDocumentRequest>> {
    let row = sqlx::query(concat!(
        "INSERT INTO vendor_document_requests
            (id, org_id, vendor_id, kind, due_on, note, status, created_by, created_at)
         VALUES ($1, $2, $3, $4, $5, $6, 'open', $7, $8)
         ON CONFLICT (org_id, vendor_id, kind) WHERE status = 'open' DO NOTHING
         RETURNING ",
        req_cols!()
    ))
    .bind(Uuid::new_v4())
    .bind(org_id)
    .bind(vendor_id)
    .bind(kind)
    .bind(due_on)
    .bind(note)
    .bind(created_by)
    .bind(created_at)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.as_ref().map(req_from_row))
}

pub async fn get_request_for_update(
    tx: &mut Tx,
    id: Uuid,
) -> anyhow::Result<Option<VendorDocumentRequest>> {
    let row = sqlx::query(concat!(
        "SELECT ",
        req_cols!(),
        " FROM vendor_document_requests WHERE id = $1 FOR UPDATE"
    ))
    .bind(id)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.as_ref().map(req_from_row))
}

pub async fn list_requests_for_vendor(
    tx: &mut Tx,
    vendor_id: Uuid,
) -> anyhow::Result<Vec<VendorDocumentRequest>> {
    let rows = sqlx::query(concat!(
        "SELECT ",
        req_cols!(),
        " FROM vendor_document_requests
         WHERE vendor_id = $1
         ORDER BY CASE status WHEN 'open' THEN 0 WHEN 'fulfilled' THEN 1 ELSE 2 END,
                  due_on ASC NULLS LAST, created_at DESC"
    ))
    .bind(vendor_id)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.iter().map(req_from_row).collect())
}

pub async fn list_open_requests_for_vendor(
    tx: &mut Tx,
    vendor_id: Uuid,
) -> anyhow::Result<Vec<VendorDocumentRequest>> {
    let rows = sqlx::query(concat!(
        "SELECT ",
        req_cols!(),
        " FROM vendor_document_requests
         WHERE vendor_id = $1 AND status = 'open'
         ORDER BY created_at ASC
         FOR UPDATE"
    ))
    .bind(vendor_id)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.iter().map(req_from_row).collect())
}

pub async fn fulfil_request(
    tx: &mut Tx,
    request_id: Uuid,
    vendor_document_id: Uuid,
    at: DateTime<Utc>,
) -> anyhow::Result<VendorDocumentRequest> {
    let row = sqlx::query(concat!(
        "UPDATE vendor_document_requests
         SET status = 'fulfilled', fulfilled_by_document_id = $2, fulfilled_at = $3
         WHERE id = $1 AND status = 'open'
         RETURNING ",
        req_cols!()
    ))
    .bind(request_id)
    .bind(vendor_document_id)
    .bind(at)
    .fetch_one(&mut **tx)
    .await?;
    Ok(req_from_row(&row))
}

pub async fn cancel_request(
    tx: &mut Tx,
    request_id: Uuid,
    cancelled_by: &str,
    at: DateTime<Utc>,
) -> anyhow::Result<VendorDocumentRequest> {
    let row = sqlx::query(concat!(
        "UPDATE vendor_document_requests
         SET status = 'cancelled', cancelled_by = $2, cancelled_at = $3
         WHERE id = $1 AND status = 'open'
         RETURNING ",
        req_cols!()
    ))
    .bind(request_id)
    .bind(cancelled_by)
    .bind(at)
    .fetch_one(&mut **tx)
    .await?;
    Ok(req_from_row(&row))
}

// ── Sealed vendor taxpayer IDs ──────────────────────────────────────────────

/// Stored taxpayer ID record. Intentionally does NOT implement `Serialize`,
/// and its `Debug` impl redacts `tin_sealed`.
#[derive(Clone)]
pub struct VendorTaxId {
    pub vendor_id: Uuid,
    pub tin_type: String,
    pub tin_last4: String,
    pub tin_sealed: Vec<u8>,
    pub source_document_id: Option<Uuid>,
    pub updated_by: String,
    pub updated_at: DateTime<Utc>,
}

impl fmt::Debug for VendorTaxId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VendorTaxId")
            .field("vendor_id", &self.vendor_id)
            .field("tin_type", &self.tin_type)
            .field("tin_last4", &self.tin_last4)
            .field("tin_sealed", &"[REDACTED]")
            .field("source_document_id", &self.source_document_id)
            .field("updated_by", &self.updated_by)
            .field("updated_at", &self.updated_at)
            .finish()
    }
}

fn tax_id_from_row(r: &PgRow) -> VendorTaxId {
    VendorTaxId {
        vendor_id: r.get("vendor_id"),
        tin_type: r.get("tin_type"),
        tin_last4: r.get("tin_last4"),
        tin_sealed: r.get("tin_sealed"),
        source_document_id: r.get("source_document_id"),
        updated_by: r.get("updated_by"),
        updated_at: r.get("updated_at"),
    }
}

pub async fn get_tax_id(tx: &mut Tx, vendor_id: Uuid) -> anyhow::Result<Option<VendorTaxId>> {
    let row = sqlx::query(
        "SELECT vendor_id, tin_type, tin_last4, tin_sealed, source_document_id, updated_by, updated_at
         FROM vendor_tax_ids WHERE vendor_id = $1",
    )
    .bind(vendor_id)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.as_ref().map(tax_id_from_row))
}

#[allow(clippy::too_many_arguments)]
pub async fn upsert_tax_id(
    tx: &mut Tx,
    org_id: Uuid,
    vendor_id: Uuid,
    tin_type: &str,
    tin_last4: &str,
    tin_sealed: &[u8],
    source_document_id: Option<Uuid>,
    updated_by: &str,
    updated_at: DateTime<Utc>,
) -> anyhow::Result<VendorTaxId> {
    let row = sqlx::query(
        "INSERT INTO vendor_tax_ids
            (vendor_id, org_id, tin_type, tin_last4, tin_sealed, source_document_id, updated_by, updated_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
         ON CONFLICT (vendor_id) DO UPDATE SET
            tin_type = EXCLUDED.tin_type,
            tin_last4 = EXCLUDED.tin_last4,
            tin_sealed = EXCLUDED.tin_sealed,
            source_document_id = EXCLUDED.source_document_id,
            updated_by = EXCLUDED.updated_by,
            updated_at = EXCLUDED.updated_at
         RETURNING vendor_id, tin_type, tin_last4, tin_sealed, source_document_id, updated_by, updated_at",
    )
    .bind(vendor_id)
    .bind(org_id)
    .bind(tin_type)
    .bind(tin_last4)
    .bind(tin_sealed)
    .bind(source_document_id)
    .bind(updated_by)
    .bind(updated_at)
    .fetch_one(&mut **tx)
    .await?;
    Ok(tax_id_from_row(&row))
}
