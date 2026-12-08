//! Credit memos and their application history, scoped by the transaction's organization.
use crate::Tx;
use chrono::{DateTime, NaiveDate, Utc};
use payvy_domain::bills::credit_remaining;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Deserialize, Serialize)]
pub struct Application {
    pub id: Uuid,
    pub bill_id: Uuid,
    pub amount_cents: i64,
    pub applied_by: String,
    pub applied_at: DateTime<Utc>,
}

#[derive(Serialize, sqlx::FromRow)]
pub struct Credit {
    pub id: Uuid,
    pub vendor_id: Uuid,
    pub credit_number: String,
    pub credit_date: NaiveDate,
    pub amount_cents: i64,
    pub names_invoice_number: Option<String>,
    pub document_id: Option<Uuid>,
    pub memo: Option<String>,
    pub created_by: String,
    pub created_at: DateTime<Utc>,
    pub voided_by: Option<String>,
    pub voided_at: Option<DateTime<Utc>>,
    pub void_reason: Option<String>,
    #[sqlx(json)]
    pub applications: Vec<Application>,
}

impl Credit {
    pub fn applied(&self) -> i64 {
        self.applications.iter().map(|a| a.amount_cents).sum()
    }

    pub fn remaining(&self) -> i64 {
        credit_remaining(
            self.amount_cents,
            self.applications.iter().map(|a| a.amount_cents),
        )
    }
}

pub async fn read(
    tx: &mut Tx,
    id: Option<Uuid>,
    vendor: Option<Uuid>,
    owner: Option<&str>,
) -> anyhow::Result<Vec<Credit>> {
    Ok(sqlx::query_as(
        "SELECT c.*, COALESCE((
            SELECT jsonb_agg(jsonb_build_object('id',a.id,'bill_id',a.bill_id,'amount_cents',a.amount_cents,
                'applied_by',a.applied_by,'applied_at',a.applied_at) ORDER BY a.applied_at,a.id)
            FROM vendor_credit_applications a WHERE a.credit_id=c.id AND a.removed_at IS NULL
         ),'[]'::jsonb) AS applications
         FROM vendor_credits c JOIN vendors v ON v.id=c.vendor_id
         WHERE ($1::uuid IS NULL OR c.id=$1) AND ($2::uuid IS NULL OR c.vendor_id=$2)
           AND ($3::text IS NULL OR v.owner_actor=$3)
         ORDER BY c.credit_date DESC,c.created_at DESC,c.id",
    )
    .bind(id)
    .bind(vendor)
    .bind(owner)
    .fetch_all(&mut **tx)
    .await?)
}

pub async fn unapplied_total(tx: &mut Tx, vendor: Uuid) -> anyhow::Result<i64> {
    let amounts = sqlx::query_as::<_, (i64, i64)>(
        "SELECT c.amount_cents,coalesce(sum(a.amount_cents),0)::bigint FROM vendor_credits c
         LEFT JOIN vendor_credit_applications a ON a.credit_id=c.id AND a.removed_at IS NULL
         WHERE c.vendor_id=$1 AND c.voided_at IS NULL GROUP BY c.id",
    )
    .bind(vendor)
    .fetch_all(&mut **tx)
    .await?;
    amounts
        .into_iter()
        .try_fold(0i64, |total, (amount, applied)| {
            total
                .checked_add(credit_remaining(amount, [applied]))
                .ok_or_else(|| anyhow::anyhow!("vendor credit total exceeds the supported range"))
        })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewCredit {
    pub vendor_id: Uuid,
    pub credit_number: String,
    pub credit_date: NaiveDate,
    pub amount_cents: i64,
    pub names_invoice_number: Option<String>,
    pub document_id: Option<Uuid>,
    pub memo: Option<String>,
}

pub async fn insert(
    tx: &mut Tx,
    org: Uuid,
    credit: &NewCredit,
    key: &str,
    actor: &str,
    at: DateTime<Utc>,
) -> anyhow::Result<Uuid> {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO vendor_credits
         (id,org_id,vendor_id,credit_number,credit_key,credit_date,amount_cents,
          names_invoice_number,document_id,memo,created_by,created_at)
         VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12)",
    )
    .bind(id)
    .bind(org)
    .bind(credit.vendor_id)
    .bind(&credit.credit_number)
    .bind(key)
    .bind(credit.credit_date)
    .bind(credit.amount_cents)
    .bind(&credit.names_invoice_number)
    .bind(credit.document_id)
    .bind(&credit.memo)
    .bind(actor)
    .bind(at)
    .execute(&mut **tx)
    .await?;
    Ok(id)
}

pub async fn duplicate(
    tx: &mut Tx,
    vendor: Uuid,
    key: &str,
) -> anyhow::Result<Option<(Uuid, String)>> {
    Ok(sqlx::query_as(
        "SELECT id,credit_number FROM vendor_credits
         WHERE vendor_id=$1 AND credit_key=$2 AND voided_at IS NULL",
    )
    .bind(vendor)
    .bind(key)
    .fetch_optional(&mut **tx)
    .await?)
}

pub async fn apply(
    tx: &mut Tx,
    org: Uuid,
    credit: Uuid,
    bill: Uuid,
    amount: i64,
    actor: &str,
    at: DateTime<Utc>,
) -> anyhow::Result<Uuid> {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO vendor_credit_applications
         (id,org_id,credit_id,bill_id,amount_cents,applied_by,applied_at)
         VALUES ($1,$2,$3,$4,$5,$6,$7)",
    )
    .bind(id)
    .bind(org)
    .bind(credit)
    .bind(bill)
    .bind(amount)
    .bind(actor)
    .bind(at)
    .execute(&mut **tx)
    .await?;
    Ok(id)
}

pub async fn live_application_ids(tx: &mut Tx, bill: Uuid) -> anyhow::Result<Vec<Uuid>> {
    Ok(sqlx::query_scalar(
        "SELECT id FROM vendor_credit_applications WHERE bill_id=$1 AND removed_at IS NULL ORDER BY applied_at,id"
    ).bind(bill).fetch_all(&mut **tx).await?)
}

pub async fn remove(
    tx: &mut Tx,
    id: Uuid,
    actor: &str,
    at: DateTime<Utc>,
) -> anyhow::Result<Option<(Uuid, Uuid, i64, String)>> {
    Ok(sqlx::query_as(
        "UPDATE vendor_credit_applications a SET removed_at=$2,removed_by=$3
         FROM vendor_credits c WHERE a.id=$1 AND a.removed_at IS NULL AND c.id=a.credit_id
         RETURNING a.credit_id,a.bill_id,a.amount_cents,c.credit_number",
    )
    .bind(id)
    .bind(at)
    .bind(actor)
    .fetch_optional(&mut **tx)
    .await?)
}

pub async fn void(
    tx: &mut Tx,
    id: Uuid,
    reason: &str,
    actor: &str,
    at: DateTime<Utc>,
) -> anyhow::Result<()> {
    sqlx::query("UPDATE vendor_credits SET voided_at=$2, voided_by=$3, void_reason=$4 WHERE id=$1")
        .bind(id)
        .bind(at)
        .bind(actor)
        .bind(reason)
        .execute(&mut **tx)
        .await?;
    Ok(())
}
