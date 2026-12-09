//! Storage for company-defined custom fields (`custom_field_defs`) and
//! JSON custom value columns on `bills`, `vendors`, and `purchase_orders`.

use chrono::{DateTime, Utc};
use payvy_domain::custom_fields::{
    ChoiceOption, EntityKind, FieldDef, FieldKind, RequiredByEntity,
};
use serde_json::Value;
use sqlx::Row;
use sqlx::postgres::PgRow;
use uuid::Uuid;

use crate::Tx;

macro_rules! def_cols {
    () => {
        "id, key, label, applies_to, kind, choices, required, position, vendor_visible, retired_at"
    };
}

fn def_from(r: &PgRow) -> anyhow::Result<FieldDef> {
    let raw_applies: Vec<String> = r.get("applies_to");
    let applies_to: Vec<EntityKind> = raw_applies
        .iter()
        .filter_map(|s| EntityKind::parse(s))
        .collect();
    let kind_str: String = r.get("kind");
    let kind =
        FieldKind::parse(&kind_str).ok_or_else(|| anyhow::anyhow!("unknown kind {kind_str}"))?;
    let choices: Vec<ChoiceOption> = serde_json::from_value(r.get::<Value, _>("choices"))?;
    let required: RequiredByEntity = serde_json::from_value(r.get::<Value, _>("required"))?;
    Ok(FieldDef {
        id: r.get("id"),
        key: r.get("key"),
        label: r.get("label"),
        applies_to,
        kind,
        choices,
        required,
        position: r.get("position"),
        vendor_visible: r.get("vendor_visible"),
        retired_at: r.get("retired_at"),
    })
}

/// Serializes custom-field definition writes within one company (enforcing the
/// 30-live-definition limit and unique live keys).
pub async fn lock_defs(tx: &mut Tx, org_id: Uuid) -> anyhow::Result<()> {
    sqlx::query(
        "SELECT pg_advisory_xact_lock(hashtextextended('payvy.custom_fields.' || $1::text, 0))",
    )
    .bind(org_id)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

pub async fn list_defs(tx: &mut Tx, include_retired: bool) -> anyhow::Result<Vec<FieldDef>> {
    let rows = sqlx::query(concat!(
        "SELECT ",
        def_cols!(),
        " FROM custom_field_defs
          WHERE ($1::boolean OR retired_at IS NULL)
          ORDER BY position ASC, key ASC, created_at ASC"
    ))
    .bind(include_retired)
    .fetch_all(&mut **tx)
    .await?;
    rows.iter().map(def_from).collect()
}

pub async fn count_live_defs(tx: &mut Tx) -> anyhow::Result<i64> {
    let n: i64 =
        sqlx::query_scalar("SELECT count(*) FROM custom_field_defs WHERE retired_at IS NULL")
            .fetch_one(&mut **tx)
            .await?;
    Ok(n)
}

pub async fn get_def(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<FieldDef>> {
    let row = sqlx::query(concat!(
        "SELECT ",
        def_cols!(),
        " FROM custom_field_defs WHERE id = $1"
    ))
    .bind(id)
    .fetch_optional(&mut **tx)
    .await?;
    row.as_ref().map(def_from).transpose()
}

pub async fn get_def_for_update(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<FieldDef>> {
    let row = sqlx::query(concat!(
        "SELECT ",
        def_cols!(),
        " FROM custom_field_defs WHERE id = $1 FOR UPDATE"
    ))
    .bind(id)
    .fetch_optional(&mut **tx)
    .await?;
    row.as_ref().map(def_from).transpose()
}

pub async fn next_position(tx: &mut Tx) -> anyhow::Result<i32> {
    let pos: i32 = sqlx::query_scalar(
        "SELECT coalesce(max(position) + 1, 0)::integer FROM custom_field_defs WHERE retired_at IS NULL",
    )
    .fetch_one(&mut **tx)
    .await?;
    Ok(pos)
}

pub struct NewDef<'a> {
    pub id: Uuid,
    pub key: &'a str,
    pub label: &'a str,
    pub applies_to: &'a [EntityKind],
    pub kind: FieldKind,
    pub choices: &'a [ChoiceOption],
    pub required: &'a RequiredByEntity,
    pub position: i32,
    pub vendor_visible: bool,
}

/// Inserts a new definition. Returns `Ok(None)` if a live definition with the
/// same `key` already exists in this company (SQLSTATE `23505`).
pub async fn insert_def(
    tx: &mut Tx,
    org_id: Uuid,
    n: &NewDef<'_>,
    actor: &str,
    now: DateTime<Utc>,
) -> anyhow::Result<Option<FieldDef>> {
    let applies: Vec<&str> = n.applies_to.iter().map(|e| e.as_str()).collect();
    let choices = serde_json::to_value(n.choices)?;
    let required = serde_json::to_value(n.required)?;

    sqlx::query("SAVEPOINT cf_insert_def")
        .execute(&mut **tx)
        .await?;
    let res = sqlx::query(concat!(
        "INSERT INTO custom_field_defs
            (id, org_id, key, label, applies_to, kind, choices, required, position,
             vendor_visible, created_by, created_at, updated_by, updated_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $11, $12)
         RETURNING ",
        def_cols!()
    ))
    .bind(n.id)
    .bind(org_id)
    .bind(n.key)
    .bind(n.label)
    .bind(&applies)
    .bind(n.kind.as_str())
    .bind(choices)
    .bind(required)
    .bind(n.position)
    .bind(n.vendor_visible)
    .bind(actor)
    .bind(now)
    .fetch_one(&mut **tx)
    .await;

    match res {
        Ok(row) => {
            sqlx::query("RELEASE SAVEPOINT cf_insert_def")
                .execute(&mut **tx)
                .await?;
            Ok(Some(def_from(&row)?))
        }
        Err(sqlx::Error::Database(db_err)) if db_err.code().as_deref() == Some("23505") => {
            sqlx::query("ROLLBACK TO SAVEPOINT cf_insert_def")
                .execute(&mut **tx)
                .await?;
            sqlx::query("RELEASE SAVEPOINT cf_insert_def")
                .execute(&mut **tx)
                .await?;
            Ok(None)
        }
        Err(e) => Err(e.into()),
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn update_def(
    tx: &mut Tx,
    id: Uuid,
    label: &str,
    applies_to: &[EntityKind],
    choices: &[ChoiceOption],
    required: &RequiredByEntity,
    position: i32,
    vendor_visible: bool,
    actor: &str,
    now: DateTime<Utc>,
) -> anyhow::Result<FieldDef> {
    let applies: Vec<&str> = applies_to.iter().map(|e| e.as_str()).collect();
    let choices = serde_json::to_value(choices)?;
    let required = serde_json::to_value(required)?;
    let row = sqlx::query(concat!(
        "UPDATE custom_field_defs
            SET label = $2,
                applies_to = $3,
                choices = $4,
                required = $5,
                position = $6,
                vendor_visible = $7,
                updated_by = $8,
                updated_at = $9
          WHERE id = $1
          RETURNING ",
        def_cols!()
    ))
    .bind(id)
    .bind(label)
    .bind(&applies)
    .bind(choices)
    .bind(required)
    .bind(position)
    .bind(vendor_visible)
    .bind(actor)
    .bind(now)
    .fetch_one(&mut **tx)
    .await?;
    def_from(&row)
}

pub async fn retire_def(
    tx: &mut Tx,
    id: Uuid,
    actor: &str,
    now: DateTime<Utc>,
) -> anyhow::Result<FieldDef> {
    let row = sqlx::query(concat!(
        "UPDATE custom_field_defs
            SET retired_at = $2,
                retired_by = $3,
                updated_by = $3,
                updated_at = $2
          WHERE id = $1
          RETURNING ",
        def_cols!()
    ))
    .bind(id)
    .bind(now)
    .bind(actor)
    .fetch_one(&mut **tx)
    .await?;
    def_from(&row)
}

/// Reactivates a retired definition. Returns `Ok(None)` if another live
/// definition already holds the same `key` (SQLSTATE `23505`).
pub async fn reactivate_def(
    tx: &mut Tx,
    id: Uuid,
    actor: &str,
    now: DateTime<Utc>,
) -> anyhow::Result<Option<FieldDef>> {
    sqlx::query("SAVEPOINT cf_reactivate_def")
        .execute(&mut **tx)
        .await?;
    let res = sqlx::query(concat!(
        "UPDATE custom_field_defs
            SET retired_at = NULL,
                retired_by = NULL,
                updated_by = $2,
                updated_at = $3
          WHERE id = $1
          RETURNING ",
        def_cols!()
    ))
    .bind(id)
    .bind(actor)
    .bind(now)
    .fetch_one(&mut **tx)
    .await;

    match res {
        Ok(row) => {
            sqlx::query("RELEASE SAVEPOINT cf_reactivate_def")
                .execute(&mut **tx)
                .await?;
            Ok(Some(def_from(&row)?))
        }
        Err(sqlx::Error::Database(db_err)) if db_err.code().as_deref() == Some("23505") => {
            sqlx::query("ROLLBACK TO SAVEPOINT cf_reactivate_def")
                .execute(&mut **tx)
                .await?;
            sqlx::query("RELEASE SAVEPOINT cf_reactivate_def")
                .execute(&mut **tx)
                .await?;
            Ok(None)
        }
        Err(e) => Err(e.into()),
    }
}

pub async fn set_bill_custom(tx: &mut Tx, bill_id: Uuid, custom: &Value) -> anyhow::Result<()> {
    sqlx::query("UPDATE bills SET custom = $2 WHERE id = $1")
        .bind(bill_id)
        .bind(custom)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

pub async fn set_vendor_custom(tx: &mut Tx, vendor_id: Uuid, custom: &Value) -> anyhow::Result<()> {
    sqlx::query("UPDATE vendors SET custom = $2 WHERE id = $1")
        .bind(vendor_id)
        .bind(custom)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

pub async fn set_po_metadata(
    tx: &mut Tx,
    po_id: Uuid,
    metadata: &Value,
    now: DateTime<Utc>,
) -> anyhow::Result<()> {
    sqlx::query("UPDATE purchase_orders SET metadata = $2, updated_at = $3 WHERE id = $1")
        .bind(po_id)
        .bind(metadata)
        .bind(now)
        .execute(&mut **tx)
        .await?;
    Ok(())
}
