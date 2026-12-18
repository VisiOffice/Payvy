//! Ledger connection, reference cache, and the per-item post log.
//! Tokens stay sealed bytes. Callers do not put them in events.

use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::Row;
use uuid::Uuid;

use crate::Tx;

#[derive(Clone)]
pub struct LedgerConnection {
    pub id: Uuid,
    /// Where the ledger lives (a VisiBooks base URL). Null for providers
    /// that don't take one; a VisiBooks connection can't post without it.
    pub origin: Option<String>,
    pub provider: String,
    pub environment: String,
    pub account_id: String,
    pub entity_name: Option<String>,
    pub subsidiary_id: Option<String>,
    pub subsidiary_name: Option<String>,
    pub currency: String,
    pub status: String,
    pub auth_kind: String,
    pub token_sealed: Vec<u8>,
    pub post_when: String,
    pub ap_account_id: Option<String>,
    pub defaults: Value,
    pub bank_account_map: Value,
    pub created_at: DateTime<Utc>,
    pub created_by: String,
    /// When `ledger.sync` last read the whole catalog. None: never.
    pub catalog_synced_at: Option<DateTime<Utc>>,
    pub oauth_client_id: Option<String>,
    /// Server-advertised features for `open_http` connections (`GET /v1/capabilities`).
    pub remote_capabilities: Option<Value>,
}

impl std::fmt::Debug for LedgerConnection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LedgerConnection")
            .field("id", &self.id)
            .field("origin", &self.origin)
            .field("provider", &self.provider)
            .field("environment", &self.environment)
            .field("account_id", &self.account_id)
            .field("entity_name", &self.entity_name)
            .field("subsidiary_id", &self.subsidiary_id)
            .field("subsidiary_name", &self.subsidiary_name)
            .field("currency", &self.currency)
            .field("status", &self.status)
            .field("auth_kind", &self.auth_kind)
            .field("token_sealed", &"[sealed]")
            .field("post_when", &self.post_when)
            .field("ap_account_id", &self.ap_account_id)
            .field("defaults", &self.defaults)
            .field("bank_account_map", &self.bank_account_map)
            .field("created_at", &self.created_at)
            .field("created_by", &self.created_by)
            .field("catalog_synced_at", &self.catalog_synced_at)
            .field("oauth_client_id", &self.oauth_client_id)
            .field("remote_capabilities", &self.remote_capabilities)
            .finish()
    }
}

pub struct NewLedgerConnection<'a> {
    pub id: Uuid,
    pub origin: Option<&'a str>,
    pub provider: &'a str,
    pub environment: &'a str,
    pub account_id: &'a str,
    pub entity_name: Option<&'a str>,
    pub subsidiary_id: Option<&'a str>,
    pub subsidiary_name: Option<&'a str>,
    pub currency: &'a str,
    pub status: &'a str,
    pub auth_kind: &'a str,
    pub token_sealed: &'a [u8],
    pub post_when: &'a str,
    pub ap_account_id: Option<&'a str>,
    pub defaults: &'a Value,
    pub bank_account_map: &'a Value,
    pub created_at: DateTime<Utc>,
    pub created_by: &'a str,
}

fn connection(row: &sqlx::postgres::PgRow) -> LedgerConnection {
    LedgerConnection {
        id: row.get("id"),
        origin: row.get("origin"),
        provider: row.get("provider"),
        environment: row.get("environment"),
        account_id: row.get("account_id"),
        entity_name: row.get("entity_name"),
        subsidiary_id: row.get("subsidiary_id"),
        subsidiary_name: row.get("subsidiary_name"),
        currency: row.get("currency"),
        status: row.get("status"),
        auth_kind: row.get("auth_kind"),
        token_sealed: row.get("token_sealed"),
        post_when: row.get("post_when"),
        ap_account_id: row.get("ap_account_id"),
        defaults: row.get("defaults"),
        bank_account_map: row.get("bank_account_map"),
        created_at: row.get("created_at"),
        created_by: row.get("created_by"),
        catalog_synced_at: row.get("catalog_synced_at"),
        oauth_client_id: row.get("oauth_client_id"),
        remote_capabilities: row.get("remote_capabilities"),
    }
}

macro_rules! connection_cols {
    () => {
"id, origin, provider, environment, account_id, entity_name, subsidiary_id, subsidiary_name, currency, status, auth_kind, token_sealed, post_when, ap_account_id, defaults, bank_account_map, created_at, created_by, catalog_synced_at, oauth_client_id, remote_capabilities"
    };
}

pub async fn insert_ledger_connection(
    tx: &mut Tx,
    org_id: Uuid,
    new: &NewLedgerConnection<'_>,
) -> anyhow::Result<LedgerConnection> {
    let row = sqlx::query(concat!(
        "INSERT INTO ledger_connections (id, org_id, origin, provider, environment, account_id, entity_name, subsidiary_id,
            subsidiary_name, currency, status, auth_kind, token_sealed, post_when, ap_account_id,
            defaults, bank_account_map, created_at, created_by)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18, $19)
         RETURNING ",
        connection_cols!()
    ))
        .bind(new.id)
        .bind(org_id)
        .bind(new.origin)
        .bind(new.provider)
        .bind(new.environment)
        .bind(new.account_id)
        .bind(new.entity_name)
        .bind(new.subsidiary_id)
        .bind(new.subsidiary_name)
        .bind(new.currency)
        .bind(new.status)
        .bind(new.auth_kind)
        .bind(new.token_sealed)
        .bind(new.post_when)
        .bind(new.ap_account_id)
        .bind(new.defaults)
        .bind(new.bank_account_map)
        .bind(new.created_at)
        .bind(new.created_by)
        .fetch_one(&mut **tx)
        .await?;
    Ok(connection(&row))
}

/// The company's one active connection, locked for the rest of the transaction.
///
/// The lock is held across the ledger call. That serializes every ledger
/// action in the company, and it is what stops two first posts of the same
/// bill from both reaching the books. Acceptable until a real adapter exists.
/// The active connection without locking its row: reads that precede a
/// network call (the worker's posts) must hold no locks across it.
pub async fn ledger_connection_read(tx: &mut Tx) -> anyhow::Result<Option<LedgerConnection>> {
    let row = sqlx::query(concat!(
        "SELECT ",
        connection_cols!(),
        " FROM ledger_connections WHERE status = 'active'"
    ))
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.as_ref().map(connection))
}

pub async fn ledger_connection_by_id(
    tx: &mut Tx,
    id: Uuid,
) -> anyhow::Result<Option<LedgerConnection>> {
    let row = sqlx::query(concat!(
        "SELECT ",
        connection_cols!(),
        " FROM ledger_connections WHERE id=$1"
    ))
    .bind(id)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.as_ref().map(connection))
}

/// The live connection (active or awaiting re-auth) without locking its row.
pub async fn live_ledger_connection_read(tx: &mut Tx) -> anyhow::Result<Option<LedgerConnection>> {
    let row = sqlx::query(concat!(
        "SELECT ",
        connection_cols!(),
        " FROM ledger_connections WHERE status IN ('active', 'needs_auth')"
    ))
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.as_ref().map(connection))
}

/// The live connection (active or awaiting re-auth), locked for update.
pub async fn live_ledger_connection(tx: &mut Tx) -> anyhow::Result<Option<LedgerConnection>> {
    let row = sqlx::query(concat!(
        "SELECT ",
        connection_cols!(),
        " FROM ledger_connections WHERE status IN ('active', 'needs_auth') FOR UPDATE"
    ))
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.as_ref().map(connection))
}

pub async fn active_ledger_connection(tx: &mut Tx) -> anyhow::Result<Option<LedgerConnection>> {
    let row = sqlx::query(concat!(
        "SELECT ",
        connection_cols!(),
        " FROM ledger_connections WHERE status = 'active' FOR UPDATE"
    ))
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.as_ref().map(connection))
}

/// An Admin's settings change on the active connection: where it lives,
/// what it posts as, when it posts, and how banks and defaults map. A new
/// sealed token replaces the old when one is given; the row (and so its
/// links) is the same connection.
#[allow(clippy::too_many_arguments)]
pub async fn update_ledger_connection(
    tx: &mut Tx,
    id: Uuid,
    origin: Option<&str>,
    account_id: &str,
    post_when: &str,
    ap_account_id: Option<&str>,
    defaults: &Value,
    bank_account_map: &Value,
    token_sealed: Option<&[u8]>,
) -> anyhow::Result<()> {
    // The entity is also the books' subsidiary: posting refuses without one.
    // Supplying a fresh sealed token restores an active connection from needs_auth.
    sqlx::query(
        "UPDATE ledger_connections
         SET origin = $2, account_id = $3, subsidiary_id = $3, post_when = $4, ap_account_id = $5,
             defaults = $6, bank_account_map = $7, token_sealed = COALESCE($8, token_sealed),
             status = CASE WHEN $8 IS NOT NULL THEN 'active' ELSE status END
         WHERE id = $1",
    )
    .bind(id)
    .bind(origin)
    .bind(account_id)
    .bind(post_when)
    .bind(ap_account_id)
    .bind(defaults)
    .bind(bank_account_map)
    .bind(token_sealed)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Mark an active connection as needing fresh credentials (e.g. expired or
/// revoked token). Its links stay intact so re-authenticating resumes posting.
pub async fn set_ledger_connection_needs_auth(tx: &mut Tx, id: Uuid) -> anyhow::Result<bool> {
    let done = sqlx::query(
        "UPDATE ledger_connections SET status = 'needs_auth' WHERE id = $1 AND status = 'active'",
    )
    .bind(id)
    .execute(&mut **tx)
    .await?;
    Ok(done.rows_affected() == 1)
}

/// Retire a connection so a different one can be the active one. Its
/// links stay with it; a new connection starts with none.
pub async fn disable_ledger_connection(tx: &mut Tx, id: Uuid) -> anyhow::Result<()> {
    sqlx::query("UPDATE ledger_connections SET status = 'disabled' WHERE id = $1")
        .bind(id)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

pub async fn set_ledger_bank_map(tx: &mut Tx, id: Uuid, map: &Value) -> anyhow::Result<()> {
    sqlx::query("UPDATE ledger_connections SET bank_account_map = $2 WHERE id = $1")
        .bind(id)
        .bind(map)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

#[derive(Debug, Clone)]
pub struct LedgerRecord {
    pub id: Uuid,
    pub connection_id: Uuid,
    pub kind: String,
    pub external_id: String,
    pub name: String,
    pub parent_external_id: Option<String>,
    pub inactive: bool,
    pub detail: Value,
}

pub struct NewLedgerRecord<'a> {
    pub connection_id: Uuid,
    pub kind: &'a str,
    pub external_id: &'a str,
    pub name: &'a str,
    pub parent_external_id: Option<&'a str>,
    pub inactive: bool,
    pub detail: &'a Value,
}

pub async fn insert_ledger_record(
    tx: &mut Tx,
    org_id: Uuid,
    new: &NewLedgerRecord<'_>,
) -> anyhow::Result<LedgerRecord> {
    let id = Uuid::new_v4();
    let row = sqlx::query(
        "INSERT INTO ledger_records (id, org_id, connection_id, kind, external_id, name, parent_external_id, inactive, detail)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
         RETURNING id, connection_id, kind, external_id, name, parent_external_id, inactive, detail",
    )
    .bind(id)
    .bind(org_id)
    .bind(new.connection_id)
    .bind(new.kind)
    .bind(new.external_id)
    .bind(new.name)
    .bind(new.parent_external_id)
    .bind(new.inactive)
    .bind(new.detail)
    .fetch_one(&mut **tx)
    .await?;
    Ok(record(&row))
}

pub async fn ledger_records(tx: &mut Tx, connection_id: Uuid) -> anyhow::Result<Vec<LedgerRecord>> {
    let rows = sqlx::query(
        "SELECT id, connection_id, kind, external_id, name, parent_external_id, inactive, detail
         FROM ledger_records WHERE connection_id = $1 ORDER BY kind, external_id",
    )
    .bind(connection_id)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.iter().map(record).collect())
}

/// Makes the cache's rows of one kind match what the ledger just returned:
/// new rows are added, known ones take the new name and detail, and rows
/// the ledger no longer lists are marked inactive (links may still name
/// them, so nothing is deleted). Returns (added, updated, retired).
pub async fn sync_ledger_records(
    tx: &mut Tx,
    org_id: Uuid,
    connection_id: Uuid,
    kind: &str,
    rows: &[NewLedgerRecord<'_>],
) -> anyhow::Result<(u64, u64, u64)> {
    let mut added = 0;
    let mut updated = 0;
    let mut seen: Vec<String> = Vec::with_capacity(rows.len());
    for new in rows {
        let changed: Option<bool> = sqlx::query_scalar(
            "INSERT INTO ledger_records (id, org_id, connection_id, kind, external_id, name, parent_external_id, inactive, detail)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
             ON CONFLICT (connection_id, kind, external_id) DO UPDATE SET
                name = EXCLUDED.name,
                parent_external_id = EXCLUDED.parent_external_id,
                inactive = EXCLUDED.inactive,
                detail = EXCLUDED.detail
             WHERE (ledger_records.name, ledger_records.parent_external_id, ledger_records.inactive, ledger_records.detail)
                IS DISTINCT FROM (EXCLUDED.name, EXCLUDED.parent_external_id, EXCLUDED.inactive, EXCLUDED.detail)
             RETURNING (xmax = 0)",
        )
        .bind(Uuid::new_v4())
        .bind(org_id)
        .bind(connection_id)
        .bind(kind)
        .bind(new.external_id)
        .bind(new.name)
        .bind(new.parent_external_id)
        .bind(new.inactive)
        .bind(new.detail)
        .fetch_optional(&mut **tx)
        .await?;
        match changed {
            Some(true) => added += 1,
            Some(false) => updated += 1,
            None => {}
        }
        seen.push(new.external_id.to_owned());
    }
    let retired = sqlx::query(
        "UPDATE ledger_records SET inactive = true
         WHERE connection_id = $1 AND kind = $2 AND NOT inactive AND NOT (external_id = ANY($3))",
    )
    .bind(connection_id)
    .bind(kind)
    .bind(&seen)
    .execute(&mut **tx)
    .await?
    .rows_affected();
    Ok((added, updated, retired))
}

pub async fn set_catalog_synced(
    tx: &mut Tx,
    id: Uuid,
    at: DateTime<Utc>,
    entity_name: Option<&str>,
    currency: Option<&str>,
    remote_capabilities: Option<&Value>,
) -> anyhow::Result<()> {
    sqlx::query(
        "UPDATE ledger_connections
         SET catalog_synced_at = $2,
             entity_name = COALESCE($3, entity_name),
             currency = COALESCE($4, currency),
             remote_capabilities = COALESCE($5, remote_capabilities)
         WHERE id = $1",
    )
    .bind(id)
    .bind(at)
    .bind(entity_name)
    .bind(currency)
    .bind(remote_capabilities)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// How many of a vendor's bills are posted (or were, and are now void) on
/// this connection: their ledger copies name the vendor's linked contact.
pub async fn vendor_posted_bills(
    tx: &mut Tx,
    connection_id: Uuid,
    vendor_id: Uuid,
) -> anyhow::Result<i64> {
    Ok(sqlx::query_scalar(
        "SELECT count(*) FROM ledger_links l JOIN bills b ON b.id = l.payvy_id
         WHERE l.connection_id = $1 AND l.entity = 'bill' AND l.status IN ('posted', 'voided')
           AND b.vendor_id = $2",
    )
    .bind(connection_id)
    .bind(vendor_id)
    .fetch_one(&mut **tx)
    .await?)
}

fn record(row: &sqlx::postgres::PgRow) -> LedgerRecord {
    LedgerRecord {
        id: row.get("id"),
        connection_id: row.get("connection_id"),
        kind: row.get("kind"),
        external_id: row.get("external_id"),
        name: row.get("name"),
        parent_external_id: row.get("parent_external_id"),
        inactive: row.get("inactive"),
        detail: row.get("detail"),
    }
}

#[derive(Debug, Clone)]
pub struct LedgerLink {
    pub id: Uuid,
    pub connection_id: Uuid,
    pub entity: String,
    pub payvy_id: Uuid,
    pub external_id: Option<String>,
    pub external_key: String,
    pub status: String,
    pub error_code: Option<String>,
    pub error_detail: Option<String>,
    pub request_hash: Option<String>,
    pub posted_at: Option<DateTime<Utc>>,
    /// The bank reference last sent to the ledger for this payment.
    pub bank_reference: Option<String>,
}

pub struct PutLedgerLink<'a> {
    pub connection_id: Uuid,
    pub entity: &'a str,
    pub payvy_id: Uuid,
    pub external_id: Option<&'a str>,
    pub external_key: &'a str,
    pub status: &'a str,
    pub error_code: Option<&'a str>,
    pub error_detail: Option<&'a str>,
    pub request_hash: Option<&'a str>,
    pub posted_at: Option<DateTime<Utc>>,
}

macro_rules! link_cols {
    () => {
        "id, connection_id, entity, payvy_id, external_id, external_key, status, error_code, error_detail, request_hash, posted_at, bank_reference"
    };
}

fn link(row: &sqlx::postgres::PgRow) -> LedgerLink {
    LedgerLink {
        id: row.get("id"),
        connection_id: row.get("connection_id"),
        entity: row.get("entity"),
        payvy_id: row.get("payvy_id"),
        external_id: row.get("external_id"),
        external_key: row.get("external_key"),
        status: row.get("status"),
        error_code: row.get("error_code"),
        error_detail: row.get("error_detail"),
        request_hash: row.get("request_hash"),
        posted_at: row.get("posted_at"),
        bank_reference: row.get("bank_reference"),
    }
}

/// The link as it stands, without locking it (worker reads that must
/// not hold locks across a network call).
pub async fn ledger_link_read(
    tx: &mut Tx,
    connection_id: Uuid,
    entity: &str,
    payvy_id: Uuid,
) -> anyhow::Result<Option<LedgerLink>> {
    let row = sqlx::query(concat!(
        "SELECT ",
        link_cols!(),
        " FROM ledger_links WHERE connection_id = $1 AND entity = $2 AND payvy_id = $3"
    ))
    .bind(connection_id)
    .bind(entity)
    .bind(payvy_id)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.as_ref().map(link))
}

/// Locks the link when it exists.
pub async fn ledger_link(
    tx: &mut Tx,
    connection_id: Uuid,
    entity: &str,
    payvy_id: Uuid,
) -> anyhow::Result<Option<LedgerLink>> {
    let row = sqlx::query(concat!(
        "SELECT ",
        link_cols!(),
        " FROM ledger_links WHERE connection_id = $1 AND entity = $2 AND payvy_id = $3 FOR UPDATE"
    ))
    .bind(connection_id)
    .bind(entity)
    .bind(payvy_id)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.as_ref().map(link))
}

/// Inserts or replaces the post result. A null external id, hash, or posted_at
/// keeps the value already stored, so an error write does not wipe a ledger id.
pub async fn put_ledger_link(
    tx: &mut Tx,
    org_id: Uuid,
    new: &PutLedgerLink<'_>,
) -> anyhow::Result<LedgerLink> {
    let row = sqlx::query(concat!(
        "INSERT INTO ledger_links (id, org_id, connection_id, entity, payvy_id, external_id, external_key,
            status, error_code, error_detail, request_hash, posted_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)
         ON CONFLICT (org_id, connection_id, entity, payvy_id) DO UPDATE SET
            external_id = coalesce(EXCLUDED.external_id, ledger_links.external_id),
            external_key = EXCLUDED.external_key,
            status = EXCLUDED.status,
            error_code = EXCLUDED.error_code,
            error_detail = EXCLUDED.error_detail,
            request_hash = coalesce(EXCLUDED.request_hash, ledger_links.request_hash),
            posted_at = coalesce(EXCLUDED.posted_at, ledger_links.posted_at)
         RETURNING ",
        link_cols!()
    ))
        .bind(Uuid::new_v4())
        .bind(org_id)
        .bind(new.connection_id)
        .bind(new.entity)
        .bind(new.payvy_id)
        .bind(new.external_id)
        .bind(new.external_key)
        .bind(new.status)
        .bind(new.error_code)
        .bind(new.error_detail)
        .bind(new.request_hash)
        .bind(new.posted_at)
        .fetch_one(&mut **tx)
        .await?;
    Ok(link(&row))
}

/// Records a refusal on a link that stays in its current status.
pub async fn note_ledger_link_error(
    tx: &mut Tx,
    connection_id: Uuid,
    entity: &str,
    payvy_id: Uuid,
    error_code: &str,
    error_detail: &str,
) -> anyhow::Result<()> {
    let done = sqlx::query(
        "UPDATE ledger_links SET error_code = $4, error_detail = $5
         WHERE connection_id = $1 AND entity = $2 AND payvy_id = $3",
    )
    .bind(connection_id)
    .bind(entity)
    .bind(payvy_id)
    .bind(error_code)
    .bind(error_detail)
    .execute(&mut **tx)
    .await?;
    anyhow::ensure!(
        done.rows_affected() == 1,
        "ledger link to annotate was not there"
    );
    Ok(())
}

pub async fn mark_ledger_link_voided(
    tx: &mut Tx,
    connection_id: Uuid,
    entity: &str,
    payvy_id: Uuid,
) -> anyhow::Result<()> {
    let done = sqlx::query(
        "UPDATE ledger_links SET status = 'voided', error_code = NULL, error_detail = NULL
         WHERE connection_id = $1 AND entity = $2 AND payvy_id = $3",
    )
    .bind(connection_id)
    .bind(entity)
    .bind(payvy_id)
    .execute(&mut **tx)
    .await?;
    anyhow::ensure!(
        done.rows_affected() == 1,
        "ledger link to void was not there"
    );
    Ok(())
}

// ── Queued posting jobs ──────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct LedgerJob {
    pub id: Uuid,
    pub kind: String,
    pub bill_id: Option<Uuid>,
    pub payment_id: Option<Uuid>,
    pub payload: Value,
    pub attempts: i32,
}

/// Queue a job unless an identical live one already stands. Inserted in
/// the caller's transaction: the job exists exactly when the fact that
/// caused it committed. When `paused_reason` is `Some`, the job is stored
/// paused (for example while the ledger awaits re-authentication) and will
/// run as soon as the connection is restored.
pub async fn enqueue_ledger_job(
    tx: &mut Tx,
    org: Uuid,
    kind: &str,
    bill_id: Option<Uuid>,
    payment_id: Option<Uuid>,
    payload: &Value,
    now: DateTime<Utc>,
) -> anyhow::Result<()> {
    enqueue_ledger_job_with_pause(tx, org, kind, bill_id, payment_id, payload, now, None).await
}

#[allow(clippy::too_many_arguments)]
pub async fn enqueue_ledger_job_with_pause(
    tx: &mut Tx,
    org: Uuid,
    kind: &str,
    bill_id: Option<Uuid>,
    payment_id: Option<Uuid>,
    payload: &Value,
    now: DateTime<Utc>,
    paused_reason: Option<&str>,
) -> anyhow::Result<()> {
    let status = if paused_reason.is_some() {
        "paused"
    } else {
        "pending"
    };
    sqlx::query(
        "INSERT INTO ledger_jobs (id, org_id, kind, bill_id, payment_id, payload, status, paused_reason, next_attempt_at, created_at, updated_at) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $9, $9) ON CONFLICT DO NOTHING",
    )
    .bind(Uuid::new_v4())
    .bind(org)
    .bind(kind)
    .bind(bill_id)
    .bind(payment_id)
    .bind(payload)
    .bind(status)
    .bind(paused_reason)
    .bind(now)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Only ledger operations take this lock. A bank return can always commit while
/// a post is in flight, and its queued reversal will see the resulting receipt.
pub async fn lock_ledger_postings(tx: &mut Tx, bill: Uuid) -> anyhow::Result<()> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("ledger-postings:{bill}"))
        .execute(&mut **tx)
        .await?;
    Ok(())
}

#[derive(sqlx::FromRow)]
pub struct CreditSettlement {
    pub event_id: i64,
    pub payment_id: Uuid,
    pub amount_cents: i64,
}

/// A new paid event distinguishes settlements even on the same day.
pub async fn credit_settlement(
    tx: &mut Tx,
    bill: Uuid,
) -> anyhow::Result<Option<CreditSettlement>> {
    Ok(sqlx::query_as(
        "SELECT id AS event_id, (payload->>'amount_cents')::bigint AS amount_cents,
                coalesce((payload->>'payment_id')::uuid, (payload->>'ledger_payment_id')::uuid, entity_id) AS payment_id
         FROM (SELECT id, payload, entity_id FROM events WHERE entity_id=$1 AND kind='bill.paid'
               ORDER BY id DESC LIMIT 1) paid WHERE (payload->>'credited_cents')::bigint > 0"
    ).bind(bill).fetch_optional(&mut **tx).await?)
}

/// Include the active books in case a post is still in flight, and the
/// original books if the company replaced a connection after posting.
pub async fn credit_return_connections(
    tx: &mut Tx,
    bill: Uuid,
    key: &str,
) -> anyhow::Result<Vec<Uuid>> {
    Ok(sqlx::query_scalar(
        "SELECT c.id FROM ledger_connections c LEFT JOIN ledger_links l
           ON l.connection_id=c.id AND l.entity='credit_adjustment' AND l.payvy_id=$1
         WHERE (c.status='active' AND l.error_code IS DISTINCT FROM 'not_supported')
            OR (l.status='posted' AND l.external_key=$2) ORDER BY c.id",
    )
    .bind(bill)
    .bind(key)
    .fetch_all(&mut **tx)
    .await?)
}

pub async fn original_bill_post_date(
    tx: &mut Tx,
    connection: Uuid,
    bill: Uuid,
) -> anyhow::Result<Option<Option<chrono::NaiveDate>>> {
    Ok(sqlx::query_scalar(
        "SELECT (payload->>'post_date')::date FROM events WHERE entity_id=$1
         AND kind='ledger.bill_posted' AND payload->>'ledger_connection_id'=$2
         AND payload->>'replay'='false' ORDER BY id LIMIT 1",
    )
    .bind(bill)
    .bind(connection.to_string())
    .fetch_optional(&mut **tx)
    .await?)
}

/// Claim due jobs for processing: they leave as `sending` in this
/// transaction, so two workers never take the same job.
pub async fn claim_ledger_jobs(
    tx: &mut Tx,
    now: DateTime<Utc>,
    limit: i64,
) -> anyhow::Result<Vec<LedgerJob>> {
    let rows = sqlx::query(
        "SELECT id, kind, bill_id, payment_id, payload, attempts FROM ledger_jobs \
         WHERE (status IN ('pending', 'failed') AND next_attempt_at <= $1) \
            OR (status = 'sending' AND lease_until < $1) \
         ORDER BY created_at LIMIT $2 FOR UPDATE SKIP LOCKED",
    )
    .bind(now)
    .bind(limit)
    .fetch_all(&mut **tx)
    .await?;
    let mut out = Vec::new();
    for r in &rows {
        let id: Uuid = r.get("id");
        sqlx::query("UPDATE ledger_jobs SET status = 'sending', attempts = attempts + 1, lease_until = $2 + interval '2 minutes', updated_at = $2 WHERE id = $1")
            .bind(id)
            .bind(now)
            .execute(&mut **tx)
            .await?;
        out.push(LedgerJob {
            id,
            kind: r.get("kind"),
            bill_id: r.get("bill_id"),
            payment_id: r.get("payment_id"),
            payload: r.get("payload"),
            attempts: r.get::<i32, _>("attempts") + 1,
        });
    }
    Ok(out)
}

pub async fn finish_ledger_job(tx: &mut Tx, id: Uuid, now: DateTime<Utc>) -> anyhow::Result<()> {
    sqlx::query(
        "UPDATE ledger_jobs SET status = 'done', last_error = NULL, updated_at = $2 WHERE id = $1",
    )
    .bind(id)
    .bind(now)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// A failed attempt waits with backoff (attempts squared minutes, capped
/// at an hour) and keeps its error where a person can see it. A permanent
/// refusal stops after 8 attempts: the job is dead, and the by-hand
/// commands remain the retry path. A transient failure (the ledger is
/// unreachable, a call timed out) never counts toward that cap: an
/// outage longer than the retry window must not kill a job that would
/// have posted fine once the ledger is back.
pub async fn fail_ledger_job(
    tx: &mut Tx,
    id: Uuid,
    error: &str,
    now: DateTime<Utc>,
    transient: bool,
) -> anyhow::Result<()> {
    let attempts: i32 = sqlx::query("SELECT attempts FROM ledger_jobs WHERE id = $1")
        .bind(id)
        .fetch_one(&mut **tx)
        .await?
        .get("attempts");
    let backoff = chrono::Duration::minutes(i64::from(attempts * attempts).min(60));
    let status = if !transient && attempts >= 8 {
        "dead"
    } else {
        "failed"
    };
    sqlx::query(
        "UPDATE ledger_jobs SET status = $5, last_error = $2, next_attempt_at = $3, updated_at = $4 WHERE id = $1",
    )
    .bind(id)
    .bind(error)
    .bind(now + backoff)
    .bind(now)
    .bind(status)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Put a claimed job back to pending without recording a failure —
/// for work whose moment hasn't come yet (a held bill's post).
pub async fn defer_ledger_job(
    tx: &mut Tx,
    id: Uuid,
    when: DateTime<Utc>,
    now: DateTime<Utc>,
) -> anyhow::Result<()> {
    // A deferral is not an attempt: give back the claim's increment.
    sqlx::query(
        "UPDATE ledger_jobs SET status = 'pending', attempts = GREATEST(attempts - 1, 0), lease_until = NULL, next_attempt_at = $2, updated_at = $3 WHERE id = $1",
    )
    .bind(id)
    .bind(when)
    .bind(now)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Pause the claimed job (giving back its attempt) and every other pending or
/// failed job in this org when the ledger refuses credentials (`needs_auth`).
/// Reconnecting resumes them without having burned any retry attempts.
pub async fn pause_ledger_jobs_for_auth(
    tx: &mut Tx,
    job_id: Uuid,
    error: &str,
    now: DateTime<Utc>,
) -> anyhow::Result<u64> {
    sqlx::query(
        "UPDATE ledger_jobs
         SET status = 'paused', paused_reason = 'needs_auth', last_error = $2,
             attempts = GREATEST(attempts - 1, 0), lease_until = NULL, updated_at = $3
         WHERE id = $1",
    )
    .bind(job_id)
    .bind(error)
    .bind(now)
    .execute(&mut **tx)
    .await?;
    let others = sqlx::query(
        "UPDATE ledger_jobs
         SET status = 'paused', paused_reason = 'needs_auth', updated_at = $1
         WHERE status IN ('pending', 'failed')",
    )
    .bind(now)
    .execute(&mut **tx)
    .await?
    .rows_affected();
    Ok(1 + others)
}

/// Pause every pending or failed job in this org when background OAuth
/// maintenance detects `invalid_grant` / revoked credentials.
pub async fn pause_org_ledger_jobs_for_auth(
    tx: &mut Tx,
    error: &str,
    now: DateTime<Utc>,
) -> anyhow::Result<u64> {
    let done = sqlx::query(
        "UPDATE ledger_jobs
         SET status = 'paused', paused_reason = 'needs_auth', last_error = $1, updated_at = $2
         WHERE status IN ('pending', 'failed')",
    )
    .bind(error)
    .bind(now)
    .execute(&mut **tx)
    .await?;
    Ok(done.rows_affected())
}

/// Resume jobs that were paused while the ledger awaited re-authentication.
pub async fn resume_paused_ledger_jobs(tx: &mut Tx, now: DateTime<Utc>) -> anyhow::Result<u64> {
    let done = sqlx::query(
        "UPDATE ledger_jobs
         SET status = 'pending', paused_reason = NULL, next_attempt_at = $1, updated_at = $1
         WHERE status = 'paused' AND paused_reason = 'needs_auth'",
    )
    .bind(now)
    .execute(&mut **tx)
    .await?;
    Ok(done.rows_affected())
}

/// Stop one in-flight job whose connection was replaced or disconnected before
/// it finished, without affecting any jobs queued for a newer connection.
pub async fn stop_stale_ledger_job(
    tx: &mut Tx,
    id: Uuid,
    reason: &str,
    now: DateTime<Utc>,
) -> anyhow::Result<()> {
    sqlx::query(
        "UPDATE ledger_jobs
         SET status = 'dead', paused_reason = NULL, lease_until = NULL,
             last_error = $2, updated_at = $3
         WHERE id = $1",
    )
    .bind(id)
    .bind(reason)
    .bind(now)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Stop pending, failed, and paused jobs when the company disconnects or
/// switches to a different set of books so old queued work never fires against
/// a new ledger.
pub async fn cancel_queued_ledger_jobs(
    tx: &mut Tx,
    reason: &str,
    now: DateTime<Utc>,
) -> anyhow::Result<u64> {
    let done = sqlx::query(
        "UPDATE ledger_jobs
         SET status = 'dead', paused_reason = NULL, last_error = $1, updated_at = $2
         WHERE status IN ('pending', 'failed', 'paused')",
    )
    .bind(reason)
    .bind(now)
    .execute(&mut **tx)
    .await?;
    Ok(done.rows_affected())
}

pub async fn set_ledger_link_bank_reference(
    tx: &mut Tx,
    connection_id: Uuid,
    payment_id: Uuid,
    reference: &str,
) -> anyhow::Result<()> {
    sqlx::query(
        "UPDATE ledger_links SET bank_reference = $3 WHERE connection_id = $1 AND entity = 'payment' AND payvy_id = $2",
    )
    .bind(connection_id)
    .bind(payment_id)
    .bind(reference)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Every vendor link on a connection, current or retired.
pub async fn ledger_vendor_links(
    tx: &mut Tx,
    connection_id: Uuid,
) -> anyhow::Result<Vec<LedgerLink>> {
    let rows = sqlx::query(concat!(
        "SELECT ",
        link_cols!(),
        " FROM ledger_links WHERE connection_id = $1 AND entity = 'vendor'"
    ))
    .bind(connection_id)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.iter().map(link).collect())
}

/// Every vendor's id in other systems: (vendor, source, id).
pub async fn all_vendor_external_ids(tx: &mut Tx) -> anyhow::Result<Vec<(Uuid, String, String)>> {
    let rows = sqlx::query("SELECT vendor_id, source, external_id FROM vendor_external_ids")
        .fetch_all(&mut **tx)
        .await?;
    Ok(rows
        .iter()
        .map(|r| (r.get("vendor_id"), r.get("source"), r.get("external_id")))
        .collect())
}

/// Every vendor's id and name, for matching against the ledger's vendors.
pub async fn vendor_names(tx: &mut Tx) -> anyhow::Result<Vec<(Uuid, String)>> {
    let rows = sqlx::query("SELECT id, name FROM vendors ORDER BY lower(name), id")
        .fetch_all(&mut **tx)
        .await?;
    Ok(rows.iter().map(|r| (r.get("id"), r.get("name"))).collect())
}

#[derive(Debug, Clone)]
pub struct LedgerFile {
    pub id: Uuid,
    pub connection_id: Uuid,
    pub bill_id: Uuid,
    pub external_id: String,
    pub name: String,
}

/// Recorded attachment upload for `(connection_id, bill_id)` so retries never
/// upload duplicate PDFs to the ledger.
pub async fn get_ledger_file(
    tx: &mut Tx,
    connection_id: Uuid,
    bill_id: Uuid,
) -> anyhow::Result<Option<LedgerFile>> {
    let row = sqlx::query(
        "SELECT id, connection_id, bill_id, external_id, name
         FROM ledger_files
         WHERE connection_id = $1 AND bill_id = $2",
    )
    .bind(connection_id)
    .bind(bill_id)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.map(|r| LedgerFile {
        id: r.get("id"),
        connection_id: r.get("connection_id"),
        bill_id: r.get("bill_id"),
        external_id: r.get("external_id"),
        name: r.get("name"),
    }))
}

pub async fn put_ledger_file(
    tx: &mut Tx,
    org_id: Uuid,
    connection_id: Uuid,
    bill_id: Uuid,
    external_id: &str,
    name: &str,
) -> anyhow::Result<LedgerFile> {
    let row = sqlx::query(
        "INSERT INTO ledger_files (id, org_id, connection_id, bill_id, external_id, name)
         VALUES ($1, $2, $3, $4, $5, $6)
         ON CONFLICT (connection_id, bill_id) DO UPDATE SET
            external_id = EXCLUDED.external_id,
            name = EXCLUDED.name
         RETURNING id, connection_id, bill_id, external_id, name",
    )
    .bind(Uuid::new_v4())
    .bind(org_id)
    .bind(connection_id)
    .bind(bill_id)
    .bind(external_id)
    .bind(name)
    .fetch_one(&mut **tx)
    .await?;
    Ok(LedgerFile {
        id: row.get("id"),
        connection_id: row.get("connection_id"),
        bill_id: row.get("bill_id"),
        external_id: row.get("external_id"),
        name: row.get("name"),
    })
}

#[derive(Debug, Clone)]
pub struct DuplicateInvoiceNotice {
    pub bill_id: Uuid,
    pub vendor_id: Uuid,
    pub vendor_name: String,
    pub invoice_number: String,
    pub amount_cents: i64,
    pub currency: String,
    pub provider: String,
    pub error_detail: Option<String>,
}

/// Live-connection bill links whose post failed with `duplicate_invoice`, for
/// surfacing clearly in Waiting on you rather than burying as a generic error.
pub async fn ledger_duplicate_invoice_notices(
    tx: &mut Tx,
) -> anyhow::Result<Vec<DuplicateInvoiceNotice>> {
    let rows = sqlx::query(
        "SELECT l.payvy_id AS bill_id, b.vendor_id, v.name AS vendor_name,
                b.invoice_number, b.amount_cents, b.currency,
                c.provider, l.error_detail
         FROM ledger_links l
         JOIN ledger_connections c ON c.id = l.connection_id
         JOIN bills b ON b.id = l.payvy_id
         JOIN vendors v ON v.id = b.vendor_id
         WHERE c.status IN ('active', 'needs_auth')
           AND l.entity = 'bill'
           AND l.status = 'error'
           AND l.error_code = 'duplicate_invoice'
           AND b.state NOT IN ('rejected', 'void')
         ORDER BY b.received_at DESC, b.id",
    )
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| DuplicateInvoiceNotice {
            bill_id: r.get("bill_id"),
            vendor_id: r.get("vendor_id"),
            vendor_name: r.get("vendor_name"),
            invoice_number: r.get("invoice_number"),
            amount_cents: r.get("amount_cents"),
            currency: r.get("currency"),
            provider: r.get("provider"),
            error_detail: r.get("error_detail"),
        })
        .collect())
}
