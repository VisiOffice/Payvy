//! Storage for company-defined vendor groups (`vendor_groups`,
//! `vendor_group_memberships`).

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use payvy_domain::vendor_groups::VendorGroup;
use serde::Serialize;
use sqlx::Row;
use sqlx::postgres::PgRow;
use uuid::Uuid;

use crate::Tx;

macro_rules! group_cols {
    () => {
        "id, name, description, created_by, created_at, retired_at, retired_by"
    };
}

fn group_from(r: &PgRow) -> VendorGroup {
    VendorGroup {
        id: r.get("id"),
        name: r.get("name"),
        description: r.get("description"),
        created_by: r.get("created_by"),
        created_at: r.get("created_at"),
        retired_at: r.get("retired_at"),
        retired_by: r.get("retired_by"),
    }
}

/// Group metadata plus live member count for listing.
#[derive(Debug, Clone, Serialize)]
pub struct VendorGroupSummary {
    #[serde(flatten)]
    pub group: VendorGroup,
    pub vendor_count: i64,
}

/// Serializes vendor-group definition writes within one company (enforcing the
/// 50-live-group limit and unique live names).
pub async fn lock_groups(tx: &mut Tx, org_id: Uuid) -> anyhow::Result<()> {
    sqlx::query(
        "SELECT pg_advisory_xact_lock(hashtextextended('payvy.vendor_groups.' || $1::text, 0))",
    )
    .bind(org_id)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

pub async fn count_live(tx: &mut Tx) -> anyhow::Result<i64> {
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM vendor_groups WHERE retired_at IS NULL")
        .fetch_one(&mut **tx)
        .await?;
    Ok(n)
}

pub async fn list_groups(
    tx: &mut Tx,
    include_retired: bool,
) -> anyhow::Result<Vec<VendorGroupSummary>> {
    let rows = sqlx::query(
        "SELECT g.id, g.name, g.description, g.created_by, g.created_at, g.retired_at, g.retired_by,
                (SELECT count(*) FROM vendor_group_memberships m WHERE m.group_id = g.id) AS vendor_count
         FROM vendor_groups g
         WHERE ($1::boolean OR g.retired_at IS NULL)
         ORDER BY (g.retired_at IS NOT NULL) ASC, g.name ASC, g.created_at ASC",
    )
    .bind(include_retired)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows
        .iter()
        .map(|r| VendorGroupSummary {
            group: group_from(r),
            vendor_count: r.get("vendor_count"),
        })
        .collect())
}

pub async fn get_live_by_name(tx: &mut Tx, name: &str) -> anyhow::Result<Option<VendorGroup>> {
    let row = sqlx::query(concat!(
        "SELECT ",
        group_cols!(),
        " FROM vendor_groups WHERE name = $1 AND retired_at IS NULL"
    ))
    .bind(name)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.as_ref().map(group_from))
}

pub async fn get_by_name_latest(tx: &mut Tx, name: &str) -> anyhow::Result<Option<VendorGroup>> {
    let row = sqlx::query(concat!(
        "SELECT ",
        group_cols!(),
        " FROM vendor_groups WHERE name = $1 ORDER BY (retired_at IS NOT NULL) ASC, created_at DESC LIMIT 1"
    ))
    .bind(name)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.as_ref().map(group_from))
}

pub async fn insert_group(
    tx: &mut Tx,
    org_id: Uuid,
    id: Uuid,
    name: &str,
    description: Option<&str>,
    created_by: &str,
    created_at: DateTime<Utc>,
) -> anyhow::Result<Option<VendorGroup>> {
    let row = sqlx::query(concat!(
        "INSERT INTO vendor_groups (id, org_id, name, description, created_by, created_at)
         VALUES ($1, $2, $3, $4, $5, $6)
         ON CONFLICT (org_id, name) WHERE retired_at IS NULL DO NOTHING
         RETURNING ",
        group_cols!()
    ))
    .bind(id)
    .bind(org_id)
    .bind(name)
    .bind(description)
    .bind(created_by)
    .bind(created_at)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.as_ref().map(group_from))
}

pub async fn retire_group(
    tx: &mut Tx,
    id: Uuid,
    retired_by: &str,
    retired_at: DateTime<Utc>,
) -> anyhow::Result<Option<VendorGroup>> {
    let row = sqlx::query(concat!(
        "UPDATE vendor_groups
         SET retired_at = $2, retired_by = $3
         WHERE id = $1 AND retired_at IS NULL
         RETURNING ",
        group_cols!()
    ))
    .bind(id)
    .bind(retired_at)
    .bind(retired_by)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.as_ref().map(group_from))
}

/// Adds a vendor to a live group. Returns `true` if inserted, `false` if already a member.
pub async fn add_member(
    tx: &mut Tx,
    org_id: Uuid,
    vendor_id: Uuid,
    group_id: Uuid,
    added_by: &str,
    added_at: DateTime<Utc>,
) -> anyhow::Result<bool> {
    let res = sqlx::query(
        "INSERT INTO vendor_group_memberships (org_id, vendor_id, group_id, added_by, added_at)
         VALUES ($1, $2, $3, $4, $5)
         ON CONFLICT (vendor_id, group_id) DO NOTHING",
    )
    .bind(org_id)
    .bind(vendor_id)
    .bind(group_id)
    .bind(added_by)
    .bind(added_at)
    .execute(&mut **tx)
    .await?;
    Ok(res.rows_affected() > 0)
}

/// Removes a vendor from a group. Returns `true` if removed, `false` if not a member.
pub async fn remove_member(tx: &mut Tx, vendor_id: Uuid, group_id: Uuid) -> anyhow::Result<bool> {
    let res =
        sqlx::query("DELETE FROM vendor_group_memberships WHERE vendor_id = $1 AND group_id = $2")
            .bind(vendor_id)
            .bind(group_id)
            .execute(&mut **tx)
            .await?;
    Ok(res.rows_affected() > 0)
}

/// Sorted live group names for one vendor.
pub async fn groups_for_vendor(tx: &mut Tx, vendor_id: Uuid) -> anyhow::Result<Vec<String>> {
    let rows = sqlx::query_scalar(
        "SELECT g.name
         FROM vendor_group_memberships m
         JOIN vendor_groups g ON g.id = m.group_id
         WHERE m.vendor_id = $1 AND g.retired_at IS NULL
         ORDER BY g.name ASC",
    )
    .bind(vendor_id)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows)
}

/// Sorted live group names for a batch of vendors.
pub async fn groups_for_vendors(
    tx: &mut Tx,
    vendor_ids: &[Uuid],
) -> anyhow::Result<HashMap<Uuid, Vec<String>>> {
    let mut out: HashMap<Uuid, Vec<String>> = HashMap::new();
    if vendor_ids.is_empty() {
        return Ok(out);
    }
    let rows = sqlx::query(
        "SELECT m.vendor_id, g.name
         FROM vendor_group_memberships m
         JOIN vendor_groups g ON g.id = m.group_id
         WHERE m.vendor_id = ANY($1) AND g.retired_at IS NULL
         ORDER BY m.vendor_id, g.name ASC",
    )
    .bind(vendor_ids)
    .fetch_all(&mut **tx)
    .await?;
    for r in rows {
        let vid: Uuid = r.get("vendor_id");
        let name: String = r.get("name");
        out.entry(vid).or_default().push(name);
    }
    Ok(out)
}

/// Resolves vendor display names for a batch of vendor IDs (under RLS).
pub async fn vendor_names_by_id(
    tx: &mut Tx,
    vendor_ids: &[Uuid],
) -> anyhow::Result<HashMap<Uuid, String>> {
    let mut out = HashMap::new();
    if vendor_ids.is_empty() {
        return Ok(out);
    }
    let rows = sqlx::query("SELECT id, name FROM vendors WHERE id = ANY($1)")
        .bind(vendor_ids)
        .fetch_all(&mut **tx)
        .await?;
    for r in rows {
        out.insert(r.get("id"), r.get("name"));
    }
    Ok(out)
}
