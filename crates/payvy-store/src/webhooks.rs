//! Outgoing webhook endpoints and their delivery attempts.
//! Every query runs inside the caller's org-scoped transaction (RLS).

use chrono::{DateTime, Utc};
use serde::Serialize;
use sqlx::Row;
use sqlx::postgres::PgRow;
use uuid::Uuid;

use crate::Tx;

#[derive(Debug, Clone, Serialize)]
pub struct WebhookEndpoint {
    pub id: Uuid,
    pub url: String,
    pub kinds: Vec<String>,
    #[serde(skip)]
    pub secret_sealed: Vec<u8>,
    #[serde(skip)]
    pub previous_secret_sealed: Option<Vec<u8>>,
    pub previous_secret_until: Option<DateTime<Utc>>,
    pub status: String,
    pub delivered_through_id: i64,
    pub consecutive_failures: i32,
    pub next_attempt_at: DateTime<Utc>,
    pub last_success_at: Option<DateTime<Utc>>,
    pub last_failure_at: Option<DateTime<Utc>>,
    pub last_status_code: Option<i32>,
    pub created_by: String,
    pub created_at: DateTime<Utc>,
}

macro_rules! endpoint_cols {
    () => {
        "id, url, kinds, secret_sealed, previous_secret_sealed, previous_secret_until, status, \
         delivered_through_id, consecutive_failures, next_attempt_at, last_success_at, \
         last_failure_at, last_status_code, created_by, created_at"
    };
}

fn endpoint(r: &PgRow) -> WebhookEndpoint {
    WebhookEndpoint {
        id: r.get("id"),
        url: r.get("url"),
        kinds: r.get("kinds"),
        secret_sealed: r.get("secret_sealed"),
        previous_secret_sealed: r.get("previous_secret_sealed"),
        previous_secret_until: r.get("previous_secret_until"),
        status: r.get("status"),
        delivered_through_id: r.get("delivered_through_id"),
        consecutive_failures: r.get("consecutive_failures"),
        next_attempt_at: r.get("next_attempt_at"),
        last_success_at: r.get("last_success_at"),
        last_failure_at: r.get("last_failure_at"),
        last_status_code: r.get("last_status_code"),
        created_by: r.get("created_by"),
        created_at: r.get("created_at"),
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct WebhookDelivery {
    pub id: Uuid,
    pub endpoint_id: Uuid,
    pub from_id: i64,
    pub to_id: i64,
    pub event_count: i32,
    pub status: String,
    pub failure: Option<String>,
    pub status_code: Option<i32>,
    pub attempt: i32,
    pub started_at: DateTime<Utc>,
    pub finished_at: Option<DateTime<Utc>>,
}

fn delivery(r: &PgRow) -> WebhookDelivery {
    WebhookDelivery {
        id: r.get("id"),
        endpoint_id: r.get("endpoint_id"),
        from_id: r.get("from_id"),
        to_id: r.get("to_id"),
        event_count: r.get("event_count"),
        status: r.get("status"),
        failure: r.get("failure"),
        status_code: r.get("status_code"),
        attempt: r.get("attempt"),
        started_at: r.get("started_at"),
        finished_at: r.get("finished_at"),
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn insert_endpoint(
    tx: &mut Tx,
    id: Uuid,
    org: Uuid,
    url: &str,
    kinds: &[String],
    secret_sealed: &[u8],
    delivered_through_id: i64,
    by: &str,
    now: DateTime<Utc>,
) -> anyhow::Result<WebhookEndpoint> {
    let row = sqlx::query(concat!(
        "INSERT INTO webhook_endpoints (id, org_id, url, kinds, secret_sealed, status, \
         delivered_through_id, next_attempt_at, created_by, created_at) \
         VALUES ($1,$2,$3,$4,$5,'active',$6,$7,$8,$7) RETURNING ",
        endpoint_cols!()
    ))
    .bind(id)
    .bind(org)
    .bind(url)
    .bind(kinds)
    .bind(secret_sealed)
    .bind(delivered_through_id)
    .bind(now)
    .bind(by)
    .fetch_one(&mut **tx)
    .await?;
    Ok(endpoint(&row))
}

pub async fn list_endpoints(tx: &mut Tx) -> anyhow::Result<Vec<WebhookEndpoint>> {
    let rows = sqlx::query(concat!(
        "SELECT ",
        endpoint_cols!(),
        " FROM webhook_endpoints WHERE status <> 'deleted' ORDER BY created_at, id"
    ))
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.iter().map(endpoint).collect())
}

pub async fn count_live_endpoints(tx: &mut Tx) -> anyhow::Result<i64> {
    let n: i64 =
        sqlx::query_scalar("SELECT count(*) FROM webhook_endpoints WHERE status <> 'deleted'")
            .fetch_one(&mut **tx)
            .await?;
    Ok(n)
}

pub async fn get_endpoint(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<WebhookEndpoint>> {
    let row = sqlx::query(concat!(
        "SELECT ",
        endpoint_cols!(),
        " FROM webhook_endpoints WHERE id = $1"
    ))
    .bind(id)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.as_ref().map(endpoint))
}

pub async fn lock_endpoint(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<WebhookEndpoint>> {
    let row = sqlx::query(concat!(
        "SELECT ",
        endpoint_cols!(),
        " FROM webhook_endpoints WHERE id = $1 FOR UPDATE"
    ))
    .bind(id)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.as_ref().map(endpoint))
}

pub async fn update_endpoint_kinds(
    tx: &mut Tx,
    id: Uuid,
    kinds: &[String],
) -> anyhow::Result<WebhookEndpoint> {
    let row = sqlx::query(concat!(
        "UPDATE webhook_endpoints SET kinds = $2 WHERE id = $1 RETURNING ",
        endpoint_cols!()
    ))
    .bind(id)
    .bind(kinds)
    .fetch_one(&mut **tx)
    .await?;
    Ok(endpoint(&row))
}

pub async fn update_endpoint_url(
    tx: &mut Tx,
    id: Uuid,
    url: &str,
) -> anyhow::Result<WebhookEndpoint> {
    let row = sqlx::query(concat!(
        "UPDATE webhook_endpoints SET url = $2 WHERE id = $1 RETURNING ",
        endpoint_cols!()
    ))
    .bind(id)
    .bind(url)
    .fetch_one(&mut **tx)
    .await?;
    Ok(endpoint(&row))
}

pub async fn set_endpoint_status(
    tx: &mut Tx,
    id: Uuid,
    status: &str,
    next_attempt_at: DateTime<Utc>,
) -> anyhow::Result<WebhookEndpoint> {
    let row = sqlx::query(concat!(
        "UPDATE webhook_endpoints SET status = $2, next_attempt_at = $3, \
         consecutive_failures = CASE WHEN $2 = 'active' THEN 0 ELSE consecutive_failures END \
         WHERE id = $1 RETURNING ",
        endpoint_cols!()
    ))
    .bind(id)
    .bind(status)
    .bind(next_attempt_at)
    .fetch_one(&mut **tx)
    .await?;
    Ok(endpoint(&row))
}

pub async fn rotate_endpoint_secret(
    tx: &mut Tx,
    id: Uuid,
    new_sealed: &[u8],
    previous_until: DateTime<Utc>,
) -> anyhow::Result<WebhookEndpoint> {
    let row = sqlx::query(concat!(
        "UPDATE webhook_endpoints SET previous_secret_sealed = secret_sealed, \
         previous_secret_until = $3, secret_sealed = $2 WHERE id = $1 RETURNING ",
        endpoint_cols!()
    ))
    .bind(id)
    .bind(new_sealed)
    .bind(previous_until)
    .fetch_one(&mut **tx)
    .await?;
    Ok(endpoint(&row))
}

/// The newest event id in this company, or 0. A new endpoint starts
/// from now, not from the beginning of time.
pub async fn newest_event_id(tx: &mut Tx) -> anyhow::Result<i64> {
    let id: Option<i64> = sqlx::query_scalar("SELECT max(id) FROM events")
        .fetch_one(&mut **tx)
        .await?;
    Ok(id.unwrap_or(0))
}

/// One due endpoint, claimed with a row lock so two workers never take
/// the same one: active, due, and no fresh `sending` delivery in
/// flight. Stale `sending` rows (a crashed worker) are closed as
/// timeouts by the caller-visible helper below.
pub async fn claim_due_endpoint(
    tx: &mut Tx,
    now: DateTime<Utc>,
) -> anyhow::Result<Option<WebhookEndpoint>> {
    let row = sqlx::query(concat!(
        "SELECT ",
        endpoint_cols!(),
        " FROM webhook_endpoints e \
         WHERE e.status = 'active' AND e.next_attempt_at <= $1 \
           AND NOT EXISTS (SELECT 1 FROM webhook_deliveries d \
             WHERE d.endpoint_id = e.id AND d.status = 'sending' AND d.started_at > $1 - interval '120 seconds') \
         ORDER BY e.next_attempt_at, e.id LIMIT 1 FOR UPDATE OF e SKIP LOCKED"
    ))
    .bind(now)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.as_ref().map(endpoint))
}

/// Deliveries for orgs: every org with a due endpoint (the worker
/// opens one org-scoped claim transaction per org).
pub async fn due_endpoints_exist(tx: &mut Tx, now: DateTime<Utc>) -> anyhow::Result<bool> {
    let any: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM webhook_endpoints WHERE status = 'active' AND next_attempt_at <= $1)",
    )
    .bind(now)
    .fetch_one(&mut **tx)
    .await?;
    Ok(any)
}

#[allow(clippy::too_many_arguments)]
pub async fn insert_delivery(
    tx: &mut Tx,
    org: Uuid,
    endpoint_id: Uuid,
    from_id: i64,
    to_id: i64,
    event_count: i32,
    attempt: i32,
    now: DateTime<Utc>,
) -> anyhow::Result<WebhookDelivery> {
    let row = sqlx::query(
        "INSERT INTO webhook_deliveries (id, org_id, endpoint_id, from_id, to_id, event_count, status, attempt, started_at) \
         VALUES ($1,$2,$3,$4,$5,$6,'sending',$7,$8) \
         RETURNING id, endpoint_id, from_id, to_id, event_count, status, failure, status_code, attempt, started_at, finished_at",
    )
    .bind(Uuid::new_v4())
    .bind(org)
    .bind(endpoint_id)
    .bind(from_id)
    .bind(to_id)
    .bind(event_count)
    .bind(attempt)
    .bind(now)
    .fetch_one(&mut **tx)
    .await?;
    Ok(delivery(&row))
}

pub async fn finish_delivery(
    tx: &mut Tx,
    id: Uuid,
    status: &str,
    failure: Option<&str>,
    status_code: Option<i32>,
    now: DateTime<Utc>,
) -> anyhow::Result<()> {
    sqlx::query(
        "UPDATE webhook_deliveries SET status = $2, failure = $3, status_code = $4, finished_at = $5 WHERE id = $1",
    )
    .bind(id)
    .bind(status)
    .bind(failure)
    .bind(status_code)
    .bind(now)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Close `sending` rows a crashed worker left behind: retried afresh,
/// harmless by design.
pub async fn close_stale_sending(
    tx: &mut Tx,
    endpoint_id: Uuid,
    now: DateTime<Utc>,
) -> anyhow::Result<()> {
    sqlx::query(
        "UPDATE webhook_deliveries SET status = 'failed', failure = 'timeout', finished_at = $2 \
         WHERE endpoint_id = $1 AND status = 'sending' AND started_at <= $2 - interval '120 seconds'",
    )
    .bind(endpoint_id)
    .bind(now)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

pub async fn deliveries_for(
    tx: &mut Tx,
    endpoint_id: Uuid,
    limit: i64,
) -> anyhow::Result<Vec<WebhookDelivery>> {
    let rows = sqlx::query(
        "SELECT id, endpoint_id, from_id, to_id, event_count, status, failure, status_code, attempt, started_at, finished_at \
         FROM webhook_deliveries WHERE endpoint_id = $1 ORDER BY started_at DESC, id DESC LIMIT $2",
    )
    .bind(endpoint_id)
    .bind(limit)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.iter().map(delivery).collect())
}

pub async fn last_delivery(
    tx: &mut Tx,
    endpoint_id: Uuid,
) -> anyhow::Result<Option<WebhookDelivery>> {
    let row = sqlx::query(
        "SELECT id, endpoint_id, from_id, to_id, event_count, status, failure, status_code, attempt, started_at, finished_at \
         FROM webhook_deliveries WHERE endpoint_id = $1 ORDER BY started_at DESC, id DESC LIMIT 1",
    )
    .bind(endpoint_id)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.as_ref().map(delivery))
}

/// Record a success: the cursor advances to `through`, health clears.
pub async fn record_success(
    tx: &mut Tx,
    id: Uuid,
    through: i64,
    status_code: i32,
    next_attempt_at: DateTime<Utc>,
    now: DateTime<Utc>,
) -> anyhow::Result<WebhookEndpoint> {
    let row = sqlx::query(concat!(
        "UPDATE webhook_endpoints SET delivered_through_id = $2, consecutive_failures = 0, \
         last_success_at = $4, last_status_code = $3, next_attempt_at = $5 WHERE id = $1 RETURNING ",
        endpoint_cols!()
    ))
    .bind(id)
    .bind(through)
    .bind(status_code)
    .bind(now)
    .bind(next_attempt_at)
    .fetch_one(&mut **tx)
    .await?;
    Ok(endpoint(&row))
}

/// Move the cursor past events the endpoint doesn't subscribe to.
/// Nothing was sent, so health is untouched.
pub async fn skip_events(
    tx: &mut Tx,
    id: Uuid,
    through: i64,
    next_attempt_at: DateTime<Utc>,
) -> anyhow::Result<()> {
    sqlx::query(
        "UPDATE webhook_endpoints SET delivered_through_id = $2, next_attempt_at = $3 \
         WHERE id = $1 AND delivered_through_id < $2",
    )
    .bind(id)
    .bind(through)
    .bind(next_attempt_at)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Record a failure: the cursor stays; backoff and the 24-hour failing
/// rule use the streak's first failure, read from the deliveries.
pub async fn record_failure(
    tx: &mut Tx,
    id: Uuid,
    status_code: Option<i32>,
    next_attempt_at: DateTime<Utc>,
    now: DateTime<Utc>,
) -> anyhow::Result<WebhookEndpoint> {
    let row = sqlx::query(concat!(
        "UPDATE webhook_endpoints SET consecutive_failures = consecutive_failures + 1, \
         last_failure_at = $3, last_status_code = $2, next_attempt_at = $4 WHERE id = $1 RETURNING ",
        endpoint_cols!()
    ))
    .bind(id)
    .bind(status_code)
    .bind(now)
    .bind(next_attempt_at)
    .fetch_one(&mut **tx)
    .await?;
    Ok(endpoint(&row))
}

pub async fn set_failing(tx: &mut Tx, id: Uuid) -> anyhow::Result<()> {
    sqlx::query("UPDATE webhook_endpoints SET status = 'failing' WHERE id = $1")
        .bind(id)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// When the current failure streak began: the earliest failed delivery
/// after the last delivered one. None when not failing.
pub async fn failure_streak_start(
    tx: &mut Tx,
    endpoint_id: Uuid,
) -> anyhow::Result<Option<DateTime<Utc>>> {
    let at: Option<DateTime<Utc>> = sqlx::query_scalar(
        "SELECT min(started_at) FROM webhook_deliveries \
         WHERE endpoint_id = $1 AND status = 'failed' \
           AND started_at > COALESCE((SELECT max(finished_at) FROM webhook_deliveries \
             WHERE endpoint_id = $1 AND status = 'delivered'), '-infinity')",
    )
    .bind(endpoint_id)
    .fetch_one(&mut **tx)
    .await?;
    Ok(at)
}

pub async fn set_next_attempt(
    tx: &mut Tx,
    id: Uuid,
    next_attempt_at: DateTime<Utc>,
) -> anyhow::Result<()> {
    sqlx::query("UPDATE webhook_endpoints SET next_attempt_at = $2 WHERE id = $1")
        .bind(id)
        .bind(next_attempt_at)
        .execute(&mut **tx)
        .await?;
    Ok(())
}
