//! OpenID Connect single sign-on storage (`sso_connections`, `sso_domains`,
//! `sso_subjects`, `sso_attempts`) plus narrow pre-auth routing lookups.
//!
//! All four tenant tables have forced RLS (`org_isolation`). Pre-authentication
//! routes (`sso_org_routes`, `sso_domain_routes`, `sso_attempt_routes`) store
//! only opaque lookup keys -> `org_id` (no secrets, no emails, no tokens), so
//! discovery and callback resolve `org_id` first and then open a normal
//! RLS-scoped transaction via `Store::begin(org_id)`.

use chrono::{DateTime, Utc};
use serde::Serialize;
use sqlx::Row;
use uuid::Uuid;

use crate::{Store, Tx};

#[derive(Debug, Clone, Serialize)]
pub struct SsoConnection {
    pub id: Uuid,
    pub org_id: Uuid,
    pub issuer: String,
    pub client_id: String,
    #[serde(skip_serializing)]
    pub client_secret_sealed: Vec<u8>,
    pub status: String,
    pub required: bool,
    pub session_hours: i32,
    pub last_test_actor: Option<String>,
    pub last_test_at: Option<DateTime<Utc>>,
    pub last_success_at: Option<DateTime<Utc>>,
    pub last_failure_at: Option<DateTime<Utc>>,
    pub last_failure_reason: Option<String>,
    pub created_by: String,
    pub created_at: DateTime<Utc>,
    pub updated_by: String,
    pub updated_at: DateTime<Utc>,
}

macro_rules! conn_cols {
    () => {
        "id, org_id, issuer, client_id, client_secret_sealed, status, required, session_hours, \
         last_test_actor, last_test_at, last_success_at, last_failure_at, last_failure_reason, \
         created_by, created_at, updated_by, updated_at"
    };
}

fn conn(r: &sqlx::postgres::PgRow) -> SsoConnection {
    SsoConnection {
        id: r.get("id"),
        org_id: r.get("org_id"),
        issuer: r.get("issuer"),
        client_id: r.get("client_id"),
        client_secret_sealed: r.get("client_secret_sealed"),
        status: r.get("status"),
        required: r.get("required"),
        session_hours: r.get("session_hours"),
        last_test_actor: r.get("last_test_actor"),
        last_test_at: r.get("last_test_at"),
        last_success_at: r.get("last_success_at"),
        last_failure_at: r.get("last_failure_at"),
        last_failure_reason: r.get("last_failure_reason"),
        created_by: r.get("created_by"),
        created_at: r.get("created_at"),
        updated_by: r.get("updated_by"),
        updated_at: r.get("updated_at"),
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct SsoDomain {
    pub id: Uuid,
    pub connection_id: Uuid,
    pub domain: String,
    pub verify_token: String,
    pub verified_at: Option<DateTime<Utc>>,
    pub created_by: String,
    pub created_at: DateTime<Utc>,
}

macro_rules! domain_cols {
    () => {
        "id, connection_id, domain, verify_token, verified_at, created_by, created_at"
    };
}

fn domain(r: &sqlx::postgres::PgRow) -> SsoDomain {
    SsoDomain {
        id: r.get("id"),
        connection_id: r.get("connection_id"),
        domain: r.get("domain"),
        verify_token: r.get("verify_token"),
        verified_at: r.get("verified_at"),
        created_by: r.get("created_by"),
        created_at: r.get("created_at"),
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct SsoSubject {
    pub id: Uuid,
    pub connection_id: Uuid,
    pub person_id: Uuid,
    pub sub: String,
    pub bound_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SsoAttempt {
    pub id: Uuid,
    pub connection_id: Uuid,
    #[serde(skip_serializing)]
    pub state_hash: String,
    #[serde(skip_serializing)]
    pub nonce: String,
    #[serde(skip_serializing)]
    pub pkce_verifier_sealed: Vec<u8>,
    #[serde(skip_serializing)]
    pub browser_hash: String,
    pub return_to: String,
    pub is_test: bool,
    pub test_actor: Option<String>,
    pub email: Option<String>,
    pub outcome: Option<String>,
    pub created_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
    pub used_at: Option<DateTime<Utc>>,
}

macro_rules! attempt_cols {
    () => {
        "id, connection_id, state_hash, nonce, pkce_verifier_sealed, browser_hash, return_to, \
         is_test, test_actor, email, outcome, created_at, expires_at, used_at"
    };
}

fn attempt(r: &sqlx::postgres::PgRow) -> SsoAttempt {
    SsoAttempt {
        id: r.get("id"),
        connection_id: r.get("connection_id"),
        state_hash: r.get("state_hash"),
        nonce: r.get("nonce"),
        pkce_verifier_sealed: r.get("pkce_verifier_sealed"),
        browser_hash: r.get("browser_hash"),
        return_to: r.get("return_to"),
        is_test: r.get("is_test"),
        test_actor: r.get("test_actor"),
        email: r.get("email"),
        outcome: r.get("outcome"),
        created_at: r.get("created_at"),
        expires_at: r.get("expires_at"),
        used_at: r.get("used_at"),
    }
}

/// Serializes SSO configuration and domain changes within one company.
pub async fn lock_sso(tx: &mut Tx, org_id: Uuid) -> anyhow::Result<()> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('payvy.sso.' || $1::text, 0))")
        .bind(org_id)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// Syncs `sso_org_routes` and `sso_domain_routes` for this company inside the
/// active transaction. Domain routes exist ONLY for verified domains while the
/// connection is `active`.
async fn sync_routes(tx: &mut Tx, c: &SsoConnection) -> anyhow::Result<()> {
    sqlx::query(
        "INSERT INTO sso_org_routes (org_id, connection_id, status, required, session_hours)
         VALUES ($1, $2, $3, $4, $5)
         ON CONFLICT (org_id) DO UPDATE SET
           connection_id = EXCLUDED.connection_id,
           status = EXCLUDED.status,
           required = EXCLUDED.required,
           session_hours = EXCLUDED.session_hours",
    )
    .bind(c.org_id)
    .bind(c.id)
    .bind(&c.status)
    .bind(c.required)
    .bind(c.session_hours)
    .execute(&mut **tx)
    .await?;

    sqlx::query("DELETE FROM sso_domain_routes WHERE org_id = $1")
        .bind(c.org_id)
        .execute(&mut **tx)
        .await?;
    if c.status == "active" {
        sqlx::query(
            "INSERT INTO sso_domain_routes (domain, org_id, connection_id)
             SELECT domain, org_id, connection_id
               FROM sso_domains
              WHERE connection_id = $1 AND verified_at IS NOT NULL",
        )
        .bind(c.id)
        .execute(&mut **tx)
        .await?;
    }
    Ok(())
}

pub async fn get_connection(tx: &mut Tx) -> anyhow::Result<Option<SsoConnection>> {
    let row = sqlx::query(concat!(
        "SELECT ",
        conn_cols!(),
        " FROM sso_connections LIMIT 1"
    ))
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.as_ref().map(conn))
}

pub async fn get_connection_for_update(tx: &mut Tx) -> anyhow::Result<Option<SsoConnection>> {
    let row = sqlx::query(concat!(
        "SELECT ",
        conn_cols!(),
        " FROM sso_connections LIMIT 1 FOR UPDATE"
    ))
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.as_ref().map(conn))
}

#[allow(clippy::too_many_arguments)]
pub async fn insert_connection(
    tx: &mut Tx,
    id: Uuid,
    org_id: Uuid,
    issuer: &str,
    client_id: &str,
    client_secret_sealed: &[u8],
    actor: &str,
    now: DateTime<Utc>,
) -> anyhow::Result<SsoConnection> {
    let row = sqlx::query(concat!(
        "INSERT INTO sso_connections (
            id, org_id, issuer, client_id, client_secret_sealed, status, required,
            session_hours, created_by, created_at, updated_by, updated_at
         ) VALUES ($1, $2, $3, $4, $5, 'draft', false, 12, $6, $7, $6, $7)
         RETURNING ",
        conn_cols!()
    ))
    .bind(id)
    .bind(org_id)
    .bind(issuer)
    .bind(client_id)
    .bind(client_secret_sealed)
    .bind(actor)
    .bind(now)
    .fetch_one(&mut **tx)
    .await?;
    let c = conn(&row);
    sync_routes(tx, &c).await?;
    Ok(c)
}

/// Updates the existing connection to `draft` (re-configuration). If `clear_bindings`
/// is true (issuer or client_id changed), deletes every subject binding for it.
#[allow(clippy::too_many_arguments)]
pub async fn update_connection_config(
    tx: &mut Tx,
    id: Uuid,
    issuer: &str,
    client_id: &str,
    client_secret_sealed: &[u8],
    clear_bindings: bool,
    actor: &str,
    now: DateTime<Utc>,
) -> anyhow::Result<SsoConnection> {
    if clear_bindings {
        sqlx::query("DELETE FROM sso_subjects WHERE connection_id = $1")
            .bind(id)
            .execute(&mut **tx)
            .await?;
    }
    let row = sqlx::query(concat!(
        "UPDATE sso_connections
            SET issuer = $2,
                client_id = $3,
                client_secret_sealed = $4,
                status = 'draft',
                required = false,
                last_test_actor = NULL,
                last_test_at = NULL,
                updated_by = $5,
                updated_at = $6
          WHERE id = $1
          RETURNING ",
        conn_cols!()
    ))
    .bind(id)
    .bind(issuer)
    .bind(client_id)
    .bind(client_secret_sealed)
    .bind(actor)
    .bind(now)
    .fetch_one(&mut **tx)
    .await?;
    let c = conn(&row);
    sync_routes(tx, &c).await?;
    Ok(c)
}

pub async fn set_status(
    tx: &mut Tx,
    id: Uuid,
    status: &str,
    required: bool,
    actor: &str,
    now: DateTime<Utc>,
) -> anyhow::Result<SsoConnection> {
    let row = sqlx::query(concat!(
        "UPDATE sso_connections
            SET status = $2,
                required = $3,
                updated_by = $4,
                updated_at = $5
          WHERE id = $1
          RETURNING ",
        conn_cols!()
    ))
    .bind(id)
    .bind(status)
    .bind(required)
    .bind(actor)
    .bind(now)
    .fetch_one(&mut **tx)
    .await?;
    let c = conn(&row);
    sync_routes(tx, &c).await?;
    Ok(c)
}

pub async fn set_required(
    tx: &mut Tx,
    id: Uuid,
    required: bool,
    actor: &str,
    now: DateTime<Utc>,
) -> anyhow::Result<SsoConnection> {
    let row = sqlx::query(concat!(
        "UPDATE sso_connections
            SET required = $2,
                updated_by = $3,
                updated_at = $4
          WHERE id = $1
          RETURNING ",
        conn_cols!()
    ))
    .bind(id)
    .bind(required)
    .bind(actor)
    .bind(now)
    .fetch_one(&mut **tx)
    .await?;
    let c = conn(&row);
    sync_routes(tx, &c).await?;
    Ok(c)
}

pub async fn set_session_hours(
    tx: &mut Tx,
    id: Uuid,
    hours: i32,
    actor: &str,
    now: DateTime<Utc>,
) -> anyhow::Result<SsoConnection> {
    let row = sqlx::query(concat!(
        "UPDATE sso_connections
            SET session_hours = $2,
                updated_by = $3,
                updated_at = $4
          WHERE id = $1
          RETURNING ",
        conn_cols!()
    ))
    .bind(id)
    .bind(hours)
    .bind(actor)
    .bind(now)
    .fetch_one(&mut **tx)
    .await?;
    let c = conn(&row);
    sync_routes(tx, &c).await?;
    Ok(c)
}

pub async fn record_success(
    tx: &mut Tx,
    id: Uuid,
    is_test: bool,
    test_actor: Option<&str>,
    now: DateTime<Utc>,
) -> anyhow::Result<()> {
    if is_test {
        sqlx::query(
            "UPDATE sso_connections
                SET last_success_at = $2,
                    last_test_actor = $3,
                    last_test_at = $2
              WHERE id = $1",
        )
        .bind(id)
        .bind(now)
        .bind(test_actor)
        .execute(&mut **tx)
        .await?;
    } else {
        sqlx::query("UPDATE sso_connections SET last_success_at = $2 WHERE id = $1")
            .bind(id)
            .bind(now)
            .execute(&mut **tx)
            .await?;
    }
    Ok(())
}

pub async fn record_failure(
    tx: &mut Tx,
    id: Uuid,
    reason: &str,
    now: DateTime<Utc>,
) -> anyhow::Result<()> {
    sqlx::query(
        "UPDATE sso_connections
            SET last_failure_at = $2,
                last_failure_reason = $3
          WHERE id = $1",
    )
    .bind(id)
    .bind(now)
    .bind(reason)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Ends all active emailed-link sessions for an organization (called when
/// `sso.require { required: true }` is switched on).
pub async fn end_link_sessions(
    tx: &mut Tx,
    org_id: Uuid,
    now: DateTime<Utc>,
) -> anyhow::Result<u64> {
    let res = sqlx::query(
        "UPDATE sessions s
            SET ended_at = $2
           FROM people p
          WHERE s.person_id = p.id
            AND p.org_id = $1
            AND s.auth_method = 'link'
            AND s.ended_at IS NULL",
    )
    .bind(org_id)
    .bind(now)
    .execute(&mut **tx)
    .await?;
    Ok(res.rows_affected())
}

// ── Domains ─────────────────────────────────────────────────────────────────

pub async fn list_domains(tx: &mut Tx, connection_id: Uuid) -> anyhow::Result<Vec<SsoDomain>> {
    let rows = sqlx::query(concat!(
        "SELECT ",
        domain_cols!(),
        " FROM sso_domains WHERE connection_id = $1 ORDER BY domain ASC"
    ))
    .bind(connection_id)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.iter().map(domain).collect())
}

pub async fn get_domain(
    tx: &mut Tx,
    connection_id: Uuid,
    dom: &str,
) -> anyhow::Result<Option<SsoDomain>> {
    let row = sqlx::query(concat!(
        "SELECT ",
        domain_cols!(),
        " FROM sso_domains WHERE connection_id = $1 AND domain = $2"
    ))
    .bind(connection_id)
    .bind(dom)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.as_ref().map(domain))
}

#[allow(clippy::too_many_arguments)]
pub async fn insert_domain(
    tx: &mut Tx,
    id: Uuid,
    org_id: Uuid,
    connection_id: Uuid,
    dom: &str,
    verify_token: &str,
    actor: &str,
    now: DateTime<Utc>,
) -> anyhow::Result<SsoDomain> {
    let row = sqlx::query(concat!(
        "INSERT INTO sso_domains (id, org_id, connection_id, domain, verify_token, created_by, created_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7)
         RETURNING ",
        domain_cols!()
    ))
    .bind(id)
    .bind(org_id)
    .bind(connection_id)
    .bind(dom)
    .bind(verify_token)
    .bind(actor)
    .bind(now)
    .fetch_one(&mut **tx)
    .await?;
    Ok(domain(&row))
}

/// Marks a domain verified. Returns `Ok(None)` if another company has already
/// verified the same domain (unique index `sso_domains_verified_unique`).
pub async fn mark_domain_verified(
    tx: &mut Tx,
    c: &SsoConnection,
    dom: &str,
    now: DateTime<Utc>,
) -> anyhow::Result<Option<SsoDomain>> {
    sqlx::query("SAVEPOINT sso_verify_domain")
        .execute(&mut **tx)
        .await?;
    let res = sqlx::query(concat!(
        "UPDATE sso_domains
            SET verified_at = $3
          WHERE connection_id = $1 AND domain = $2
          RETURNING ",
        domain_cols!()
    ))
    .bind(c.id)
    .bind(dom)
    .bind(now)
    .fetch_one(&mut **tx)
    .await;
    let row = match res {
        Ok(r) => {
            sqlx::query("RELEASE SAVEPOINT sso_verify_domain")
                .execute(&mut **tx)
                .await?;
            r
        }
        Err(sqlx::Error::Database(db_err)) if db_err.code().as_deref() == Some("23505") => {
            sqlx::query("ROLLBACK TO SAVEPOINT sso_verify_domain")
                .execute(&mut **tx)
                .await?;
            sqlx::query("RELEASE SAVEPOINT sso_verify_domain")
                .execute(&mut **tx)
                .await?;
            return Ok(None);
        }
        Err(e) => return Err(e.into()),
    };
    sync_routes(tx, c).await?;
    Ok(Some(domain(&row)))
}

pub async fn delete_domain(tx: &mut Tx, c: &SsoConnection, dom: &str) -> anyhow::Result<bool> {
    let res = sqlx::query("DELETE FROM sso_domains WHERE connection_id = $1 AND domain = $2")
        .bind(c.id)
        .bind(dom)
        .execute(&mut **tx)
        .await?;
    if res.rows_affected() == 0 {
        return Ok(false);
    }
    sync_routes(tx, c).await?;
    Ok(true)
}

// ── Subject bindings ────────────────────────────────────────────────────────

pub enum SubjectCheck {
    Matched,
    Bound,
    Conflict,
}

/// Checks or records the `(connection_id, person_id) <-> sub` binding.
/// First sign-in binds the person to `sub` (if `sub` isn't already bound to
/// someone else in this connection); later sign-ins require exact match.
pub async fn check_or_bind_subject(
    tx: &mut Tx,
    org_id: Uuid,
    connection_id: Uuid,
    person_id: Uuid,
    sub: &str,
    now: DateTime<Utc>,
) -> anyhow::Result<SubjectCheck> {
    let existing_for_person: Option<String> = sqlx::query_scalar(
        "SELECT sub FROM sso_subjects WHERE connection_id = $1 AND person_id = $2 FOR UPDATE",
    )
    .bind(connection_id)
    .bind(person_id)
    .fetch_optional(&mut **tx)
    .await?;

    if let Some(existing) = existing_for_person {
        return Ok(if existing == sub {
            SubjectCheck::Matched
        } else {
            SubjectCheck::Conflict
        });
    }

    let existing_for_sub: Option<Uuid> = sqlx::query_scalar(
        "SELECT person_id FROM sso_subjects WHERE connection_id = $1 AND sub = $2 FOR UPDATE",
    )
    .bind(connection_id)
    .bind(sub)
    .fetch_optional(&mut **tx)
    .await?;
    if existing_for_sub.is_some() {
        return Ok(SubjectCheck::Conflict);
    }

    sqlx::query(
        "INSERT INTO sso_subjects (id, org_id, connection_id, person_id, sub, bound_at)
         VALUES ($1, $2, $3, $4, $5, $6)",
    )
    .bind(Uuid::new_v4())
    .bind(org_id)
    .bind(connection_id)
    .bind(person_id)
    .bind(sub)
    .bind(now)
    .execute(&mut **tx)
    .await?;
    Ok(SubjectCheck::Bound)
}

pub async fn reset_person_subject(
    tx: &mut Tx,
    connection_id: Uuid,
    person_id: Uuid,
) -> anyhow::Result<bool> {
    let res = sqlx::query("DELETE FROM sso_subjects WHERE connection_id = $1 AND person_id = $2")
        .bind(connection_id)
        .bind(person_id)
        .execute(&mut **tx)
        .await?;
    Ok(res.rows_affected() > 0)
}

pub async fn bound_person_ids(
    tx: &mut Tx,
    connection_id: Uuid,
) -> anyhow::Result<Vec<(Uuid, DateTime<Utc>)>> {
    let rows = sqlx::query("SELECT person_id, bound_at FROM sso_subjects WHERE connection_id = $1")
        .bind(connection_id)
        .fetch_all(&mut **tx)
        .await?;
    Ok(rows
        .iter()
        .map(|r| (r.get("person_id"), r.get("bound_at")))
        .collect())
}

// ── Attempts & history ──────────────────────────────────────────────────────

pub struct NewSsoAttempt<'a> {
    pub id: Uuid,
    pub org_id: Uuid,
    pub connection_id: Uuid,
    pub state_hash: &'a str,
    pub nonce: &'a str,
    pub pkce_verifier_sealed: &'a [u8],
    pub browser_hash: &'a str,
    pub return_to: &'a str,
    pub is_test: bool,
    pub test_actor: Option<&'a str>,
    pub email: Option<&'a str>,
    pub created_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
}

pub async fn insert_attempt(tx: &mut Tx, a: &NewSsoAttempt<'_>) -> anyhow::Result<()> {
    sqlx::query(
        "INSERT INTO sso_attempts (
            id, org_id, connection_id, state_hash, nonce, pkce_verifier_sealed, browser_hash,
            return_to, is_test, test_actor, email, created_at, expires_at
         ) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13)",
    )
    .bind(a.id)
    .bind(a.org_id)
    .bind(a.connection_id)
    .bind(a.state_hash)
    .bind(a.nonce)
    .bind(a.pkce_verifier_sealed)
    .bind(a.browser_hash)
    .bind(a.return_to)
    .bind(a.is_test)
    .bind(a.test_actor)
    .bind(a.email)
    .bind(a.created_at)
    .bind(a.expires_at)
    .execute(&mut **tx)
    .await?;

    sqlx::query(
        "INSERT INTO sso_attempt_routes (state_hash, org_id, expires_at)
         VALUES ($1, $2, $3)",
    )
    .bind(a.state_hash)
    .bind(a.org_id)
    .bind(a.expires_at)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Atomically locks and reads an attempt by `state_hash` inside an RLS-scoped tx.
pub async fn get_attempt_by_state_for_update(
    tx: &mut Tx,
    state_hash: &str,
) -> anyhow::Result<Option<SsoAttempt>> {
    let row = sqlx::query(concat!(
        "SELECT ",
        attempt_cols!(),
        " FROM sso_attempts WHERE state_hash = $1 FOR UPDATE"
    ))
    .bind(state_hash)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.as_ref().map(attempt))
}

pub async fn consume_attempt(
    tx: &mut Tx,
    attempt_id: Uuid,
    state_hash: &str,
    now: DateTime<Utc>,
) -> anyhow::Result<()> {
    sqlx::query("UPDATE sso_attempts SET used_at = $2 WHERE id = $1")
        .bind(attempt_id)
        .bind(now)
        .execute(&mut **tx)
        .await?;
    sqlx::query("DELETE FROM sso_attempt_routes WHERE state_hash = $1")
        .bind(state_hash)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

pub async fn finish_attempt(
    tx: &mut Tx,
    attempt_id: Uuid,
    outcome: &str,
    email: Option<&str>,
) -> anyhow::Result<()> {
    sqlx::query(
        "UPDATE sso_attempts
            SET outcome = $2,
                email = COALESCE($3, email)
          WHERE id = $1",
    )
    .bind(attempt_id)
    .bind(outcome)
    .bind(email)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Recent completed (or expired) SSO sign-in attempts for `sso.history`.
pub async fn list_history(tx: &mut Tx, limit: i64) -> anyhow::Result<Vec<SsoAttempt>> {
    let rows = sqlx::query(concat!(
        "SELECT ",
        attempt_cols!(),
        " FROM sso_attempts
          WHERE outcome IS NOT NULL
          ORDER BY created_at DESC
          LIMIT $1"
    ))
    .bind(limit)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.iter().map(attempt).collect())
}

// ── Narrow cross-company pre-auth routing lookups (Store methods) ───────────

#[derive(Debug, Clone)]
pub struct OrgRoute {
    pub org_id: Uuid,
    pub connection_id: Uuid,
    pub status: String,
    pub required: bool,
    pub session_hours: i32,
}

impl Store {
    /// Resolves a verified domain of an `active` SSO connection to `(org_id, connection_id)`.
    pub async fn sso_route_for_domain(&self, domain: &str) -> anyhow::Result<Option<(Uuid, Uuid)>> {
        let row =
            sqlx::query("SELECT org_id, connection_id FROM sso_domain_routes WHERE domain = $1")
                .bind(domain)
                .fetch_optional(&self.pool)
                .await?;
        Ok(row.map(|r| (r.get("org_id"), r.get("connection_id"))))
    }

    /// Resolves a connection UUID to its routing record (used by `/auth/sso/start?connection=<id>`).
    pub async fn sso_route_for_connection(
        &self,
        connection_id: Uuid,
    ) -> anyhow::Result<Option<OrgRoute>> {
        let row = sqlx::query(
            "SELECT org_id, connection_id, status, required, session_hours
               FROM sso_org_routes
              WHERE connection_id = $1",
        )
        .bind(connection_id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(|r| OrgRoute {
            org_id: r.get("org_id"),
            connection_id: r.get("connection_id"),
            status: r.get("status"),
            required: r.get("required"),
            session_hours: r.get("session_hours"),
        }))
    }

    /// Resolves an opaque `state_hash` to its `org_id` so the callback can open
    /// an RLS-scoped transaction on that company.
    pub async fn sso_org_for_attempt_state(
        &self,
        state_hash: &str,
    ) -> anyhow::Result<Option<Uuid>> {
        let org_id: Option<Uuid> =
            sqlx::query_scalar("SELECT org_id FROM sso_attempt_routes WHERE state_hash = $1")
                .bind(state_hash)
                .fetch_optional(&self.pool)
                .await?;
        Ok(org_id)
    }

    /// Creates an SSO-authenticated browser session for an existing active person
    /// in `org_id`.
    pub async fn insert_sso_session(
        &self,
        session_hash: &str,
        person_id: Uuid,
        connection_id: Uuid,
        at: DateTime<Utc>,
        expires_at: DateTime<Utc>,
    ) -> anyhow::Result<()> {
        sqlx::query(
            "INSERT INTO sessions (token_hash, person_id, created_at, expires_at, auth_method, sso_connection_id)
             VALUES ($1, $2, $3, $4, 'sso', $5)",
        )
        .bind(session_hash)
        .bind(person_id)
        .bind(at)
        .bind(expires_at)
        .bind(connection_id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }
}

/// Creates an SSO-authenticated browser session inside an active transaction.
pub async fn insert_sso_session_tx(
    tx: &mut Tx,
    session_hash: &str,
    person_id: Uuid,
    connection_id: Uuid,
    at: DateTime<Utc>,
    expires_at: DateTime<Utc>,
) -> anyhow::Result<()> {
    sqlx::query(
        "INSERT INTO sessions (token_hash, person_id, created_at, expires_at, auth_method, sso_connection_id)
         VALUES ($1, $2, $3, $4, 'sso', $5)",
    )
    .bind(session_hash)
    .bind(person_id)
    .bind(at)
    .bind(expires_at)
    .bind(connection_id)
    .execute(&mut **tx)
    .await?;
    Ok(())
}
