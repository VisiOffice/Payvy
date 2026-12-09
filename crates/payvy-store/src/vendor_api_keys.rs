//! Read-only API keys for vendors: one company's one vendor, created by a
//! signed-in vendor contact, revoked by that vendor or by the company.
//!
//! Only the SHA-256 hash is stored. Every read here runs in the company's
//! scoped transaction (`vendor_api_keys` has forced row-level security);
//! the key itself carries its company id so authentication can open that
//! scope before it knows anything else.

use chrono::{DateTime, Utc};
use serde::Serialize;
use sqlx::Row;
use uuid::Uuid;

use crate::{Store, Tx};

/// The actor name a vendor API key acts and is recorded as.
pub fn key_actor_name(key_id: Uuid) -> String {
    format!("vendor_key:{key_id}")
}

/// A vendor API key as lists show it: never the secret or its hash.
#[derive(Debug, Clone, Serialize)]
pub struct VendorApiKey {
    pub id: Uuid,
    pub vendor_id: Uuid,
    pub contact_id: Uuid,
    pub name: String,
    pub created_at: DateTime<Utc>,
    pub created_by: String,
    pub expires_at: Option<DateTime<Utc>>,
    pub last_used_at: Option<DateTime<Utc>>,
    pub revoked_at: Option<DateTime<Utc>>,
    pub revoked_by: Option<String>,
}

fn key_from(r: &sqlx::postgres::PgRow) -> VendorApiKey {
    VendorApiKey {
        id: r.get("id"),
        vendor_id: r.get("vendor_id"),
        contact_id: r.get("contact_id"),
        name: r.get("name"),
        created_at: r.get("created_at"),
        created_by: r.get("created_by"),
        expires_at: r.get("expires_at"),
        last_used_at: r.get("last_used_at"),
        revoked_at: r.get("revoked_at"),
        revoked_by: r.get("revoked_by"),
    }
}

pub struct NewVendorApiKey<'a> {
    pub id: Uuid,
    pub org_id: Uuid,
    pub vendor_id: Uuid,
    pub contact_id: Uuid,
    pub name: &'a str,
    pub key_hash: &'a str,
    pub created_by: &'a str,
    pub at: DateTime<Utc>,
    pub expires_at: Option<DateTime<Utc>>,
}

pub async fn insert_vendor_api_key(tx: &mut Tx, k: &NewVendorApiKey<'_>) -> anyhow::Result<()> {
    sqlx::query(
        "INSERT INTO vendor_api_keys
            (id, org_id, vendor_id, contact_id, name, key_hash, created_at, created_by, expires_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
    )
    .bind(k.id)
    .bind(k.org_id)
    .bind(k.vendor_id)
    .bind(k.contact_id)
    .bind(k.name)
    .bind(k.key_hash)
    .bind(k.at)
    .bind(k.created_by)
    .bind(k.expires_at)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Serializes key creation for one vendor until the transaction ends.
pub async fn lock_vendor_keys(tx: &mut Tx, org: Uuid, vendor: Uuid) -> anyhow::Result<()> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("vendor_api_keys:{org}:{vendor}"))
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// How many of this vendor's keys are neither revoked nor expired.
/// Keys made for this vendor since `since`, revoked ones included.
pub async fn keys_created_since(
    tx: &mut Tx,
    org: Uuid,
    vendor: Uuid,
    since: DateTime<Utc>,
) -> anyhow::Result<i64> {
    Ok(sqlx::query_scalar(
        "SELECT count(*) FROM vendor_api_keys
          WHERE org_id = $1 AND vendor_id = $2 AND created_at > $3",
    )
    .bind(org)
    .bind(vendor)
    .bind(since)
    .fetch_one(&mut **tx)
    .await?)
}

/// Marks that this key's use of `command` is being recorded now, at most
/// once an hour per key and command. True when the caller should record it.
pub async fn claim_use_record(
    tx: &mut Tx,
    org: Uuid,
    key: Uuid,
    command: &str,
    now: DateTime<Utc>,
) -> anyhow::Result<bool> {
    Ok(sqlx::query(
        "UPDATE vendor_api_keys
            SET use_recorded = use_recorded || jsonb_build_object($3::text, $4::timestamptz)
          WHERE org_id = $1 AND id = $2
            AND (use_recorded ->> $3 IS NULL
                 OR (use_recorded ->> $3)::timestamptz <= $4::timestamptz - interval '1 hour')",
    )
    .bind(org)
    .bind(key)
    .bind(command)
    .bind(now)
    .execute(&mut **tx)
    .await?
    .rows_affected()
        == 1)
}

pub async fn live_key_count(
    tx: &mut Tx,
    org: Uuid,
    vendor: Uuid,
    now: DateTime<Utc>,
) -> anyhow::Result<i64> {
    Ok(sqlx::query_scalar(
        "SELECT count(*) FROM vendor_api_keys
          WHERE org_id = $1 AND vendor_id = $2 AND revoked_at IS NULL
            AND (expires_at IS NULL OR expires_at > $3)",
    )
    .bind(org)
    .bind(vendor)
    .bind(now)
    .fetch_one(&mut **tx)
    .await?)
}

/// This vendor's keys, live first, newest first.
pub async fn vendor_api_keys(
    tx: &mut Tx,
    org: Uuid,
    vendor: Uuid,
) -> anyhow::Result<Vec<VendorApiKey>> {
    let rows = sqlx::query(concat!(
        "SELECT ",
        "id, vendor_id, contact_id, name, created_at, created_by, expires_at, last_used_at, revoked_at, revoked_by",
        " FROM vendor_api_keys WHERE org_id = $1 AND vendor_id = $2
          ORDER BY revoked_at IS NOT NULL, created_at DESC, id DESC"
    ))
    .bind(org)
    .bind(vendor)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.iter().map(key_from).collect())
}

/// One key of this company, its row locked. None when there is no such key
/// in this company, whatever vendor it belongs to.
pub async fn lock_vendor_api_key(
    tx: &mut Tx,
    org: Uuid,
    id: Uuid,
) -> anyhow::Result<Option<VendorApiKey>> {
    let row = sqlx::query(concat!(
        "SELECT ",
        "id, vendor_id, contact_id, name, created_at, created_by, expires_at, last_used_at, revoked_at, revoked_by",
        " FROM vendor_api_keys WHERE org_id = $1 AND id = $2 FOR UPDATE"
    ))
    .bind(org)
    .bind(id)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.as_ref().map(key_from))
}

/// Revokes a key already locked with [`lock_vendor_api_key`]. The caller
/// has checked it was live, so a no-op cannot slip through as a success.
pub async fn revoke_vendor_api_key(
    tx: &mut Tx,
    org: Uuid,
    id: Uuid,
    by: &str,
    at: DateTime<Utc>,
) -> anyhow::Result<VendorApiKey> {
    sqlx::query(
        "UPDATE vendor_api_keys SET revoked_at = $3, revoked_by = $4
          WHERE org_id = $1 AND id = $2 AND revoked_at IS NULL",
    )
    .bind(org)
    .bind(id)
    .bind(at)
    .bind(by)
    .execute(&mut **tx)
    .await?;
    lock_vendor_api_key(tx, org, id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("revoked vendor API key missing"))
}

/// Revokes every live key a contact created. Returns how many. Used when
/// the contact is removed or loses portal access, and when the portal is
/// turned off (`contact` is then every contact of the company).
pub async fn revoke_keys_of_contact(
    tx: &mut Tx,
    org: Uuid,
    contact: Uuid,
    by: &str,
    at: DateTime<Utc>,
) -> anyhow::Result<u64> {
    Ok(sqlx::query(
        "UPDATE vendor_api_keys SET revoked_at = $3, revoked_by = $4
          WHERE org_id = $1 AND contact_id = $2 AND revoked_at IS NULL",
    )
    .bind(org)
    .bind(contact)
    .bind(at)
    .bind(by)
    .execute(&mut **tx)
    .await?
    .rows_affected())
}

pub async fn revoke_all_keys(
    tx: &mut Tx,
    org: Uuid,
    by: &str,
    at: DateTime<Utc>,
) -> anyhow::Result<u64> {
    Ok(sqlx::query(
        "UPDATE vendor_api_keys SET revoked_at = $2, revoked_by = $3
          WHERE org_id = $1 AND revoked_at IS NULL",
    )
    .bind(org)
    .bind(at)
    .bind(by)
    .execute(&mut **tx)
    .await?
    .rows_affected())
}

/// What a presented vendor API key authenticates as.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VendorKeyAuth {
    pub key_id: Uuid,
    pub vendor_id: Uuid,
    pub contact_id: Uuid,
}

impl Store {
    /// The key behind this hash in this company, if it may still be used:
    /// not revoked, not expired, its contact live with portal access, and
    /// the company's portal on. Records the use (`last_used_at`) in the
    /// same transaction. None answers every refusal the same way.
    pub async fn actor_for_vendor_key_hash(
        &self,
        org: Uuid,
        key_hash: &str,
        now: DateTime<Utc>,
    ) -> anyhow::Result<Option<VendorKeyAuth>> {
        let mut tx = self.begin(org).await?;
        let row = sqlx::query(
            "SELECT k.id, k.vendor_id, k.contact_id
               FROM vendor_api_keys k
               JOIN vendor_contacts c
                 ON c.id = k.contact_id AND c.org_id = k.org_id AND c.vendor_id = k.vendor_id
               JOIN portal_settings s ON s.org_id = k.org_id
              WHERE k.org_id = $1 AND k.key_hash = $2
                AND k.revoked_at IS NULL
                AND (k.expires_at IS NULL OR k.expires_at > $3)
                AND c.removed_at IS NULL AND c.portal_access AND s.enabled",
        )
        .bind(org)
        .bind(key_hash)
        .bind(now)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(row) = row else {
            tx.rollback().await?;
            return Ok(None);
        };
        let auth = VendorKeyAuth {
            key_id: row.get("id"),
            vendor_id: row.get("vendor_id"),
            contact_id: row.get("contact_id"),
        };
        sqlx::query("UPDATE vendor_api_keys SET last_used_at = $2 WHERE org_id = $1 AND id = $3")
            .bind(org)
            .bind(now)
            .bind(auth.key_id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(Some(auth))
    }
}
