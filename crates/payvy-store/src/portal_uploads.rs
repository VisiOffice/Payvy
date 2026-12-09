//! Invoices a vendor contact uploads through the portal (issue #182).
//!
//! The file itself is an ordinary inbox document (`source = 'portal'`). What
//! lives here is the company's upload setting and the vendor's own list of
//! uploads. Every read and write a vendor contact makes is a method on
//! [`PortalScope`], so it binds both the company and the vendor, like every
//! other portal read.

use chrono::{DateTime, Utc};
use serde::Serialize;
use sqlx::{Row, postgres::PgRow};
use uuid::Uuid;

use crate::Tx;
use crate::portal::PortalScope;

/// Defaults when the company never changed them.
pub const DEFAULT_MAX_MB: i32 = 20;
pub const DEFAULT_PER_DAY: i32 = 50;

/// Whether the company takes invoices through the portal, and its limits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct UploadSettings {
    pub accept_uploads: bool,
    pub max_mb: i32,
    pub per_day: i32,
}

impl Default for UploadSettings {
    fn default() -> Self {
        Self {
            accept_uploads: false,
            max_mb: DEFAULT_MAX_MB,
            per_day: DEFAULT_PER_DAY,
        }
    }
}

fn settings_from(row: &PgRow) -> UploadSettings {
    UploadSettings {
        accept_uploads: row.get("accept_uploads"),
        max_mb: row.get("upload_max_mb"),
        per_day: row.get("uploads_per_day"),
    }
}

/// The company's upload setting (company side).
pub async fn settings(tx: &mut Tx, org: Uuid) -> anyhow::Result<UploadSettings> {
    let row = sqlx::query(
        "SELECT accept_uploads, upload_max_mb, uploads_per_day
           FROM portal_settings WHERE org_id = $1",
    )
    .bind(org)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.as_ref().map(settings_from).unwrap_or_default())
}

/// Writes the upload setting. The caller holds
/// `portal::lock_settings`, which also makes the row.
pub async fn set_settings(
    tx: &mut Tx,
    org: Uuid,
    new: UploadSettings,
    now: DateTime<Utc>,
    actor: &str,
) -> anyhow::Result<()> {
    sqlx::query(
        "UPDATE portal_settings
            SET accept_uploads = $2, upload_max_mb = $3, uploads_per_day = $4,
                updated_at = $5, updated_by = $6
          WHERE org_id = $1",
    )
    .bind(org)
    .bind(new.accept_uploads)
    .bind(new.max_mb)
    .bind(new.per_day)
    .bind(now)
    .bind(actor)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// What became of an upload.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// A new inbox document.
    Received,
    /// The same file was already here: no new document.
    Duplicate,
    /// The malware scan refused it: never stored, never in the inbox.
    Rejected,
}

impl Outcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Outcome::Received => "received",
            Outcome::Duplicate => "duplicate",
            Outcome::Rejected => "rejected",
        }
    }

    fn parse(raw: &str) -> anyhow::Result<Self> {
        Ok(match raw {
            "received" => Outcome::Received,
            "duplicate" => Outcome::Duplicate,
            "rejected" => Outcome::Rejected,
            other => anyhow::bail!("unknown portal upload outcome {other:?}"),
        })
    }
}

pub struct NewUpload<'a> {
    pub document_id: Option<Uuid>,
    pub outcome: Outcome,
    pub filename: &'a str,
    pub size_bytes: i64,
    pub sha256: &'a str,
    pub po_number: Option<&'a str>,
    pub created_at: DateTime<Utc>,
}

/// One of this vendor's uploads, with only what the vendor may see about the
/// document behind it. Not serialized: the portal command builds the
/// vendor's view.
#[derive(Debug, Clone)]
pub struct PortalUpload {
    pub id: Uuid,
    pub document_id: Option<Uuid>,
    pub outcome: Outcome,
    pub filename: String,
    pub size_bytes: i64,
    pub po_number: Option<String>,
    pub created_at: DateTime<Utc>,
    /// For a duplicate: when the earlier copy arrived, only when that copy
    /// is this vendor's (uploaded by one of its contacts, or filed with one
    /// of its bills). Another sender's copy says nothing.
    pub earlier_received_at: Option<DateTime<Utc>>,
    /// The bill of this vendor the document is filed with, if any.
    pub bill_id: Option<Uuid>,
}

macro_rules! upload_cols {
    () => {
        "u.id, u.document_id, u.outcome, u.filename, u.size_bytes, u.po_number, u.created_at,
         CASE WHEN u.outcome = 'duplicate'
                   AND (d.portal_vendor_id = u.vendor_id OR b.vendor_id = u.vendor_id)
              THEN d.received_at END AS earlier_received_at,
         CASE WHEN b.vendor_id = u.vendor_id THEN b.id END AS bill_id"
    };
}

macro_rules! upload_from {
    () => {
        " FROM portal_uploads u
          LEFT JOIN documents d ON d.id = u.document_id AND d.org_id = u.org_id
          LEFT JOIN bills b ON b.id = d.bill_id AND b.org_id = d.org_id"
    };
}

fn upload_row(row: &PgRow) -> anyhow::Result<PortalUpload> {
    Ok(PortalUpload {
        id: row.get("id"),
        document_id: row.get("document_id"),
        outcome: Outcome::parse(row.get("outcome"))?,
        filename: row.get("filename"),
        size_bytes: row.get("size_bytes"),
        po_number: row.get("po_number"),
        created_at: row.get("created_at"),
        earlier_received_at: row.get("earlier_received_at"),
        bill_id: row.get("bill_id"),
    })
}

impl PortalScope {
    /// The company's upload setting, read for this vendor.
    pub async fn upload_settings(&self, tx: &mut Tx) -> anyhow::Result<UploadSettings> {
        let row = sqlx::query(
            "SELECT s.accept_uploads, s.upload_max_mb, s.uploads_per_day FROM portal_settings s
              WHERE s.org_id = $1
                AND EXISTS (SELECT 1 FROM vendors v WHERE v.org_id = s.org_id AND v.id = $2)",
        )
        .bind(self.org_id())
        .bind(self.vendor_id())
        .fetch_optional(&mut **tx)
        .await?;
        Ok(row.as_ref().map(settings_from).unwrap_or_default())
    }

    /// Serializes this vendor's uploads until the transaction ends, so two
    /// at once can't both slip under the daily limit.
    pub async fn lock_uploads(&self, tx: &mut Tx) -> anyhow::Result<()> {
        sqlx::query(
            "SELECT pg_advisory_xact_lock(hashtextextended('payvy.portal_uploads.' || $1::text, 0))",
        )
        .bind(self.vendor_id())
        .execute(&mut **tx)
        .await?;
        Ok(())
    }

    /// How many uploads this vendor made since `since`, whatever became of
    /// them.
    pub async fn uploads_since(&self, tx: &mut Tx, since: DateTime<Utc>) -> anyhow::Result<i64> {
        let n: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM portal_uploads
              WHERE org_id = $1 AND vendor_id = $2 AND created_at > $3",
        )
        .bind(self.org_id())
        .bind(self.vendor_id())
        .bind(since)
        .fetch_one(&mut **tx)
        .await?;
        Ok(n)
    }

    /// Records an upload by this contact for this vendor.
    pub async fn record_upload(
        &self,
        tx: &mut Tx,
        new: &NewUpload<'_>,
    ) -> anyhow::Result<PortalUpload> {
        let id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO portal_uploads
                (id, org_id, vendor_id, contact_id, document_id, outcome, filename, size_bytes,
                 sha256, po_number, created_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)",
        )
        .bind(id)
        .bind(self.org_id())
        .bind(self.vendor_id())
        .bind(self.contact_id())
        .bind(new.document_id)
        .bind(new.outcome.as_str())
        .bind(new.filename)
        .bind(new.size_bytes)
        .bind(new.sha256)
        .bind(new.po_number)
        .bind(new.created_at)
        .execute(&mut **tx)
        .await?;
        self.upload(tx, id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("portal upload {id} was written but can't be read"))
    }

    /// One upload of this vendor. None for another vendor's or company's.
    pub async fn upload(&self, tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<PortalUpload>> {
        let row = sqlx::query(concat!(
            "SELECT ",
            upload_cols!(),
            upload_from!(),
            " WHERE u.org_id = $1 AND u.vendor_id = $2 AND u.id = $3"
        ))
        .bind(self.org_id())
        .bind(self.vendor_id())
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
        row.as_ref().map(upload_row).transpose()
    }

    /// This vendor's uploads, newest first, from any of its contacts.
    pub async fn uploads(&self, tx: &mut Tx, limit: i64) -> anyhow::Result<Vec<PortalUpload>> {
        let rows = sqlx::query(concat!(
            "SELECT ",
            upload_cols!(),
            upload_from!(),
            " WHERE u.org_id = $1 AND u.vendor_id = $2
              ORDER BY u.created_at DESC, u.id DESC
              LIMIT $3"
        ))
        .bind(self.org_id())
        .bind(self.vendor_id())
        .bind(limit)
        .fetch_all(&mut **tx)
        .await?;
        rows.iter().map(upload_row).collect()
    }
}

/// Where a portal document came from, for the company: the vendor and
/// contact, and the PO number the vendor typed. Resolves a document split
/// from an upload to the upload.
#[derive(Debug, Clone, Serialize)]
pub struct PortalOrigin {
    pub vendor_id: Uuid,
    pub vendor_name: String,
    pub contact_id: Uuid,
    pub contact_name: String,
    pub contact_email: String,
    pub po_number: Option<String>,
}

pub async fn origin(tx: &mut Tx, document_id: Uuid) -> anyhow::Result<Option<PortalOrigin>> {
    let row = sqlx::query(
        "SELECT d.portal_vendor_id, v.name AS vendor_name, d.submitted_by_contact,
                c.name AS contact_name, c.email AS contact_email,
                (SELECT u.po_number FROM portal_uploads u
                  WHERE u.org_id = d.org_id AND u.outcome = 'received'
                    AND u.document_id = COALESCE(d.derived_from, d.id)
                  ORDER BY u.created_at LIMIT 1) AS po_number
           FROM documents d
           JOIN vendors v ON v.id = d.portal_vendor_id AND v.org_id = d.org_id
           JOIN vendor_contacts c ON c.id = d.submitted_by_contact AND c.org_id = d.org_id
          WHERE d.id = $1 AND d.source = 'portal'",
    )
    .bind(document_id)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.map(|r| PortalOrigin {
        vendor_id: r.get("portal_vendor_id"),
        vendor_name: r.get("vendor_name"),
        contact_id: r.get("submitted_by_contact"),
        contact_name: r.get("contact_name"),
        contact_email: r.get("contact_email"),
        po_number: r.get("po_number"),
    }))
}
