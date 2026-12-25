//! Shared OIDC sign-in and organisation directory storage (`suite_links`,
//! `suite_subjects`, `directory_webhook_events`) plus narrow pre-auth routing
//! tables (`suite_org_routes`, `suite_attempts`, `suite_choice_tickets`,
//! `suite_session_routes`, `suite_logout_jtis`).
//!
//! Tenant tables have forced RLS (`org_isolation`). Pre-auth routing tables
//! hold only opaque lookup keys or hashes.

use chrono::{DateTime, Utc};
use payvy_domain::permissions::Role;
use serde::Serialize;
use sqlx::Row;
use uuid::Uuid;

use crate::{
    NewPerson, Organization, Person, Store, Tx, append_event, insert_person, set_actor_roles,
};

#[derive(Debug, Clone, Serialize)]
pub struct SuiteLink {
    pub org_id: Uuid,
    pub directory_organisation_id: Uuid,
    pub issuer: String,
    pub disabled_at: Option<DateTime<Utc>>,
    pub disabled_reason: Option<String>,
    pub disabled_by: Option<String>,
    pub linked_by: String,
    pub linked_at: DateTime<Utc>,
    pub updated_by: String,
    pub updated_at: DateTime<Utc>,
}

impl SuiteLink {
    pub fn enforced(&self) -> bool {
        self.disabled_at.is_none()
    }
}

macro_rules! link_cols {
    () => {
        "org_id, directory_organisation_id, issuer, disabled_at, disabled_reason, \
         disabled_by, linked_by, linked_at, updated_by, updated_at"
    };
}

fn link_from(r: &sqlx::postgres::PgRow) -> SuiteLink {
    SuiteLink {
        org_id: r.get("org_id"),
        directory_organisation_id: r.get("directory_organisation_id"),
        issuer: r.get("issuer"),
        disabled_at: r.get("disabled_at"),
        disabled_reason: r.get("disabled_reason"),
        disabled_by: r.get("disabled_by"),
        linked_by: r.get("linked_by"),
        linked_at: r.get("linked_at"),
        updated_by: r.get("updated_by"),
        updated_at: r.get("updated_at"),
    }
}

#[derive(Debug, Clone)]
pub struct SuiteOrgRoute {
    pub org_id: Uuid,
    pub directory_organisation_id: Uuid,
    pub issuer: String,
    pub enforced: bool,
}

#[derive(Debug, Clone)]
pub struct SuiteAttempt {
    pub state_hash: String,
    pub nonce: String,
    pub pkce_verifier_sealed: Vec<u8>,
    pub browser_hash: String,
    pub return_to: String,
    pub target_org_id: Option<Uuid>,
    pub created_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
    pub used_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone)]
pub struct SuiteChoiceTicket {
    pub token_hash: String,
    pub issuer: String,
    pub sub: String,
    pub email: String,
    pub name: Option<String>,
    pub sid: Option<String>,
    pub return_to: String,
    pub created_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
    pub used_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone)]
pub struct BoundPersonSubject {
    pub person_id: Uuid,
    pub actor: String,
    pub sub: String,
    pub bound_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize)]
pub struct DirectorySuspension {
    pub person_id: Uuid,
    pub suspended_at: DateTime<Utc>,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct DirectoryNotice {
    pub org_id: Uuid,
    pub kind: String,
    pub subject_key: String,
    pub person_id: Option<Uuid>,
    pub details: serde_json::Value,
    pub first_seen_at: DateTime<Utc>,
    pub last_seen_at: DateTime<Utc>,
}

/// Serializes shared sign-in link and binding changes within one company.
pub async fn lock_suite(tx: &mut Tx, org_id: Uuid) -> anyhow::Result<()> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('payvy.suite.' || $1::text, 0))")
        .bind(org_id)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

async fn sync_org_route(tx: &mut Tx, l: &SuiteLink) -> anyhow::Result<()> {
    sqlx::query(
        "INSERT INTO suite_org_routes (org_id, directory_organisation_id, issuer, enforced)
         VALUES ($1, $2, $3, $4)
         ON CONFLICT (org_id) DO UPDATE SET
           directory_organisation_id = EXCLUDED.directory_organisation_id,
           issuer = EXCLUDED.issuer,
           enforced = EXCLUDED.enforced",
    )
    .bind(l.org_id)
    .bind(l.directory_organisation_id)
    .bind(&l.issuer)
    .bind(l.enforced())
    .execute(&mut **tx)
    .await?;
    Ok(())
}

pub async fn get_link(tx: &mut Tx) -> anyhow::Result<Option<SuiteLink>> {
    let row = sqlx::query(concat!(
        "SELECT ",
        link_cols!(),
        " FROM suite_links LIMIT 1"
    ))
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.as_ref().map(link_from))
}

pub async fn get_link_for_update(tx: &mut Tx) -> anyhow::Result<Option<SuiteLink>> {
    let row = sqlx::query(concat!(
        "SELECT ",
        link_cols!(),
        " FROM suite_links LIMIT 1 FOR UPDATE"
    ))
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.as_ref().map(link_from))
}

/// Inserts a company's directory link. Returns `Ok(None)` if `directory_organisation_id`
/// is already linked to another company (unique constraint violation).
pub async fn insert_link(
    tx: &mut Tx,
    org_id: Uuid,
    directory_organisation_id: Uuid,
    issuer: &str,
    actor: &str,
    now: DateTime<Utc>,
) -> anyhow::Result<Option<SuiteLink>> {
    sqlx::query("SAVEPOINT suite_insert_link")
        .execute(&mut **tx)
        .await?;
    let res = sqlx::query(concat!(
        "INSERT INTO suite_links (
            org_id, directory_organisation_id, issuer,
            linked_by, linked_at, updated_by, updated_at
         ) VALUES ($1, $2, $3, $4, $5, $4, $5)
         RETURNING ",
        link_cols!()
    ))
    .bind(org_id)
    .bind(directory_organisation_id)
    .bind(issuer)
    .bind(actor)
    .bind(now)
    .fetch_one(&mut **tx)
    .await;
    let row = match res {
        Ok(r) => {
            sqlx::query("RELEASE SAVEPOINT suite_insert_link")
                .execute(&mut **tx)
                .await?;
            r
        }
        Err(sqlx::Error::Database(db_err)) if db_err.code().as_deref() == Some("23505") => {
            sqlx::query("ROLLBACK TO SAVEPOINT suite_insert_link")
                .execute(&mut **tx)
                .await?;
            sqlx::query("RELEASE SAVEPOINT suite_insert_link")
                .execute(&mut **tx)
                .await?;
            return Ok(None);
        }
        Err(e) => return Err(e.into()),
    };
    let link = link_from(&row);
    sync_org_route(tx, &link).await?;
    Ok(Some(link))
}

/// Marks a company's shared sign-in link break-glass disabled (`enforced = false`),
/// allowing emailed sign-in links again.
pub async fn set_disabled(
    tx: &mut Tx,
    org_id: Uuid,
    reason: Option<&str>,
    by: &str,
    now: DateTime<Utc>,
) -> anyhow::Result<SuiteLink> {
    let row = sqlx::query(concat!(
        "UPDATE suite_links
            SET disabled_at = $2,
                disabled_reason = $3,
                disabled_by = $4,
                updated_by = $4,
                updated_at = $2
          WHERE org_id = $1
          RETURNING ",
        link_cols!()
    ))
    .bind(org_id)
    .bind(now)
    .bind(reason)
    .bind(by)
    .fetch_one(&mut **tx)
    .await?;
    let link = link_from(&row);
    sync_org_route(tx, &link).await?;
    Ok(link)
}

/// Re-enables shared sign-in enforcement (`enforced = true`), clearing break-glass.
pub async fn set_enabled(
    tx: &mut Tx,
    org_id: Uuid,
    by: &str,
    now: DateTime<Utc>,
) -> anyhow::Result<SuiteLink> {
    let row = sqlx::query(concat!(
        "UPDATE suite_links
            SET disabled_at = NULL,
                disabled_reason = NULL,
                disabled_by = NULL,
                updated_by = $2,
                updated_at = $3
          WHERE org_id = $1
          RETURNING ",
        link_cols!()
    ))
    .bind(org_id)
    .bind(by)
    .bind(now)
    .fetch_one(&mut **tx)
    .await?;
    let link = link_from(&row);
    sync_org_route(tx, &link).await?;
    Ok(link)
}

/// Ends all active emailed-link sessions in `org_id` that have no verified
/// shared sign-in subject attached, and promotes any caller session that has
/// `suite_sub` attached to `auth_method = 'suite'`.
pub async fn enforce_suite_sessions(
    tx: &mut Tx,
    org_id: Uuid,
    now: DateTime<Utc>,
) -> anyhow::Result<u64> {
    sqlx::query(
        "UPDATE sessions s
            SET auth_method = 'suite'
           FROM people p
          WHERE s.person_id = p.id
            AND p.org_id = $1
            AND s.auth_method = 'link'
            AND s.suite_sub IS NOT NULL
            AND s.ended_at IS NULL",
    )
    .bind(org_id)
    .execute(&mut **tx)
    .await?;

    let res = sqlx::query(
        "UPDATE sessions s
            SET ended_at = $2
           FROM people p
          WHERE s.person_id = p.id
            AND p.org_id = $1
            AND s.auth_method = 'link'
            AND s.ended_at IS NULL
            AND NOT EXISTS (
                SELECT 1 FROM actor_roles ar
                 WHERE ar.org_id = p.org_id
                   AND ar.actor = p.actor
                   AND ar.roles = ARRAY['vendor_owner']::text[]
            )",
    )
    .bind(org_id)
    .bind(now)
    .execute(&mut **tx)
    .await?;
    Ok(res.rows_affected())
}

// ── Per-company subject bindings ────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubjectCheck {
    Matched,
    Bound,
    Conflict,
}

/// Checks whether `(org_id, issuer, person_id)` is compatible with `sub`
/// without creating a binding yet (used when listing candidate companies).
/// Ignores any bindings belonging to removed people.
pub async fn preview_subject_check(
    tx: &mut Tx,
    org_id: Uuid,
    issuer: &str,
    person_id: Uuid,
    sub: &str,
) -> anyhow::Result<SubjectCheck> {
    let existing_for_person: Option<String> = sqlx::query_scalar(
        "SELECT ss.sub
           FROM suite_subjects ss
           JOIN people p ON p.id = ss.person_id
          WHERE ss.org_id = $1 AND ss.issuer = $2 AND ss.person_id = $3
            AND p.removed_at IS NULL",
    )
    .bind(org_id)
    .bind(issuer)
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
        "SELECT ss.person_id
           FROM suite_subjects ss
           JOIN people p ON p.id = ss.person_id
          WHERE ss.org_id = $1 AND ss.issuer = $2 AND ss.sub = $3
            AND p.removed_at IS NULL",
    )
    .bind(org_id)
    .bind(issuer)
    .bind(sub)
    .fetch_optional(&mut **tx)
    .await?;
    if existing_for_sub.is_some() {
        return Ok(SubjectCheck::Conflict);
    }
    Ok(SubjectCheck::Bound)
}

/// Checks or records the `(org_id, issuer, person_id) <-> sub` binding and
/// reports whether a `directory_suspensions` row was cleared as part of the bind.
pub async fn check_or_bind_subject_with_restore(
    tx: &mut Tx,
    org_id: Uuid,
    issuer: &str,
    person_id: Uuid,
    sub: &str,
    now: DateTime<Utc>,
) -> anyhow::Result<(SubjectCheck, bool)> {
    sqlx::query(
        "DELETE FROM suite_subjects ss
          USING people p
          WHERE ss.person_id = p.id
            AND ss.org_id = $1
            AND ss.issuer = $2
            AND (ss.sub = $3 OR ss.person_id = $4)
            AND p.removed_at IS NOT NULL",
    )
    .bind(org_id)
    .bind(issuer)
    .bind(sub)
    .bind(person_id)
    .execute(&mut **tx)
    .await?;

    let existing_for_person: Option<String> = sqlx::query_scalar(
        "SELECT sub FROM suite_subjects
          WHERE org_id = $1 AND issuer = $2 AND person_id = $3
          FOR UPDATE",
    )
    .bind(org_id)
    .bind(issuer)
    .bind(person_id)
    .fetch_optional(&mut **tx)
    .await?;

    if let Some(existing) = existing_for_person {
        if existing == sub {
            let res = sqlx::query(
                "DELETE FROM directory_suspensions WHERE org_id = $1 AND person_id = $2",
            )
            .bind(org_id)
            .bind(person_id)
            .execute(&mut **tx)
            .await?;
            return Ok((SubjectCheck::Matched, res.rows_affected() > 0));
        }
        return Ok((SubjectCheck::Conflict, false));
    }

    let existing_for_sub: Option<Uuid> = sqlx::query_scalar(
        "SELECT person_id FROM suite_subjects
          WHERE org_id = $1 AND issuer = $2 AND sub = $3
          FOR UPDATE",
    )
    .bind(org_id)
    .bind(issuer)
    .bind(sub)
    .fetch_optional(&mut **tx)
    .await?;
    if existing_for_sub.is_some() {
        return Ok((SubjectCheck::Conflict, false));
    }

    sqlx::query(
        "INSERT INTO suite_subjects (id, org_id, issuer, person_id, sub, bound_at)
         VALUES ($1, $2, $3, $4, $5, $6)",
    )
    .bind(Uuid::new_v4())
    .bind(org_id)
    .bind(issuer)
    .bind(person_id)
    .bind(sub)
    .bind(now)
    .execute(&mut **tx)
    .await?;
    let res = sqlx::query("DELETE FROM directory_suspensions WHERE org_id = $1 AND person_id = $2")
        .bind(org_id)
        .bind(person_id)
        .execute(&mut **tx)
        .await?;
    Ok((SubjectCheck::Bound, res.rows_affected() > 0))
}

/// Checks or records the `(org_id, issuer, person_id) <-> sub` binding.
/// First sign-in binds `person_id` to `sub` (if `sub` isn't already bound to
/// another active person in this company); later sign-ins require an exact
/// match. Any stale bindings belonging to removed people are cleared first so
/// leaving and rejoining never locks someone out.
pub async fn check_or_bind_subject(
    tx: &mut Tx,
    org_id: Uuid,
    issuer: &str,
    person_id: Uuid,
    sub: &str,
    now: DateTime<Utc>,
) -> anyhow::Result<SubjectCheck> {
    let (check, _) =
        check_or_bind_subject_with_restore(tx, org_id, issuer, person_id, sub, now).await?;
    Ok(check)
}

pub async fn reset_person_subject(
    tx: &mut Tx,
    org_id: Uuid,
    issuer: &str,
    person_id: Uuid,
) -> anyhow::Result<bool> {
    let res = sqlx::query(
        "DELETE FROM suite_subjects WHERE org_id = $1 AND issuer = $2 AND person_id = $3",
    )
    .bind(org_id)
    .bind(issuer)
    .bind(person_id)
    .execute(&mut **tx)
    .await?;
    Ok(res.rows_affected() > 0)
}

pub async fn subject_for_person(
    tx: &mut Tx,
    org_id: Uuid,
    issuer: &str,
    person_id: Uuid,
) -> anyhow::Result<Option<String>> {
    let sub: Option<String> = sqlx::query_scalar(
        "SELECT sub FROM suite_subjects WHERE org_id = $1 AND issuer = $2 AND person_id = $3",
    )
    .bind(org_id)
    .bind(issuer)
    .bind(person_id)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(sub)
}

pub async fn active_person_by_subject(
    tx: &mut Tx,
    org_id: Uuid,
    issuer: &str,
    sub: &str,
) -> anyhow::Result<Option<Person>> {
    let row = sqlx::query(
        "SELECT p.id, p.org_id, p.actor, p.email, p.name, p.created_at, p.created_by
           FROM suite_subjects ss
           JOIN people p ON p.id = ss.person_id
          WHERE ss.org_id = $1 AND ss.issuer = $2 AND ss.sub = $3
            AND p.removed_at IS NULL",
    )
    .bind(org_id)
    .bind(issuer)
    .bind(sub)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.map(|r| Person {
        id: r.get("id"),
        org_id: r.get("org_id"),
        actor: r.get("actor"),
        email: r.get("email"),
        name: r.get("name"),
        created_at: r.get("created_at"),
        created_by: r.get("created_by"),
    }))
}

pub async fn list_bound_active_people(
    tx: &mut Tx,
    org_id: Uuid,
    issuer: &str,
) -> anyhow::Result<Vec<BoundPersonSubject>> {
    let rows = sqlx::query(
        "SELECT ss.person_id, p.actor, ss.sub, ss.bound_at
           FROM suite_subjects ss
           JOIN people p ON p.id = ss.person_id
          WHERE ss.org_id = $1 AND ss.issuer = $2
            AND p.removed_at IS NULL
          ORDER BY p.actor ASC",
    )
    .bind(org_id)
    .bind(issuer)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows
        .iter()
        .map(|r| BoundPersonSubject {
            person_id: r.get("person_id"),
            actor: r.get("actor"),
            sub: r.get("sub"),
            bound_at: r.get("bound_at"),
        })
        .collect())
}

// ── Directory suspensions (unbound people not in the organisation) ──────────

/// Marks an active unbound person as suspended ("Not in the organisation").
/// Returns `true` on the initial state transition and `false` if already
/// recorded as suspended.
pub async fn record_directory_suspension(
    tx: &mut Tx,
    org_id: Uuid,
    person_id: Uuid,
    reason: &str,
    now: DateTime<Utc>,
) -> anyhow::Result<bool> {
    let res = sqlx::query(
        "INSERT INTO directory_suspensions (org_id, person_id, suspended_at, reason)
         VALUES ($1, $2, $3, $4)
         ON CONFLICT (org_id, person_id) DO NOTHING",
    )
    .bind(org_id)
    .bind(person_id)
    .bind(now)
    .bind(reason)
    .execute(&mut **tx)
    .await?;
    Ok(res.rows_affected() > 0)
}

/// Clears a person's directory suspension (when they bind or appear in the
/// directory member list). Returns `true` if a suspension row was removed.
pub async fn clear_directory_suspension(
    tx: &mut Tx,
    org_id: Uuid,
    person_id: Uuid,
) -> anyhow::Result<bool> {
    let res = sqlx::query("DELETE FROM directory_suspensions WHERE org_id = $1 AND person_id = $2")
        .bind(org_id)
        .bind(person_id)
        .execute(&mut **tx)
        .await?;
    Ok(res.rows_affected() > 0)
}

/// Returns `true` when `person_id` currently has a live directory suspension
/// in `org_id` (caller's transaction must be scoped to `org_id`).
pub async fn is_person_suspended(
    tx: &mut Tx,
    org_id: Uuid,
    person_id: Uuid,
) -> anyhow::Result<bool> {
    let suspended: bool = sqlx::query_scalar(
        "SELECT EXISTS (
             SELECT 1 FROM directory_suspensions
              WHERE org_id = $1 AND person_id = $2
         )",
    )
    .bind(org_id)
    .bind(person_id)
    .fetch_one(&mut **tx)
    .await?;
    Ok(suspended)
}

/// Lists all active (non-removed) people currently suspended as not in the
/// directory organisation.
pub async fn list_suspended_people(
    tx: &mut Tx,
    org_id: Uuid,
) -> anyhow::Result<Vec<DirectorySuspension>> {
    let rows = sqlx::query(
        "SELECT ds.person_id, ds.suspended_at, ds.reason
           FROM directory_suspensions ds
           JOIN people p ON p.id = ds.person_id
          WHERE ds.org_id = $1 AND p.removed_at IS NULL",
    )
    .bind(org_id)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows
        .iter()
        .map(|r| DirectorySuspension {
            person_id: r.get("person_id"),
            suspended_at: r.get("suspended_at"),
            reason: r.get("reason"),
        })
        .collect())
}

// ── Active directory notices (Waiting on you + once-per-state-change events) ──

/// Upserts an active directory notice. Returns `true` on the initial state
/// transition (inserted), and `false` when the notice was already active
/// (updated `details` and `last_seen_at` only).
#[allow(clippy::too_many_arguments)]
pub async fn upsert_directory_notice(
    tx: &mut Tx,
    org_id: Uuid,
    kind: &str,
    subject_key: &str,
    person_id: Option<Uuid>,
    details: &serde_json::Value,
    now: DateTime<Utc>,
) -> anyhow::Result<bool> {
    let inserted = sqlx::query(
        "INSERT INTO directory_notices (
            org_id, kind, subject_key, person_id, details, first_seen_at, last_seen_at
         ) VALUES ($1, $2, $3, $4, $5, $6, $6)
         ON CONFLICT (org_id, kind, subject_key) DO NOTHING",
    )
    .bind(org_id)
    .bind(kind)
    .bind(subject_key)
    .bind(person_id)
    .bind(details)
    .bind(now)
    .execute(&mut **tx)
    .await?;
    if inserted.rows_affected() > 0 {
        return Ok(true);
    }
    sqlx::query(
        "UPDATE directory_notices
            SET person_id = $4,
                details = $5,
                last_seen_at = $6
          WHERE org_id = $1 AND kind = $2 AND subject_key = $3",
    )
    .bind(org_id)
    .bind(kind)
    .bind(subject_key)
    .bind(person_id)
    .bind(details)
    .bind(now)
    .execute(&mut **tx)
    .await?;
    Ok(false)
}

pub async fn clear_directory_notice(
    tx: &mut Tx,
    org_id: Uuid,
    kind: &str,
    subject_key: &str,
) -> anyhow::Result<bool> {
    let res = sqlx::query(
        "DELETE FROM directory_notices
          WHERE org_id = $1 AND kind = $2 AND subject_key = $3",
    )
    .bind(org_id)
    .bind(kind)
    .bind(subject_key)
    .execute(&mut **tx)
    .await?;
    Ok(res.rows_affected() > 0)
}

pub async fn clear_directory_notices_of_kind(
    tx: &mut Tx,
    org_id: Uuid,
    kind: &str,
) -> anyhow::Result<u64> {
    let res = sqlx::query("DELETE FROM directory_notices WHERE org_id = $1 AND kind = $2")
        .bind(org_id)
        .bind(kind)
        .execute(&mut **tx)
        .await?;
    Ok(res.rows_affected())
}

pub async fn list_directory_notices(
    tx: &mut Tx,
    org_id: Uuid,
) -> anyhow::Result<Vec<DirectoryNotice>> {
    let rows = sqlx::query(
        "SELECT org_id, kind, subject_key, person_id, details, first_seen_at, last_seen_at
           FROM directory_notices
          WHERE org_id = $1
          ORDER BY first_seen_at ASC, kind ASC, subject_key ASC",
    )
    .bind(org_id)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows
        .iter()
        .map(|r| DirectoryNotice {
            org_id: r.get("org_id"),
            kind: r.get("kind"),
            subject_key: r.get("subject_key"),
            person_id: r.get("person_id"),
            details: r.get("details"),
            first_seen_at: r.get("first_seen_at"),
            last_seen_at: r.get("last_seen_at"),
        })
        .collect())
}

pub async fn get_directory_notice(
    tx: &mut Tx,
    org_id: Uuid,
    kind: &str,
    subject_key: &str,
) -> anyhow::Result<Option<DirectoryNotice>> {
    let row = sqlx::query(
        "SELECT org_id, kind, subject_key, person_id, details, first_seen_at, last_seen_at
           FROM directory_notices
          WHERE org_id = $1 AND kind = $2 AND subject_key = $3",
    )
    .bind(org_id)
    .bind(kind)
    .bind(subject_key)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.map(|r| DirectoryNotice {
        org_id: r.get("org_id"),
        kind: r.get("kind"),
        subject_key: r.get("subject_key"),
        person_id: r.get("person_id"),
        details: r.get("details"),
        first_seen_at: r.get("first_seen_at"),
        last_seen_at: r.get("last_seen_at"),
    }))
}

pub async fn list_directory_notices_of_kind(
    tx: &mut Tx,
    org_id: Uuid,
    kind: &str,
) -> anyhow::Result<Vec<DirectoryNotice>> {
    let rows = sqlx::query(
        "SELECT org_id, kind, subject_key, person_id, details, first_seen_at, last_seen_at
           FROM directory_notices
          WHERE org_id = $1 AND kind = $2
          ORDER BY first_seen_at ASC, subject_key ASC",
    )
    .bind(org_id)
    .bind(kind)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows
        .iter()
        .map(|r| DirectoryNotice {
            org_id: r.get("org_id"),
            kind: r.get("kind"),
            subject_key: r.get("subject_key"),
            person_id: r.get("person_id"),
            details: r.get("details"),
            first_seen_at: r.get("first_seen_at"),
            last_seen_at: r.get("last_seen_at"),
        })
        .collect())
}

// ── Pending directory role grants ───────────────────────────────────────────

#[derive(Debug, Clone, Serialize)]
pub struct DirectoryRoleGrant {
    pub id: Uuid,
    pub org_id: Uuid,
    pub directory_organisation_id: Uuid,
    pub issuer: String,
    pub email: String,
    pub name: String,
    pub actor: String,
    pub roles: Vec<Role>,
    pub granted_by: String,
    pub granted_at: DateTime<Utc>,
    pub invitation_id: Uuid,
    pub invitation_expires_at: DateTime<Utc>,
    pub last_invited_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub updated_by: String,
    pub cancelled_at: Option<DateTime<Utc>>,
    pub cancelled_by: Option<String>,
    pub applied_at: Option<DateTime<Utc>>,
    pub applied_person_id: Option<Uuid>,
}

pub struct NewDirectoryRoleGrant<'a> {
    pub id: Uuid,
    pub org_id: Uuid,
    pub directory_organisation_id: Uuid,
    pub issuer: &'a str,
    pub email: &'a str,
    pub name: &'a str,
    pub actor: &'a str,
    pub roles: &'a [Role],
    pub granted_by: &'a str,
    pub granted_at: DateTime<Utc>,
    pub invitation_id: Uuid,
    pub invitation_expires_at: DateTime<Utc>,
}

macro_rules! grant_cols {
    () => {
        "id, org_id, directory_organisation_id, issuer, email, name, actor, roles, \
         granted_by, granted_at, invitation_id, invitation_expires_at, last_invited_at, \
         updated_at, updated_by, cancelled_at, cancelled_by, applied_at, applied_person_id"
    };
}

fn grant_from(r: &sqlx::postgres::PgRow) -> anyhow::Result<DirectoryRoleGrant> {
    let raw_roles: Vec<String> = r.get("roles");
    let mut roles = Vec::with_capacity(raw_roles.len());
    for s in raw_roles {
        roles.push(serde_json::from_value(serde_json::Value::String(s))?);
    }
    roles.sort();
    Ok(DirectoryRoleGrant {
        id: r.get("id"),
        org_id: r.get("org_id"),
        directory_organisation_id: r.get("directory_organisation_id"),
        issuer: r.get("issuer"),
        email: r.get("email"),
        name: r.get("name"),
        actor: r.get("actor"),
        roles,
        granted_by: r.get("granted_by"),
        granted_at: r.get("granted_at"),
        invitation_id: r.get("invitation_id"),
        invitation_expires_at: r.get("invitation_expires_at"),
        last_invited_at: r.get("last_invited_at"),
        updated_at: r.get("updated_at"),
        updated_by: r.get("updated_by"),
        cancelled_at: r.get("cancelled_at"),
        cancelled_by: r.get("cancelled_by"),
        applied_at: r.get("applied_at"),
        applied_person_id: r.get("applied_person_id"),
    })
}

pub async fn insert_role_grant(
    tx: &mut Tx,
    g: &NewDirectoryRoleGrant<'_>,
) -> anyhow::Result<DirectoryRoleGrant> {
    let role_strs: Vec<&str> = g.roles.iter().map(|r| r.as_str()).collect();
    let row = sqlx::query(concat!(
        "INSERT INTO directory_role_grants (
            id, org_id, directory_organisation_id, issuer, email, name, actor, roles,
            granted_by, granted_at, invitation_id, invitation_expires_at, last_invited_at,
            updated_at, updated_by
         ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $10, $10, $9)
         RETURNING ",
        grant_cols!()
    ))
    .bind(g.id)
    .bind(g.org_id)
    .bind(g.directory_organisation_id)
    .bind(g.issuer)
    .bind(g.email)
    .bind(g.name)
    .bind(g.actor)
    .bind(&role_strs)
    .bind(g.granted_by)
    .bind(g.granted_at)
    .bind(g.invitation_id)
    .bind(g.invitation_expires_at)
    .fetch_one(&mut **tx)
    .await?;
    grant_from(&row)
}

pub async fn get_role_grant(
    tx: &mut Tx,
    org_id: Uuid,
    grant_id: Uuid,
) -> anyhow::Result<Option<DirectoryRoleGrant>> {
    let row = sqlx::query(concat!(
        "SELECT ",
        grant_cols!(),
        " FROM directory_role_grants
          WHERE org_id = $1 AND id = $2"
    ))
    .bind(org_id)
    .bind(grant_id)
    .fetch_optional(&mut **tx)
    .await?;
    row.as_ref().map(grant_from).transpose()
}

pub async fn get_role_grant_for_update(
    tx: &mut Tx,
    org_id: Uuid,
    grant_id: Uuid,
) -> anyhow::Result<Option<DirectoryRoleGrant>> {
    let row = sqlx::query(concat!(
        "SELECT ",
        grant_cols!(),
        " FROM directory_role_grants
          WHERE org_id = $1 AND id = $2
          FOR UPDATE"
    ))
    .bind(org_id)
    .bind(grant_id)
    .fetch_optional(&mut **tx)
    .await?;
    row.as_ref().map(grant_from).transpose()
}

pub async fn list_open_role_grants(
    tx: &mut Tx,
    org_id: Uuid,
) -> anyhow::Result<Vec<DirectoryRoleGrant>> {
    let rows = sqlx::query(concat!(
        "SELECT ",
        grant_cols!(),
        " FROM directory_role_grants
          WHERE org_id = $1 AND cancelled_at IS NULL AND applied_at IS NULL
          ORDER BY granted_at DESC, id DESC"
    ))
    .bind(org_id)
    .fetch_all(&mut **tx)
    .await?;
    rows.iter().map(grant_from).collect()
}

pub async fn list_open_role_grants_for_email(
    tx: &mut Tx,
    org_id: Uuid,
    email: &str,
) -> anyhow::Result<Vec<DirectoryRoleGrant>> {
    let email = email.trim().to_ascii_lowercase();
    let rows = sqlx::query(concat!(
        "SELECT ",
        grant_cols!(),
        " FROM directory_role_grants
          WHERE org_id = $1 AND email = $2
            AND cancelled_at IS NULL AND applied_at IS NULL
          ORDER BY granted_at DESC, id DESC"
    ))
    .bind(org_id)
    .bind(&email)
    .fetch_all(&mut **tx)
    .await?;
    rows.iter().map(grant_from).collect()
}

pub async fn update_role_grant_roles(
    tx: &mut Tx,
    org_id: Uuid,
    grant_id: Uuid,
    roles: &[Role],
    updated_by: &str,
    now: DateTime<Utc>,
) -> anyhow::Result<DirectoryRoleGrant> {
    let role_strs: Vec<&str> = roles.iter().map(|r| r.as_str()).collect();
    let row = sqlx::query(concat!(
        "UPDATE directory_role_grants
            SET roles = $3,
                updated_by = $4,
                updated_at = $5
          WHERE org_id = $1 AND id = $2
            AND cancelled_at IS NULL AND applied_at IS NULL
          RETURNING ",
        grant_cols!()
    ))
    .bind(org_id)
    .bind(grant_id)
    .bind(&role_strs)
    .bind(updated_by)
    .bind(now)
    .fetch_one(&mut **tx)
    .await?;
    grant_from(&row)
}

pub async fn update_role_grant_invitation(
    tx: &mut Tx,
    org_id: Uuid,
    grant_id: Uuid,
    invitation_id: Uuid,
    invitation_expires_at: DateTime<Utc>,
    updated_by: &str,
    now: DateTime<Utc>,
) -> anyhow::Result<DirectoryRoleGrant> {
    let row = sqlx::query(concat!(
        "UPDATE directory_role_grants
            SET invitation_id = $3,
                invitation_expires_at = $4,
                last_invited_at = $6,
                updated_by = $5,
                updated_at = $6
          WHERE org_id = $1 AND id = $2
            AND cancelled_at IS NULL AND applied_at IS NULL
          RETURNING ",
        grant_cols!()
    ))
    .bind(org_id)
    .bind(grant_id)
    .bind(invitation_id)
    .bind(invitation_expires_at)
    .bind(updated_by)
    .bind(now)
    .fetch_one(&mut **tx)
    .await?;
    grant_from(&row)
}

pub async fn cancel_role_grant(
    tx: &mut Tx,
    org_id: Uuid,
    grant_id: Uuid,
    cancelled_by: &str,
    now: DateTime<Utc>,
) -> anyhow::Result<bool> {
    let res = sqlx::query(
        "UPDATE directory_role_grants
            SET cancelled_at = $3,
                cancelled_by = $4,
                updated_at = $3,
                updated_by = $4
          WHERE org_id = $1 AND id = $2
            AND cancelled_at IS NULL AND applied_at IS NULL",
    )
    .bind(org_id)
    .bind(grant_id)
    .bind(now)
    .bind(cancelled_by)
    .execute(&mut **tx)
    .await?;
    Ok(res.rows_affected() > 0)
}

pub async fn mark_role_grant_applied(
    tx: &mut Tx,
    org_id: Uuid,
    grant_id: Uuid,
    person_id: Uuid,
    applied_by: &str,
    now: DateTime<Utc>,
) -> anyhow::Result<bool> {
    let res = sqlx::query(
        "UPDATE directory_role_grants
            SET applied_at = $4,
                applied_person_id = $3,
                updated_at = $4,
                updated_by = $5
          WHERE org_id = $1 AND id = $2
            AND cancelled_at IS NULL AND applied_at IS NULL",
    )
    .bind(org_id)
    .bind(grant_id)
    .bind(person_id)
    .bind(now)
    .bind(applied_by)
    .execute(&mut **tx)
    .await?;
    Ok(res.rows_affected() > 0)
}

pub async fn has_webhook_event(tx: &mut Tx, org_id: Uuid, event_id: &str) -> anyhow::Result<bool> {
    let exists: bool = sqlx::query_scalar(
        "SELECT EXISTS (
             SELECT 1 FROM directory_webhook_events
              WHERE org_id = $1 AND event_id = $2
         )",
    )
    .bind(org_id)
    .bind(event_id)
    .fetch_one(&mut **tx)
    .await?;
    Ok(exists)
}

// ── Webhook event deduplication ─────────────────────────────────────────────

/// Records a verified directory webhook event id inside an RLS-scoped transaction.
/// Returns `true` on the first delivery and `false` on a duplicate.
pub async fn record_webhook_event(
    tx: &mut Tx,
    org_id: Uuid,
    event_id: &str,
    event_type: &str,
    now: DateTime<Utc>,
) -> anyhow::Result<bool> {
    let res = sqlx::query(
        "INSERT INTO directory_webhook_events (org_id, event_id, event_type, received_at)
         VALUES ($1, $2, $3, $4)
         ON CONFLICT (org_id, event_id) DO NOTHING",
    )
    .bind(org_id)
    .bind(event_id)
    .bind(event_type)
    .bind(now)
    .execute(&mut **tx)
    .await?;
    Ok(res.rows_affected() > 0)
}

// ── Suite sessions inside a transaction ─────────────────────────────────────

#[allow(clippy::too_many_arguments)]
pub async fn insert_suite_session_tx(
    tx: &mut Tx,
    session_hash: &str,
    person_id: Uuid,
    suite_sub: &str,
    suite_sid: Option<&str>,
    issuer_sub_hash: &str,
    issuer_sid_hash: Option<&str>,
    at: DateTime<Utc>,
    expires_at: DateTime<Utc>,
) -> anyhow::Result<()> {
    sqlx::query(
        "INSERT INTO sessions (
            token_hash, person_id, created_at, expires_at, auth_method,
            sso_connection_id, suite_sub, suite_sid
         ) VALUES ($1, $2, $3, $4, 'suite', NULL, $5, $6)",
    )
    .bind(session_hash)
    .bind(person_id)
    .bind(at)
    .bind(expires_at)
    .bind(suite_sub)
    .bind(suite_sid)
    .execute(&mut **tx)
    .await?;

    sqlx::query(
        "INSERT INTO suite_session_routes (
            session_token_hash, issuer_sub_hash, issuer_sid_hash, expires_at
         ) VALUES ($1, $2, $3, $4)
         ON CONFLICT (session_token_hash) DO UPDATE SET
           issuer_sub_hash = EXCLUDED.issuer_sub_hash,
           issuer_sid_hash = EXCLUDED.issuer_sid_hash,
           expires_at = EXCLUDED.expires_at",
    )
    .bind(session_hash)
    .bind(issuer_sub_hash)
    .bind(issuer_sid_hash)
    .bind(expires_at)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

// ── New linked company creation ─────────────────────────────────────────────

pub struct CreateLinkedOrgInput<'a> {
    pub directory_organisation_id: Uuid,
    pub issuer: &'a str,
    pub org_name: &'a str,
    pub time_zone: &'a str,
    pub owner_sub: &'a str,
    pub owner_actor: &'a str,
    pub owner_email: &'a str,
    pub owner_name: &'a str,
    pub now: DateTime<Utc>,
}

#[derive(Debug, Clone)]
pub struct CreatedLinkedOrg {
    pub organization: Organization,
    pub admin: Person,
    pub link: SuiteLink,
}

#[derive(Debug, Clone)]
pub enum CreateLinkedOrgOutcome {
    Created(Box<CreatedLinkedOrg>),
    AlreadyLinked,
}

// ── Cross-company / pre-auth Store methods ──────────────────────────────────

pub struct NewSuiteAttempt<'a> {
    pub state_hash: &'a str,
    pub nonce: &'a str,
    pub pkce_verifier_sealed: &'a [u8],
    pub browser_hash: &'a str,
    pub return_to: &'a str,
    pub target_org_id: Option<Uuid>,
    pub created_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
}

pub struct NewSuiteChoiceTicket<'a> {
    pub token_hash: &'a str,
    pub issuer: &'a str,
    pub sub: &'a str,
    pub email: &'a str,
    pub name: Option<&'a str>,
    pub sid: Option<&'a str>,
    pub return_to: &'a str,
    pub created_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
}

impl Store {
    pub async fn suite_route_for_org(&self, org_id: Uuid) -> anyhow::Result<Option<SuiteOrgRoute>> {
        let row = sqlx::query(
            "SELECT org_id, directory_organisation_id, issuer, enforced
               FROM suite_org_routes
              WHERE org_id = $1",
        )
        .bind(org_id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(|r| SuiteOrgRoute {
            org_id: r.get("org_id"),
            directory_organisation_id: r.get("directory_organisation_id"),
            issuer: r.get("issuer"),
            enforced: r.get("enforced"),
        }))
    }

    pub async fn suite_route_for_directory_org(
        &self,
        directory_organisation_id: Uuid,
    ) -> anyhow::Result<Option<SuiteOrgRoute>> {
        let row = sqlx::query(
            "SELECT org_id, directory_organisation_id, issuer, enforced
               FROM suite_org_routes
              WHERE directory_organisation_id = $1",
        )
        .bind(directory_organisation_id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(|r| SuiteOrgRoute {
            org_id: r.get("org_id"),
            directory_organisation_id: r.get("directory_organisation_id"),
            issuer: r.get("issuer"),
            enforced: r.get("enforced"),
        }))
    }

    pub async fn suite_routes_for_directory_orgs(
        &self,
        issuer: &str,
        directory_org_ids: &[Uuid],
    ) -> anyhow::Result<Vec<SuiteOrgRoute>> {
        if directory_org_ids.is_empty() {
            return Ok(Vec::new());
        }
        let rows = sqlx::query(
            "SELECT org_id, directory_organisation_id, issuer, enforced
               FROM suite_org_routes
              WHERE issuer = $1 AND directory_organisation_id = ANY($2)",
        )
        .bind(issuer)
        .bind(directory_org_ids)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .iter()
            .map(|r| SuiteOrgRoute {
                org_id: r.get("org_id"),
                directory_organisation_id: r.get("directory_organisation_id"),
                issuer: r.get("issuer"),
                enforced: r.get("enforced"),
            })
            .collect())
    }

    pub async fn list_suite_routes_for_issuer(
        &self,
        issuer: &str,
    ) -> anyhow::Result<Vec<SuiteOrgRoute>> {
        let rows = sqlx::query(
            "SELECT org_id, directory_organisation_id, issuer, enforced
               FROM suite_org_routes
              WHERE issuer = $1
              ORDER BY org_id ASC",
        )
        .bind(issuer)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .iter()
            .map(|r| SuiteOrgRoute {
                org_id: r.get("org_id"),
                directory_organisation_id: r.get("directory_organisation_id"),
                issuer: r.get("issuer"),
                enforced: r.get("enforced"),
            })
            .collect())
    }

    /// Creates a new Payvy company linked to `directory_organisation_id` with
    /// the organisation owner as its first Admin, its `suite_links` row,
    /// `suite_org_routes` entry, subject binding, and audit events in one
    /// transaction. Rolls back when `preview` is true.
    pub async fn create_linked_organization(
        &self,
        input: &CreateLinkedOrgInput<'_>,
        preview: bool,
    ) -> anyhow::Result<CreateLinkedOrgOutcome> {
        let mut tx = self.pool.begin().await?;
        sqlx::query(
            "SELECT pg_advisory_xact_lock(hashtextextended('payvy.suite_create.' || $1::text, 0))",
        )
        .bind(input.directory_organisation_id)
        .execute(&mut *tx)
        .await?;

        let existing: Option<Uuid> = sqlx::query_scalar(
            "SELECT org_id FROM suite_org_routes WHERE directory_organisation_id = $1",
        )
        .bind(input.directory_organisation_id)
        .fetch_optional(&mut *tx)
        .await?;
        if existing.is_some() {
            tx.rollback().await?;
            return Ok(CreateLinkedOrgOutcome::AlreadyLinked);
        }

        let org_id = Uuid::new_v4();
        sqlx::query("SELECT set_config('payvy.org_id', $1, true)")
            .bind(org_id.to_string())
            .execute(&mut *tx)
            .await?;

        let org_row = sqlx::query(
            "INSERT INTO organizations (id, name, created_at, time_zone)
             VALUES ($1, $2, $3, $4)
             RETURNING id, name, time_zone, created_at",
        )
        .bind(org_id)
        .bind(input.org_name)
        .bind(input.now)
        .bind(input.time_zone)
        .fetch_one(&mut *tx)
        .await?;
        let organization = crate::organization_from(&org_row)?;

        let admin = insert_person(
            &mut tx,
            &NewPerson {
                org_id,
                actor: input.owner_actor,
                email: input.owner_email,
                name: input.owner_name,
                created_at: input.now,
                created_by: input.owner_actor,
            },
        )
        .await?
        .ok_or_else(|| {
            anyhow::anyhow!("new linked organization already had a conflicting person")
        })?;

        let admin_roles = vec![Role::Admin];
        set_actor_roles(&mut tx, org_id, &admin.actor, &admin_roles).await?;

        let Some(link) = insert_link(
            &mut tx,
            org_id,
            input.directory_organisation_id,
            input.issuer,
            &admin.actor,
            input.now,
        )
        .await?
        else {
            tx.rollback().await?;
            return Ok(CreateLinkedOrgOutcome::AlreadyLinked);
        };

        check_or_bind_subject(
            &mut tx,
            org_id,
            input.issuer,
            admin.id,
            input.owner_sub,
            input.now,
        )
        .await?;

        append_event(
            &mut tx,
            org_id,
            "org.created",
            Some(org_id),
            &admin.actor,
            &serde_json::json!({
                "name": organization.name,
                "time_zone": organization.time_zone,
                "admin_actor": admin.actor,
                "directory_organisation_id": input.directory_organisation_id,
            }),
            input.now,
        )
        .await?;
        append_event(
            &mut tx,
            org_id,
            "person.added",
            Some(admin.id),
            &admin.actor,
            &serde_json::json!({
                "actor": admin.actor,
                "email": admin.email,
                "name": admin.name,
                "roles": admin_roles,
            }),
            input.now,
        )
        .await?;
        append_event(
            &mut tx,
            org_id,
            "company.suite_linked",
            Some(org_id),
            &admin.actor,
            &serde_json::json!({
                "directory_organisation_id": input.directory_organisation_id,
                "issuer": input.issuer,
                "linked_by": admin.actor,
                "new_company": true,
            }),
            input.now,
        )
        .await?;

        if preview {
            tx.rollback().await?;
        } else {
            tx.commit().await?;
        }

        Ok(CreateLinkedOrgOutcome::Created(Box::new(
            CreatedLinkedOrg {
                organization,
                admin,
                link,
            },
        )))
    }

    pub async fn insert_suite_attempt(&self, a: &NewSuiteAttempt<'_>) -> anyhow::Result<()> {
        sqlx::query(
            "INSERT INTO suite_attempts (
                state_hash, nonce, pkce_verifier_sealed, browser_hash,
                return_to, target_org_id, created_at, expires_at
             ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
        )
        .bind(a.state_hash)
        .bind(a.nonce)
        .bind(a.pkce_verifier_sealed)
        .bind(a.browser_hash)
        .bind(a.return_to)
        .bind(a.target_org_id)
        .bind(a.created_at)
        .bind(a.expires_at)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Atomically locks, validates (unused, unexpired, matching browser_hash),
    /// and consumes a shared sign-in attempt before any outbound HTTP call.
    pub async fn consume_suite_attempt(
        &self,
        state_hash: &str,
        browser_hash: &str,
        now: DateTime<Utc>,
    ) -> anyhow::Result<Option<SuiteAttempt>> {
        let mut tx = self.pool.begin().await?;
        let row = sqlx::query(
            "SELECT state_hash, nonce, pkce_verifier_sealed, browser_hash, return_to,
                    target_org_id, created_at, expires_at, used_at
               FROM suite_attempts
              WHERE state_hash = $1
              FOR UPDATE",
        )
        .bind(state_hash)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(r) = row else {
            tx.rollback().await?;
            return Ok(None);
        };
        let attempt = SuiteAttempt {
            state_hash: r.get("state_hash"),
            nonce: r.get("nonce"),
            pkce_verifier_sealed: r.get("pkce_verifier_sealed"),
            browser_hash: r.get("browser_hash"),
            return_to: r.get("return_to"),
            target_org_id: r.get("target_org_id"),
            created_at: r.get("created_at"),
            expires_at: r.get("expires_at"),
            used_at: r.get("used_at"),
        };
        if attempt.used_at.is_some() || attempt.expires_at <= now {
            if attempt.used_at.is_none() {
                sqlx::query("UPDATE suite_attempts SET used_at = $2 WHERE state_hash = $1")
                    .bind(state_hash)
                    .bind(now)
                    .execute(&mut *tx)
                    .await?;
                tx.commit().await?;
            } else {
                tx.rollback().await?;
            }
            return Ok(None);
        }
        // Constant-time compare on equal-length hex SHA-256 digests.
        let eq = attempt.browser_hash.len() == browser_hash.len()
            && attempt
                .browser_hash
                .bytes()
                .zip(browser_hash.bytes())
                .fold(0u8, |acc, (a, b)| acc | (a ^ b))
                == 0;
        if !eq {
            tx.rollback().await?;
            return Ok(None);
        }
        sqlx::query("UPDATE suite_attempts SET used_at = $2 WHERE state_hash = $1")
            .bind(state_hash)
            .bind(now)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(Some(attempt))
    }

    pub async fn insert_suite_choice_ticket(
        &self,
        t: &NewSuiteChoiceTicket<'_>,
    ) -> anyhow::Result<()> {
        sqlx::query(
            "INSERT INTO suite_choice_tickets (
                token_hash, issuer, sub, email, name, sid, return_to, created_at, expires_at
             ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
        )
        .bind(t.token_hash)
        .bind(t.issuer)
        .bind(t.sub)
        .bind(t.email)
        .bind(t.name)
        .bind(t.sid)
        .bind(t.return_to)
        .bind(t.created_at)
        .bind(t.expires_at)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn peek_suite_choice_ticket(
        &self,
        token_hash: &str,
        now: DateTime<Utc>,
    ) -> anyhow::Result<Option<SuiteChoiceTicket>> {
        let row = sqlx::query(
            "SELECT token_hash, issuer, sub, email, name, sid, return_to,
                    created_at, expires_at, used_at
               FROM suite_choice_tickets
              WHERE token_hash = $1 AND used_at IS NULL AND expires_at > $2",
        )
        .bind(token_hash)
        .bind(now)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(|r| SuiteChoiceTicket {
            token_hash: r.get("token_hash"),
            issuer: r.get("issuer"),
            sub: r.get("sub"),
            email: r.get("email"),
            name: r.get("name"),
            sid: r.get("sid"),
            return_to: r.get("return_to"),
            created_at: r.get("created_at"),
            expires_at: r.get("expires_at"),
            used_at: r.get("used_at"),
        }))
    }

    /// Atomically consumes a single-use choice ticket for `issuer` before
    /// performing company selection or creation, so concurrent requests using
    /// the same ticket can never succeed twice.
    pub async fn take_suite_choice_ticket(
        &self,
        token_hash: &str,
        issuer: &str,
        now: DateTime<Utc>,
    ) -> anyhow::Result<Option<SuiteChoiceTicket>> {
        let row = sqlx::query(
            "UPDATE suite_choice_tickets
                SET used_at = $3
              WHERE token_hash = $1
                AND issuer = $2
                AND used_at IS NULL
                AND expires_at > $3
              RETURNING token_hash, issuer, sub, email, name, sid, return_to,
                        created_at, expires_at, used_at",
        )
        .bind(token_hash)
        .bind(issuer)
        .bind(now)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(|r| SuiteChoiceTicket {
            token_hash: r.get("token_hash"),
            issuer: r.get("issuer"),
            sub: r.get("sub"),
            email: r.get("email"),
            name: r.get("name"),
            sid: r.get("sid"),
            return_to: r.get("return_to"),
            created_at: r.get("created_at"),
            expires_at: r.get("expires_at"),
            used_at: r.get("used_at"),
        }))
    }

    pub async fn consume_suite_choice_ticket(
        &self,
        token_hash: &str,
        now: DateTime<Utc>,
    ) -> anyhow::Result<bool> {
        let res = sqlx::query(
            "UPDATE suite_choice_tickets
                SET used_at = $2
              WHERE token_hash = $1 AND used_at IS NULL AND expires_at > $2",
        )
        .bind(token_hash)
        .bind(now)
        .execute(&self.pool)
        .await?;
        Ok(res.rows_affected() > 0)
    }

    /// Attaches a verified shared sign-in `(sub, sid)` to an active session
    /// (used when an Admin verifies their directory identity from Settings to
    /// link an existing company) and records its logout routing entry.
    pub async fn attach_suite_identity_to_session(
        &self,
        session_hash: &str,
        suite_sub: &str,
        suite_sid: Option<&str>,
        issuer_sub_hash: &str,
        issuer_sid_hash: Option<&str>,
        now: DateTime<Utc>,
    ) -> anyhow::Result<bool> {
        let mut tx = self.pool.begin().await?;
        let expires_at: Option<DateTime<Utc>> = sqlx::query_scalar(
            "UPDATE sessions
                SET suite_sub = $2, suite_sid = $3
              WHERE token_hash = $1 AND ended_at IS NULL AND expires_at > $4
              RETURNING expires_at",
        )
        .bind(session_hash)
        .bind(suite_sub)
        .bind(suite_sid)
        .bind(now)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(expires_at) = expires_at else {
            tx.rollback().await?;
            return Ok(false);
        };
        sqlx::query(
            "INSERT INTO suite_session_routes (
                session_token_hash, issuer_sub_hash, issuer_sid_hash, expires_at
             ) VALUES ($1, $2, $3, $4)
             ON CONFLICT (session_token_hash) DO UPDATE SET
               issuer_sub_hash = EXCLUDED.issuer_sub_hash,
               issuer_sid_hash = EXCLUDED.issuer_sid_hash,
               expires_at = EXCLUDED.expires_at",
        )
        .bind(session_hash)
        .bind(issuer_sub_hash)
        .bind(issuer_sid_hash)
        .bind(expires_at)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(true)
    }

    /// Records a back-channel logout `jti_hash` in the replay cache and ends
    /// matching sessions across every company in one transaction.
    ///
    /// Returns `Ok(None)` when `jti_hash` was already seen (replay), or
    /// `Ok(Some(ended_count))` on first processing.
    pub async fn apply_backchannel_logout(
        &self,
        jti_hash: &str,
        jti_expires_at: DateTime<Utc>,
        issuer_sub_hash: Option<&str>,
        issuer_sid_hash: Option<&str>,
        now: DateTime<Utc>,
    ) -> anyhow::Result<Option<u64>> {
        let mut tx = self.pool.begin().await?;
        // Prune expired replay entries lazily so the table stays bounded.
        sqlx::query("DELETE FROM suite_logout_jtis WHERE expires_at <= $1")
            .bind(now)
            .execute(&mut *tx)
            .await?;

        let inserted = sqlx::query(
            "INSERT INTO suite_logout_jtis (jti_hash, expires_at)
             VALUES ($1, $2)
             ON CONFLICT (jti_hash) DO NOTHING",
        )
        .bind(jti_hash)
        .bind(jti_expires_at)
        .execute(&mut *tx)
        .await?;
        if inserted.rows_affected() == 0 {
            tx.rollback().await?;
            return Ok(None);
        }

        let hashes: Vec<String> = match (issuer_sub_hash, issuer_sid_hash) {
            (Some(sub_h), Some(sid_h)) => {
                sqlx::query_scalar(
                    "SELECT session_token_hash FROM suite_session_routes
                      WHERE issuer_sub_hash = $1 AND issuer_sid_hash = $2",
                )
                .bind(sub_h)
                .bind(sid_h)
                .fetch_all(&mut *tx)
                .await?
            }
            (None, Some(sid_h)) => {
                sqlx::query_scalar(
                    "SELECT session_token_hash FROM suite_session_routes
                      WHERE issuer_sid_hash = $1",
                )
                .bind(sid_h)
                .fetch_all(&mut *tx)
                .await?
            }
            (Some(sub_h), None) => {
                sqlx::query_scalar(
                    "SELECT session_token_hash FROM suite_session_routes
                      WHERE issuer_sub_hash = $1",
                )
                .bind(sub_h)
                .fetch_all(&mut *tx)
                .await?
            }
            (None, None) => Vec::new(),
        };

        let ended = if hashes.is_empty() {
            0
        } else {
            let res = sqlx::query(
                "UPDATE sessions SET ended_at = $2
                  WHERE token_hash = ANY($1) AND ended_at IS NULL",
            )
            .bind(&hashes)
            .bind(now)
            .execute(&mut *tx)
            .await?;
            sqlx::query("DELETE FROM suite_session_routes WHERE session_token_hash = ANY($1)")
                .bind(&hashes)
                .execute(&mut *tx)
                .await?;
            res.rows_affected()
        };

        tx.commit().await?;
        Ok(Some(ended))
    }
}
