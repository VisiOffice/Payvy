//! Credit memos and their application history, scoped by the transaction's organization.
use crate::Tx;
use chrono::{DateTime, NaiveDate, Utc};
use payvy_domain::bills::credit_remaining;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Deserialize, Serialize, sqlx::FromRow)]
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
    pub currency: String,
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

/// Every memo entered from one of these documents, including mixed files and voided memos.
#[derive(Serialize, sqlx::FromRow)]
pub struct DocumentCredit {
    pub document_id: Uuid,
    pub id: Uuid,
    pub vendor_id: Uuid,
    pub credit_number: String,
    pub voided_at: Option<DateTime<Utc>>,
}

pub async fn for_documents(tx: &mut Tx, ids: &[Uuid]) -> anyhow::Result<Vec<DocumentCredit>> {
    Ok(sqlx::query_as(
        "SELECT document_id, id, vendor_id, credit_number, voided_at FROM vendor_credits
         WHERE document_id = ANY($1) ORDER BY document_id, created_at, id",
    )
    .bind(ids)
    .fetch_all(&mut **tx)
    .await?)
}

pub async fn file_document(tx: &mut Tx, document: Uuid, credit: Uuid) -> anyhow::Result<()> {
    sqlx::query("UPDATE documents SET status = 'filed', credit_id = $2 WHERE id = $1")
        .bind(document)
        .bind(credit)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// A mixed file may since have been filed with its invoice. Only undo this memo's filing.
pub async fn unfile_document(tx: &mut Tx, document: Uuid, credit: Uuid) -> anyhow::Result<bool> {
    Ok(sqlx::query(
        "UPDATE documents SET status = 'inbox', credit_id = NULL WHERE id = $1 AND credit_id = $2",
    )
    .bind(document)
    .bind(credit)
    .execute(&mut **tx)
    .await?
    .rows_affected()
        == 1)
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

#[derive(Serialize, sqlx::FromRow)]
pub struct AvailableCredit {
    pub credit_id: Uuid,
    pub credit_number: String,
    pub currency: String,
    pub names_invoice_number: Option<String>,
    pub remaining_cents: i64,
}

macro_rules! available_credits {
    () => {
        "SELECT c.vendor_id,c.id AS credit_id,c.credit_number,c.currency,c.names_invoice_number,
                c.amount_cents-coalesce(sum(a.amount_cents),0)::bigint AS remaining_cents
         FROM vendor_credits c
         LEFT JOIN vendor_credit_applications a ON a.credit_id=c.id AND a.removed_at IS NULL
         WHERE c.vendor_id=ANY($1) AND c.voided_at IS NULL
         GROUP BY c.id HAVING c.amount_cents > coalesce(sum(a.amount_cents),0)"
    };
}

pub async fn available(tx: &mut Tx, vendor: Uuid) -> anyhow::Result<Vec<AvailableCredit>> {
    Ok(sqlx::query_as(concat!(
        available_credits!(),
        " ORDER BY c.credit_date,c.id"
    ))
    .bind([vendor])
    .fetch_all(&mut **tx)
    .await?)
}

pub async fn vendors_with_credit(
    tx: &mut Tx,
    vendors: &[Uuid],
) -> anyhow::Result<std::collections::HashSet<Uuid>> {
    Ok(sqlx::query_scalar(concat!(
        "SELECT DISTINCT vendor_id FROM (",
        available_credits!(),
        ") balances"
    ))
    .bind(vendors)
    .fetch_all(&mut **tx)
    .await?
    .into_iter()
    .collect())
}

pub fn total(credits: &[AvailableCredit]) -> anyhow::Result<i64> {
    credits.iter().try_fold(0i64, |sum, c| {
        sum.checked_add(c.remaining_cents)
            .ok_or_else(|| anyhow::anyhow!("vendor credit total exceeds the supported range"))
    })
}

pub async fn unapplied_total(tx: &mut Tx, vendor: Uuid) -> anyhow::Result<i64> {
    total(&available(tx, vendor).await?)
}

#[derive(Deserialize, Serialize, sqlx::FromRow)]
pub struct AppliedCredit {
    pub credit_id: Uuid,
    pub credit_number: String,
    pub amount_cents: i64,
}

macro_rules! applied_to_bill_sql {
    () => {
        "SELECT c.id AS credit_id,c.credit_number,a.amount_cents
        FROM vendor_credit_applications a JOIN vendor_credits c ON c.id=a.credit_id
        WHERE a.bill_id=$1 AND a.removed_at IS NULL ORDER BY a.applied_at,a.id"
    };
}

pub async fn applied_to_bill(tx: &mut Tx, bill: Uuid) -> anyhow::Result<Vec<AppliedCredit>> {
    Ok(sqlx::query_as(applied_to_bill_sql!())
        .bind(bill)
        .fetch_all(&mut **tx)
        .await?)
}

#[derive(sqlx::FromRow)]
pub struct PaidApplications {
    pub settlement: i64,
    pub paid_on: NaiveDate,
    #[sqlx(json)]
    pub credits: Vec<AppliedCredit>,
}

/// Take the payment date, settlement identity and memo lines from one database
/// snapshot so a return and repayment cannot mix facts from two payments.
pub async fn paid_applications(
    tx: &mut Tx,
    bill: Uuid,
) -> anyhow::Result<Option<PaidApplications>> {
    Ok(sqlx::query_as(concat!(
        "SELECT paid.id AS settlement, b.paid_on,
                (SELECT coalesce(jsonb_agg(m),'[]') FROM (", applied_to_bill_sql!(), ") m) AS credits
         FROM bills b CROSS JOIN LATERAL (
             SELECT id FROM events WHERE entity_id=b.id AND kind='bill.paid' ORDER BY id DESC LIMIT 1
         ) paid WHERE b.id=$1 AND b.state='paid'"
    )).bind(bill).fetch_optional(&mut **tx).await?)
}

fn default_usd() -> String {
    "USD".into()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewCredit {
    pub vendor_id: Uuid,
    pub credit_number: String,
    pub credit_date: NaiveDate,
    pub amount_cents: i64,
    #[serde(default = "default_usd")]
    pub currency: String,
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
         (id,org_id,vendor_id,credit_number,credit_key,credit_date,amount_cents,currency,
          names_invoice_number,document_id,memo,created_by,created_at)
         VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13)",
    )
    .bind(id)
    .bind(org)
    .bind(credit.vendor_id)
    .bind(&credit.credit_number)
    .bind(key)
    .bind(credit.credit_date)
    .bind(credit.amount_cents)
    .bind(&credit.currency)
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

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Apply {
    pub credit_id: Uuid,
    pub bill_id: Uuid,
    pub amount_cents: i64,
    pub request_id: Option<Uuid>,
}

#[derive(sqlx::FromRow)]
pub struct RequestedApplication {
    pub credit_id: Uuid,
    pub removed: bool,
    #[sqlx(flatten)]
    pub application: Application,
}

pub async fn requested_application(
    tx: &mut Tx,
    request_id: Uuid,
) -> anyhow::Result<Option<RequestedApplication>> {
    Ok(sqlx::query_as(
        "SELECT credit_id, removed_at IS NOT NULL AS removed, id, bill_id, amount_cents,
                applied_by, applied_at FROM vendor_credit_applications WHERE request_id=$1",
    )
    .bind(request_id)
    .fetch_optional(&mut **tx)
    .await?)
}

pub async fn apply(
    tx: &mut Tx,
    org: Uuid,
    input: &Apply,
    actor: &str,
    at: DateTime<Utc>,
) -> anyhow::Result<Application> {
    Ok(sqlx::query_as(
        "INSERT INTO vendor_credit_applications
         (id,org_id,credit_id,bill_id,amount_cents,applied_by,applied_at,request_id)
         VALUES ($1,$2,$3,$4,$5,$6,$7,$8)
         RETURNING id,bill_id,amount_cents,applied_by,applied_at",
    )
    .bind(Uuid::new_v4())
    .bind(org)
    .bind(input.credit_id)
    .bind(input.bill_id)
    .bind(input.amount_cents)
    .bind(actor)
    .bind(at)
    .bind(input.request_id)
    .fetch_one(&mut **tx)
    .await?)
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
