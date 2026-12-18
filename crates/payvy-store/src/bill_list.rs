//! Keyset paging and aggregates share exactly the same tenant-scoped predicates.
use super::{Bill, PgRow, Tx, bill};
use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use sqlx::Row;
use uuid::Uuid;

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Sort {
    #[default]
    ReceivedDesc,
    DueAsc,
    AmountDesc,
    PaidDesc,
    ReleasedDesc,
    VendorAsc,
}

#[derive(Deserialize, Serialize, Clone)]
pub struct Position {
    pub sort: Sort,
    pub value: Option<String>,
    pub id: Uuid,
    pub through: DateTime<Utc>,
}

pub struct Filter {
    pub vendors: Option<Vec<Uuid>>,
    pub invoice: Option<String>,
    pub q: Option<String>,
    pub date_field: String,
    pub from: Option<NaiveDate>,
    pub to: Option<NaiveDate>,
    pub received_from: Option<DateTime<Utc>>,
    pub received_before: Option<DateTime<Utc>>,
    pub min: Option<i64>,
    pub max: Option<i64>,
    pub through: DateTime<Utc>,
    /// Select recorded releases for evaluation, or unreleased work for the Open tab.
    pub recorded: Option<bool>,
    /// Recorded releases whose workflow still waits at an earlier step.
    pub still_open: Vec<Uuid>,
    pub adjustments: (Vec<Uuid>, Vec<i64>),
    /// Defined `text` custom field keys (matched by `q`).
    pub custom_text_keys: Vec<String>,
    /// Up to 3 static custom field exact-match filter slots.
    pub custom: payvy_domain::custom_fields::CustomFilterSlots,
}

macro_rules! matching {
    () => { "WITH candidates AS (
        SELECT b.*,v.name AS vendor_name,coalesce(a.cents,b.amount_cents) AS payable,
           CASE $5::text WHEN 'due' THEN b.due_date WHEN 'paid' THEN b.paid_on
           ELSE b.invoice_date END AS filter_date
        FROM bills b JOIN vendors v ON v.id=b.vendor_id
        LEFT JOIN unnest($11::uuid[], $12::bigint[]) a(id,cents) ON a.id=b.id
        WHERE b.created_at <= $10
          AND ($1::uuid[] IS NULL OR b.vendor_id=ANY($1))
          AND ($2::text IS NULL OR b.invoice_key=$2)
          AND ($3::text IS NULL OR strpos(lower(v.name),lower($3))>0
               OR strpos(lower(b.invoice_number),lower($3))>0
               OR ($4::text <> '' AND strpos(split_part(b.invoice_key,'~',1),$4)>0)
               OR EXISTS (
                   SELECT 1 FROM unnest($17::text[]) AS tk
                   WHERE jsonb_typeof(b.custom->tk) = 'string'
                     AND strpos(lower(b.custom->>tk), lower($3)) > 0
               ))
          AND ($13::text[] IS NULL OR b.state=ANY($13))
          AND ($14::uuid[] IS NULL OR b.state <> 'open' OR b.id=ANY($14))
          AND ($15::boolean IS NULL OR ((b.released_at IS NOT NULL AND NOT b.id=ANY($16::uuid[]))=$15))
          AND ($18::text IS NULL OR (b.custom ? $18 AND (b.custom->>$18) = ANY($19::text[])))
          AND ($20::text IS NULL OR (b.custom ? $20 AND (b.custom->>$20) = ANY($21::text[])))
          AND ($22::text IS NULL OR (b.custom ? $22 AND (b.custom->>$22) = ANY($23::text[])))
      ), matches AS (
        SELECT * FROM candidates WHERE ($6::date IS NULL OR filter_date >= $6)
          AND ($7::date IS NULL OR filter_date <= $7)
          AND ($24::timestamptz IS NULL OR received_at >= $24)
          AND ($25::timestamptz IS NULL OR received_at < $25)
          AND ($8::bigint IS NULL OR payable >= $8) AND ($9::bigint IS NULL OR payable <= $9)
      ) " };
}
macro_rules! bind_filter {
    ($query:expr,$f:expr,$states:expr,$ids:expr) => {
        $query
            .bind(&$f.vendors)
            .bind(&$f.invoice)
            .bind(&$f.q)
            .bind($f.q.as_deref().map(payvy_domain::bills::invoice_key))
            .bind(&$f.date_field)
            .bind($f.from)
            .bind($f.to)
            .bind($f.min)
            .bind($f.max)
            .bind($f.through)
            .bind(&$f.adjustments.0)
            .bind(&$f.adjustments.1)
            .bind($states)
            .bind($ids)
            .bind($f.recorded)
            .bind(&$f.still_open)
            .bind(&$f.custom_text_keys)
            .bind($f.custom.key(0))
            .bind($f.custom.vals(0))
            .bind($f.custom.key(1))
            .bind($f.custom.vals(1))
            .bind($f.custom.key(2))
            .bind($f.custom.vals(2))
            .bind($f.received_from)
            .bind($f.received_before)
    };
}

pub async fn list_time(tx: &mut Tx) -> anyhow::Result<DateTime<Utc>> {
    Ok(sqlx::query_scalar("SELECT transaction_timestamp()")
        .fetch_one(&mut **tx)
        .await?)
}

pub async fn totals(
    tx: &mut Tx,
    f: &Filter,
    states: Option<&[String]>,
    open_ids: Option<&[Uuid]>,
) -> anyhow::Result<Vec<(String, String, i64, i64)>> {
    Ok(bind_filter!(
        sqlx::query_as(concat!(
            matching!(),
            "SELECT state,currency,count(*),sum(payable)::bigint FROM matches GROUP BY state,currency"
        )),
        f,
        states,
        open_ids
    )
    .fetch_all(&mut **tx)
    .await?)
}

pub struct Entry {
    pub bill: Bill,
    pub payable: i64,
    pub position: Position,
}

pub async fn page(
    tx: &mut Tx,
    f: &Filter,
    states: Option<&[String]>,
    open_ids: Option<&[Uuid]>,
    sort: Sort,
    after: Option<&Position>,
    limit: i64,
) -> anyhow::Result<Vec<Entry>> {
    // All orders put nulls last and break ties with the ascending bill UUID.
    // Keep the ordering type native; the opaque cursor serializes its text form.
    macro_rules! ordered {
        ($key:literal,$type:literal,$op:literal,$dir:literal) => {
            concat!(
                matching!(),
                "SELECT *, (",
                $key,
                ")::text AS cursor_value FROM matches
            WHERE $26::uuid IS NULL OR ((",
                $key,
                ") ",
                $op,
                " $27::text::",
                $type,
                ")
            OR ((",
                $key,
                ") IS NULL AND $27::text IS NOT NULL)
            OR ((",
                $key,
                ") IS NOT DISTINCT FROM $27::text::",
                $type,
                " AND id > $26)
            ORDER BY ",
                $key,
                " ",
                $dir,
                " NULLS LAST, id LIMIT $28"
            )
        };
    }
    let sql = match sort {
        Sort::ReceivedDesc => ordered!("received_at", "timestamptz", "<", "DESC"),
        Sort::ReleasedDesc => ordered!("released_at", "timestamptz", "<", "DESC"),
        Sort::PaidDesc => ordered!("paid_on", "date", "<", "DESC"),
        Sort::DueAsc => ordered!("due_date", "date", ">", "ASC"),
        Sort::AmountDesc => ordered!("payable", "bigint", "<", "DESC"),
        Sort::VendorAsc => ordered!("lower(vendor_name)", "text", ">", "ASC"),
    };
    let rows = bind_filter!(sqlx::query(sql), f, states, open_ids)
        .bind(after.map(|p| p.id))
        .bind(after.and_then(|p| p.value.as_deref()))
        .bind(limit)
        .fetch_all(&mut **tx)
        .await?;
    rows.iter().map(|row| entry(row, sort, f.through)).collect()
}

fn entry(row: &PgRow, sort: Sort, through: DateTime<Utc>) -> anyhow::Result<Entry> {
    Ok(Entry {
        bill: bill(row)?,
        payable: row.get("payable"),
        position: Position {
            sort,
            value: row.get("cursor_value"),
            id: row.get("id"),
            through,
        },
    })
}

/// Only recorded releases with possible earlier steps need the evaluator to
/// check the primary partition. The general workflow-status window is separate.
pub async fn releases_with_prerequisites(
    tx: &mut Tx,
    f: &Filter,
    already_read: &[Uuid],
    builtin_has_prerequisites: bool,
) -> anyhow::Result<Vec<Entry>> {
    let rows = bind_filter!(
        sqlx::query(concat!(
            matching!(),
            "SELECT m.*,m.received_at::text AS cursor_value FROM matches m
             LEFT JOIN workflows w ON w.id=m.workflow_id
             WHERE m.released_at IS NOT NULL AND NOT m.id=ANY($26::uuid[])
             AND (coalesce(jsonb_array_length(w.definition->'steps')>1,$27) OR m.rule_set_version_id IS NOT NULL)"
        )),
        f,
        Some(&["open".to_owned()][..]),
        Option::<&[Uuid]>::None
    )
    .bind(already_read)
    .bind(builtin_has_prerequisites)
    .fetch_all(&mut **tx)
    .await?;
    rows.iter()
        .map(|row| entry(row, Sort::ReceivedDesc, f.through))
        .collect()
}

pub async fn release_context(
    tx: &mut Tx,
    ids: &[Uuid],
) -> anyhow::Result<Vec<(Uuid, Option<String>, Option<String>, bool)>> {
    Ok(sqlx::query_as("SELECT b.id,p.status,c.provider,coalesce(e.payload->>'card' IS NOT NULL,false)
        FROM bills b LEFT JOIN payments p ON p.bill_id=b.id AND p.status IN ('submitting','awaiting_bank_approval','pending','exported')
        LEFT JOIN bank_connections c ON c.id=p.connection_id
        LEFT JOIN LATERAL (SELECT payload FROM events WHERE entity_id=b.id AND kind IN ('bill.released','bill.auto_released') ORDER BY id DESC LIMIT 1) e ON true
        WHERE b.id=ANY($1) AND b.state='open' AND b.released_at IS NOT NULL")
        .bind(ids).fetch_all(&mut **tx).await?)
}

impl Position {
    pub fn valid(&self) -> bool {
        let Some(value) = self.value.as_ref() else {
            return matches!(
                self.sort,
                Sort::DueAsc | Sort::PaidDesc | Sort::ReleasedDesc
            );
        };
        match self.sort {
            Sort::ReceivedDesc | Sort::ReleasedDesc => {
                DateTime::parse_from_str(value, "%Y-%m-%d %H:%M:%S%.f%#z").is_ok()
            }
            Sort::PaidDesc | Sort::DueAsc => value.parse::<NaiveDate>().is_ok(),
            Sort::AmountDesc => value.parse::<i64>().is_ok(),
            Sort::VendorAsc => true,
        }
    }
}

pub async fn payment_statuses(tx: &mut Tx, ids: &[Uuid]) -> anyhow::Result<Vec<(Uuid, String)>> {
    Ok(
        sqlx::query_as("SELECT bill_id,status FROM payments WHERE bill_id=ANY($1)")
            .bind(ids)
            .fetch_all(&mut **tx)
            .await?,
    )
}
