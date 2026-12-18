//! Staged OAuth 2.0 authorizations, advisory-locked token rotation, and
//! connection health persistence for OAuth-authenticated accounting ledgers.

use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::Row;
use uuid::Uuid;

use crate::{LedgerConnection, Tx};

#[derive(Clone)]
pub struct LedgerAuthorization {
    pub id: Uuid,
    pub actor: String,
    pub provider: String,
    pub environment: String,
    pub client_id: String,
    pub redirect_uri: String,
    pub pkce_verifier_sealed: Option<Vec<u8>>,
    pub status: String,
    pub credentials_sealed: Option<Vec<u8>>,
    pub discovered_entities: Value,
    pub expires_at: DateTime<Utc>,
    pub created_at: DateTime<Utc>,
}

impl std::fmt::Debug for LedgerAuthorization {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LedgerAuthorization")
            .field("id", &self.id)
            .field("actor", &self.actor)
            .field("provider", &self.provider)
            .field("environment", &self.environment)
            .field("client_id", &self.client_id)
            .field("redirect_uri", &self.redirect_uri)
            .field(
                "pkce_verifier_sealed",
                &self.pkce_verifier_sealed.as_ref().map(|_| "[sealed]"),
            )
            .field("status", &self.status)
            .field(
                "credentials_sealed",
                &self.credentials_sealed.as_ref().map(|_| "[sealed]"),
            )
            .field("discovered_entities", &self.discovered_entities)
            .field("expires_at", &self.expires_at)
            .field("created_at", &self.created_at)
            .finish()
    }
}

pub struct NewLedgerAuthorization<'a> {
    pub id: Uuid,
    pub actor: &'a str,
    pub provider: &'a str,
    pub environment: &'a str,
    pub client_id: &'a str,
    pub redirect_uri: &'a str,
    pub state_hash: &'a str,
    pub pkce_verifier_sealed: Option<&'a [u8]>,
    pub expires_at: DateTime<Utc>,
    pub created_at: DateTime<Utc>,
}

#[derive(Clone)]
pub struct OAuthTokenRow {
    pub connection_id: Uuid,
    pub credentials_sealed: Vec<u8>,
    pub token_expires_at: DateTime<Utc>,
    pub refresh_expires_at: Option<DateTime<Utc>>,
    pub last_health_check_at: Option<DateTime<Utc>>,
    pub next_health_check_at: Option<DateTime<Utc>>,
    pub last_health_error: Option<String>,
    pub health_failures: i32,
    pub needs_reauth: bool,
}

impl std::fmt::Debug for OAuthTokenRow {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OAuthTokenRow")
            .field("connection_id", &self.connection_id)
            .field("credentials_sealed", &"[sealed]")
            .field("token_expires_at", &self.token_expires_at)
            .field("refresh_expires_at", &self.refresh_expires_at)
            .field("last_health_check_at", &self.last_health_check_at)
            .field("next_health_check_at", &self.next_health_check_at)
            .field("last_health_error", &self.last_health_error)
            .field("health_failures", &self.health_failures)
            .field("needs_reauth", &self.needs_reauth)
            .finish()
    }
}

macro_rules! auth_cols {
    () => {
        "id, actor, provider, environment, client_id, redirect_uri, pkce_verifier_sealed, status, credentials_sealed, discovered_entities, expires_at, created_at"
    };
}

macro_rules! token_cols {
    () => {
        "connection_id, credentials_sealed, token_expires_at, refresh_expires_at, last_health_check_at, next_health_check_at, last_health_error, health_failures, needs_reauth"
    };
}

fn authorization(row: &sqlx::postgres::PgRow) -> LedgerAuthorization {
    LedgerAuthorization {
        id: row.get("id"),
        actor: row.get("actor"),
        provider: row.get("provider"),
        environment: row.get("environment"),
        client_id: row.get("client_id"),
        redirect_uri: row.get("redirect_uri"),
        pkce_verifier_sealed: row.get("pkce_verifier_sealed"),
        status: row.get("status"),
        credentials_sealed: row.get("credentials_sealed"),
        discovered_entities: row.get("discovered_entities"),
        expires_at: row.get("expires_at"),
        created_at: row.get("created_at"),
    }
}

fn token_row(row: &sqlx::postgres::PgRow) -> OAuthTokenRow {
    OAuthTokenRow {
        connection_id: row.get("connection_id"),
        credentials_sealed: row.get("credentials_sealed"),
        token_expires_at: row.get("token_expires_at"),
        refresh_expires_at: row.get("refresh_expires_at"),
        last_health_check_at: row.get("last_health_check_at"),
        next_health_check_at: row.get("next_health_check_at"),
        last_health_error: row.get("last_health_error"),
        health_failures: row.get("health_failures"),
        needs_reauth: row.get("needs_reauth"),
    }
}

pub async fn insert_authorization(
    tx: &mut Tx,
    org_id: Uuid,
    new: &NewLedgerAuthorization<'_>,
) -> anyhow::Result<LedgerAuthorization> {
    let row = sqlx::query(concat!(
        "INSERT INTO ledger_authorizations
            (id, org_id, actor, provider, environment, client_id, redirect_uri, state_hash,
             pkce_verifier_sealed, status, expires_at, created_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, 'pending', $10, $11)
         RETURNING ",
        auth_cols!()
    ))
    .bind(new.id)
    .bind(org_id)
    .bind(new.actor)
    .bind(new.provider)
    .bind(new.environment)
    .bind(new.client_id)
    .bind(new.redirect_uri)
    .bind(new.state_hash)
    .bind(new.pkce_verifier_sealed)
    .bind(new.expires_at)
    .bind(new.created_at)
    .fetch_one(&mut **tx)
    .await?;
    Ok(authorization(&row))
}

pub async fn get_authorization(
    tx: &mut Tx,
    id: Uuid,
) -> anyhow::Result<Option<LedgerAuthorization>> {
    let row = sqlx::query(concat!(
        "SELECT ",
        auth_cols!(),
        " FROM ledger_authorizations WHERE id = $1 FOR UPDATE"
    ))
    .bind(id)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.as_ref().map(authorization))
}

pub async fn authorization_by_state(
    tx: &mut Tx,
    state_hash: &str,
) -> anyhow::Result<Option<LedgerAuthorization>> {
    let row = sqlx::query(concat!(
        "SELECT ",
        auth_cols!(),
        " FROM ledger_authorizations WHERE state_hash = $1 FOR UPDATE"
    ))
    .bind(state_hash)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.as_ref().map(authorization))
}

/// Permanently consume a pending OAuth state BEFORE making the outbound code
/// exchange HTTP request. Transitions `pending` → `exchanging` so a timeout,
/// crash, or concurrent callback can never replay the state.
pub async fn consume_pending_authorization(tx: &mut Tx, id: Uuid) -> anyhow::Result<bool> {
    let done = sqlx::query(
        "UPDATE ledger_authorizations SET status = 'exchanging', pkce_verifier_sealed = NULL
         WHERE id = $1 AND status = 'pending'",
    )
    .bind(id)
    .execute(&mut **tx)
    .await?;
    Ok(done.rows_affected() == 1)
}

pub async fn mark_authorization_ready(
    tx: &mut Tx,
    id: Uuid,
    credentials_sealed: &[u8],
    discovered_entities: &Value,
) -> anyhow::Result<()> {
    let done = sqlx::query(
        "UPDATE ledger_authorizations
         SET status = 'ready', credentials_sealed = $2, discovered_entities = $3
         WHERE id = $1 AND status = 'exchanging'",
    )
    .bind(id)
    .bind(credentials_sealed)
    .bind(discovered_entities)
    .execute(&mut **tx)
    .await?;
    anyhow::ensure!(
        done.rows_affected() == 1,
        "staged ledger authorization was not exchanging"
    );
    Ok(())
}

pub async fn mark_authorization_failed(tx: &mut Tx, id: Uuid) -> anyhow::Result<()> {
    sqlx::query(
        "UPDATE ledger_authorizations
         SET status = 'failed', credentials_sealed = NULL
         WHERE id = $1 AND status = 'exchanging'",
    )
    .bind(id)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

pub async fn mark_authorization_used(tx: &mut Tx, id: Uuid) -> anyhow::Result<()> {
    let done = sqlx::query(
        "UPDATE ledger_authorizations
         SET status = 'used', credentials_sealed = NULL
         WHERE id = $1 AND status = 'ready'",
    )
    .bind(id)
    .execute(&mut **tx)
    .await?;
    anyhow::ensure!(
        done.rows_affected() == 1,
        "staged ledger authorization was not ready"
    );
    Ok(())
}

/// Serialize concurrent OAuth refreshes for one connection across all server
/// processes without locking `ledger_connections` rows across outbound HTTP.
pub async fn lock_oauth_refresh(
    tx: &mut Tx,
    org_id: Uuid,
    connection_id: Uuid,
) -> anyhow::Result<()> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("ledger-oauth-refresh:{org_id}:{connection_id}"))
        .execute(&mut **tx)
        .await?;
    Ok(())
}

pub async fn get_oauth_tokens(
    tx: &mut Tx,
    connection_id: Uuid,
) -> anyhow::Result<Option<OAuthTokenRow>> {
    let row = sqlx::query(concat!(
        "SELECT ",
        token_cols!(),
        " FROM ledger_oauth_tokens WHERE connection_id = $1"
    ))
    .bind(connection_id)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.as_ref().map(token_row))
}

/// Remove the sealed OAuth credentials row when a connection is disconnected
/// or retired so a refresh token never outlives a dead connection even if
/// post-commit remote revocation fails.
pub async fn delete_oauth_tokens(tx: &mut Tx, connection_id: Uuid) -> anyhow::Result<()> {
    sqlx::query("DELETE FROM ledger_oauth_tokens WHERE connection_id = $1")
        .bind(connection_id)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

pub struct NewOAuthLedgerConnection<'a> {
    pub id: Uuid,
    pub provider: &'a str,
    pub environment: &'a str,
    pub account_id: &'a str,
    pub entity_name: &'a str,
    pub currency: &'a str,
    pub oauth_client_id: &'a str,
    pub credentials_sealed: &'a [u8],
    pub token_expires_at: DateTime<Utc>,
    pub refresh_expires_at: Option<DateTime<Utc>>,
    pub post_when: &'a str,
    pub checked_at: DateTime<Utc>,
    pub next_check_at: DateTime<Utc>,
    pub created_at: DateTime<Utc>,
    pub created_by: &'a str,
}

pub async fn insert_oauth_connection(
    tx: &mut Tx,
    org_id: Uuid,
    new: &NewOAuthLedgerConnection<'_>,
) -> anyhow::Result<LedgerConnection> {
    // OAuth runtime credentials live exclusively in `ledger_oauth_tokens`;
    // `ledger_connections.token_sealed` holds empty bytes for OAuth rows.
    let empty: &[u8] = &[];
    let row = sqlx::query(
        "INSERT INTO ledger_connections
            (id, org_id, origin, provider, environment, account_id, entity_name, subsidiary_id,
             subsidiary_name, currency, status, auth_kind, token_sealed, post_when, ap_account_id,
             defaults, bank_account_map, created_at, created_by, oauth_client_id)
         VALUES ($1, $2, NULL, $3, $4, $5, $6, $5, $6, $7, 'active', 'authorization_code', $8,
                 $9, NULL, '{}'::jsonb, '{}'::jsonb, $10, $11, $12)
         RETURNING id",
    )
    .bind(new.id)
    .bind(org_id)
    .bind(new.provider)
    .bind(new.environment)
    .bind(new.account_id)
    .bind(new.entity_name)
    .bind(new.currency)
    .bind(empty)
    .bind(new.post_when)
    .bind(new.created_at)
    .bind(new.created_by)
    .bind(new.oauth_client_id)
    .fetch_one(&mut **tx)
    .await?;
    let id: Uuid = row.get("id");
    sqlx::query(
        "INSERT INTO ledger_oauth_tokens
            (connection_id, org_id, credentials_sealed, token_expires_at, refresh_expires_at,
             last_health_check_at, next_health_check_at, last_health_error, health_failures,
             needs_reauth)
         VALUES ($1, $2, $3, $4, $5, $6, $7, NULL, 0, false)",
    )
    .bind(id)
    .bind(org_id)
    .bind(new.credentials_sealed)
    .bind(new.token_expires_at)
    .bind(new.refresh_expires_at)
    .bind(new.checked_at)
    .bind(new.next_check_at)
    .execute(&mut **tx)
    .await?;
    crate::ledger_connection_by_id(tx, id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("inserted oauth ledger connection missing"))
}

/// Rotate credentials in place on an existing connection for the same
/// `(provider, environment, entity_id)`, restoring `status = 'active'` and
/// clearing health errors so all existing vendor, bill, and payment links stand.
#[allow(clippy::too_many_arguments)]
pub async fn rotate_oauth_connection_in_place(
    tx: &mut Tx,
    org_id: Uuid,
    id: Uuid,
    oauth_client_id: &str,
    entity_name: &str,
    currency: &str,
    post_when: &str,
    credentials_sealed: &[u8],
    token_expires_at: DateTime<Utc>,
    refresh_expires_at: Option<DateTime<Utc>>,
    checked_at: DateTime<Utc>,
    next_check_at: DateTime<Utc>,
) -> anyhow::Result<()> {
    let done = sqlx::query(
        "UPDATE ledger_connections
         SET oauth_client_id = $2, entity_name = $3, subsidiary_name = $3,
             currency = $4, post_when = $5, status = 'active'
         WHERE id = $1 AND status IN ('active', 'needs_auth')",
    )
    .bind(id)
    .bind(oauth_client_id)
    .bind(entity_name)
    .bind(currency)
    .bind(post_when)
    .execute(&mut **tx)
    .await?;
    anyhow::ensure!(
        done.rows_affected() == 1,
        "live ledger connection disappeared during in-place rotation"
    );
    sqlx::query(
        "INSERT INTO ledger_oauth_tokens
            (connection_id, org_id, credentials_sealed, token_expires_at, refresh_expires_at,
             last_health_check_at, next_health_check_at, last_health_error, health_failures,
             needs_reauth)
         VALUES ($1, $2, $3, $4, $5, $6, $7, NULL, 0, false)
         ON CONFLICT (connection_id) DO UPDATE SET
            credentials_sealed = EXCLUDED.credentials_sealed,
            token_expires_at = EXCLUDED.token_expires_at,
            refresh_expires_at = EXCLUDED.refresh_expires_at,
            last_health_check_at = EXCLUDED.last_health_check_at,
            next_health_check_at = EXCLUDED.next_health_check_at,
            last_health_error = NULL,
            health_failures = 0,
            needs_reauth = false",
    )
    .bind(id)
    .bind(org_id)
    .bind(credentials_sealed)
    .bind(token_expires_at)
    .bind(refresh_expires_at)
    .bind(checked_at)
    .bind(next_check_at)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Compare-and-swap rotated OAuth credentials on `ledger_oauth_tokens` without
/// touching `ledger_connections`, so standalone refreshes never contend with or
/// self-deadlock on row locks held on `ledger_connections`.
#[allow(clippy::too_many_arguments)]
pub async fn update_oauth_credentials(
    tx: &mut Tx,
    id: Uuid,
    expected_credentials_sealed: &[u8],
    new_credentials_sealed: &[u8],
    token_expires_at: DateTime<Utc>,
    refresh_expires_at: Option<DateTime<Utc>>,
    checked_at: DateTime<Utc>,
    next_check_at: DateTime<Utc>,
) -> anyhow::Result<bool> {
    let done = sqlx::query(
        "UPDATE ledger_oauth_tokens
         SET credentials_sealed = $3, token_expires_at = $4, refresh_expires_at = $5,
             last_health_check_at = $6, next_health_check_at = $7,
             last_health_error = NULL, health_failures = 0, needs_reauth = false
         WHERE connection_id = $1 AND NOT needs_reauth AND credentials_sealed = $2",
    )
    .bind(id)
    .bind(expected_credentials_sealed)
    .bind(new_credentials_sealed)
    .bind(token_expires_at)
    .bind(refresh_expires_at)
    .bind(checked_at)
    .bind(next_check_at)
    .execute(&mut **tx)
    .await?;
    Ok(done.rows_affected() == 1)
}

#[allow(clippy::too_many_arguments)]
pub async fn record_oauth_health(
    tx: &mut Tx,
    id: Uuid,
    expected_credentials_sealed: &[u8],
    checked_at: DateTime<Utc>,
    next_check_at: Option<DateTime<Utc>>,
    last_error: Option<&str>,
    failures: i32,
) -> anyhow::Result<bool> {
    let done = sqlx::query(
        "UPDATE ledger_oauth_tokens
         SET last_health_check_at = $3, next_health_check_at = $4,
             last_health_error = $5, health_failures = $6
         WHERE connection_id = $1 AND NOT needs_reauth AND credentials_sealed = $2",
    )
    .bind(id)
    .bind(expected_credentials_sealed)
    .bind(checked_at)
    .bind(next_check_at)
    .bind(last_error)
    .bind(failures)
    .execute(&mut **tx)
    .await?;
    Ok(done.rows_affected() == 1)
}

/// Mark an OAuth token row `needs_reauth = true` (CAS on `credentials_sealed`),
/// and opportunistically mirror `status = 'needs_auth'` onto `ledger_connections`
/// via `FOR UPDATE SKIP LOCKED` so this never blocks on an outer row lock.
pub async fn mark_oauth_needs_auth(
    tx: &mut Tx,
    id: Uuid,
    expected_credentials_sealed: &[u8],
    checked_at: DateTime<Utc>,
    reason: &str,
) -> anyhow::Result<bool> {
    let done = sqlx::query(
        "UPDATE ledger_oauth_tokens
         SET needs_reauth = true, last_health_check_at = $3,
             next_health_check_at = NULL, last_health_error = $4
         WHERE connection_id = $1 AND NOT needs_reauth AND credentials_sealed = $2",
    )
    .bind(id)
    .bind(expected_credentials_sealed)
    .bind(checked_at)
    .bind(reason)
    .execute(&mut **tx)
    .await?;
    if done.rows_affected() == 0 {
        return Ok(false);
    }
    sqlx::query(
        "UPDATE ledger_connections
         SET status = 'needs_auth'
         WHERE id = (
             SELECT id FROM ledger_connections
             WHERE id = $1 AND status = 'active'
             FOR UPDATE SKIP LOCKED
         )",
    )
    .bind(id)
    .execute(&mut **tx)
    .await?;
    Ok(true)
}

/// Active OAuth ledger connections whose next maintenance or early-renewal
/// check is due now.
pub async fn due_oauth_connections(
    tx: &mut Tx,
    now: DateTime<Utc>,
    limit: i64,
) -> anyhow::Result<Vec<Uuid>> {
    Ok(sqlx::query_scalar(
        "SELECT t.connection_id
         FROM ledger_oauth_tokens t
         JOIN ledger_connections c ON c.id = t.connection_id
         WHERE c.status = 'active' AND c.auth_kind = 'authorization_code'
           AND NOT t.needs_reauth
           AND t.next_health_check_at IS NOT NULL AND t.next_health_check_at <= $1
         ORDER BY t.next_health_check_at ASC
         LIMIT $2",
    )
    .bind(now)
    .bind(limit)
    .fetch_all(&mut **tx)
    .await?)
}
