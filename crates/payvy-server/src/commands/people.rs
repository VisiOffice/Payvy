//! Who can sign in to the web app. A person signs in with a link sent to
//! their email and acts as the actor of the same name.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Duration, Utc};
use payvy_domain::directory::{
    DirectoryError, EmailMatch, GrantState, InviteOutcome, SEAT_PREVIEW_ADDS_NOW,
    SEAT_PREVIEW_ADDS_ON_JOIN, SEAT_PREVIEW_NOT_REMOVED, derive_grant_state, grant_expires_at,
    has_company_role, is_expired_grant_visible, is_vendor_owner_only, match_single_email,
};
use payvy_store::{self as store, ActorKind, NewPerson, Person, Role, suite as suite_db};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::directory::{FetchMembersOutcome, fetch_all_members, fetch_all_members_cached};
use crate::{Actor, AppState};

use super::{CommandError, Cx, text};

/// Queued post-commit directory seat addition (always executed after `tx.commit()`
/// so no database lock is held across outbound HTTP).
#[derive(Debug, Clone)]
pub(crate) struct PendingSeatAdd {
    pub org_id: Uuid,
    pub directory_organisation_id: Uuid,
    pub person_id: Uuid,
    pub actor: String,
    pub name: String,
    pub email: String,
    pub sub: String,
    pub recorded_by: String,
}

/// Outbound directory pre-flight data gathered before opening a locked
/// transaction in `commands::run` (ensuring zero DB locks across outbound HTTP).
#[derive(Debug)]
pub(crate) enum Preflight {
    None,
    AddUpdateGrant,
    AddPreviewMember {
        sub: String,
    },
    AddPreviewGrant,
    AddAlreadyMember {
        directory_organisation_id: Uuid,
        issuer: String,
        sub: String,
    },
    AddInvited {
        directory_organisation_id: Uuid,
        issuer: String,
        invitation_id: Uuid,
        invitation_expires_at: DateTime<Utc>,
        email_sent: bool,
    },
    InvitePreviewGrant {
        grant_id: Uuid,
    },
    InviteGrantRechecked {
        grant_id: Uuid,
        directory_organisation_id: Uuid,
        issuer: String,
        outcome: InviteOutcome,
    },
    SetRolesMatchedSub(String),
}

fn map_invite_directory_error(err: DirectoryError) -> CommandError {
    match err {
        DirectoryError::Forbidden | DirectoryError::SignInRequired => CommandError::Forbidden(
            "only an organisation owner or admin can invite people to this company; sign in as an organisation owner or admin and try again".into(),
        ),
        DirectoryError::RateLimited => CommandError::RateLimited(
            "the organisation directory rate-limited invitations; wait a moment and try again".into(),
        ),
        DirectoryError::AppNotEnabled => {
            CommandError::Forbidden("Payvy is not enabled for this directory organisation".into())
        }
        DirectoryError::NotMember => CommandError::Forbidden(
            "only an organisation owner or admin can invite people to this company".into(),
        ),
        DirectoryError::Unauthorized => CommandError::Directory(
            "the organisation directory rejected this server's credentials".into(),
        ),
        DirectoryError::SeatRefused(_) => CommandError::Directory(
            "the organisation directory could not update seats for this organisation".into(),
        ),
        DirectoryError::Unavailable => {
            CommandError::Directory("the organisation directory is currently unavailable".into())
        }
    }
}

fn grant_view(g: &suite_db::DirectoryRoleGrant, now: DateTime<Utc>) -> Value {
    let state = derive_grant_state(g.granted_at, g.cancelled_at, g.applied_at, now);
    json!({
        "id": g.id,
        "email": g.email,
        "name": g.name,
        "actor": g.actor,
        "roles": g.roles,
        "granted_by": g.granted_by,
        "granted_at": g.granted_at,
        "expires_at": grant_expires_at(g.granted_at),
        "invitation_id": g.invitation_id,
        "invitation_expires_at": g.invitation_expires_at,
        "state": state,
    })
}

/// Prior attempt context passed to [`execute_post_commit_seat`] so retries can
/// update the right durable marker (`seat_pending` vs `seat_refused`) and track
/// 24-hour persistent-error backoff accurately.
#[derive(Debug, Clone, Copy)]
pub(crate) enum PriorSeatAttempt<'a> {
    /// Initial post-commit call or first-ever retry of an unattempted `seat_pending`.
    Fresh,
    /// Retrying a `seat_pending` marker that previously failed transiently.
    Pending {
        last_error: Option<&'a str>,
        first_failed_at: Option<DateTime<Utc>>,
    },
    /// Retrying a `seat_refused` notice that previously failed with `reason`.
    Refused { reason: &'a str },
}

fn directory_error_tag(err: &DirectoryError) -> &'static str {
    match err {
        DirectoryError::NotMember => "not_member",
        DirectoryError::AppNotEnabled => "app_not_enabled",
        DirectoryError::Unauthorized => "unauthorized",
        DirectoryError::SignInRequired => "signin_required",
        DirectoryError::Forbidden => "forbidden",
        DirectoryError::SeatRefused(r) => r.as_str(),
        DirectoryError::RateLimited => "rate_limited",
        DirectoryError::Unavailable => "unavailable",
    }
}

/// Writes a durable `seat_pending` marker inside the same transaction as any
/// role change or grant application that calls for `add_seat`. Cleared when
/// `add_seat` succeeds or is refused (becoming `seat_refused`), and retried by
/// hourly reconciliation if the post-commit call fails transiently or never
/// runs (e.g. process crash or unbound `person.set_roles` waiting to join).
pub(crate) async fn record_seat_pending_in_tx(
    tx: &mut store::Tx,
    org_id: Uuid,
    person: &Person,
    sub: Option<&str>,
    now: DateTime<Utc>,
) -> anyhow::Result<()> {
    let details = json!({
        "person_id": person.id,
        "actor": person.actor,
        "name": person.name,
        "email": person.email,
        "sub": sub,
        "last_error": Value::Null,
        "last_attempt_at": Value::Null,
        "first_failed_at": Value::Null,
        "same_reason_persisted": false,
    });
    suite_db::upsert_directory_notice(
        tx,
        org_id,
        "seat_pending",
        &person.id.to_string(),
        Some(person.id),
        &details,
        now,
    )
    .await?;
    Ok(())
}

/// Returns a [`PendingSeatAdd`] when `person` holds a company role and has an
/// open, never-attempted `seat_pending` marker (e.g. from `person.set_roles`
/// "when they join"). Already-attempted markers are left for the hourly
/// reconciliation worker so sign-in never blocks on a failing seat or resets
/// its backoff / 24-hour notice timer.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn pending_seat_for_person_in_tx(
    tx: &mut store::Tx,
    org_id: Uuid,
    directory_organisation_id: Uuid,
    person: &Person,
    roles: &[Role],
    sub: &str,
    recorded_by: &str,
) -> anyhow::Result<Option<PendingSeatAdd>> {
    if !has_company_role(roles) {
        return Ok(None);
    }
    let Some(notice) =
        suite_db::get_directory_notice(tx, org_id, "seat_pending", &person.id.to_string()).await?
    else {
        return Ok(None);
    };
    if !notice.details["last_attempt_at"].is_null() {
        return Ok(None);
    }
    Ok(Some(PendingSeatAdd {
        org_id,
        directory_organisation_id,
        person_id: person.id,
        actor: person.actor.clone(),
        name: person.name.clone(),
        email: person.email.clone(),
        sub: sub.to_owned(),
        recorded_by: recorded_by.to_owned(),
    }))
}

/// Outcome of matching a verified email to an active company person and
/// checking/recording their `(org_id, issuer, person_id) <-> sub` binding.
pub(crate) enum EmailBindOutcome {
    Bound {
        person: Person,
        roles: Vec<Role>,
        newly_bound: bool,
        restored_suspension: bool,
    },
    NotFound,
    Refused,
}

/// Single shared implementation of verified-email person lookup and subject
/// binding used by shared sign-in (`suite_auth.rs`), `member.joined` webhooks
/// (`directory_webhook.rs`), and hourly reconciliation (`directory_worker.rs`).
///
/// Enforces:
/// - `email_verified` is strictly `true`;
/// - exact single active person match by normalized email (`match_single_email`);
/// - non-empty active Payvy roles;
/// - when `require_unbound` is true, the matched person must have no existing `sub`;
/// - when `require_seat_pending` is true, the matched person must have an open
///   `seat_pending` marker;
/// - `sub` is not bound to any other active person (`check_or_bind_subject_with_restore`).
///
/// Logs and returns [`EmailBindOutcome::Refused`] on any violation.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn bind_person_by_verified_email_in_tx(
    tx: &mut store::Tx,
    org_id: Uuid,
    issuer: &str,
    email: &str,
    email_verified: bool,
    sub: &str,
    require_unbound: bool,
    require_seat_pending: bool,
    now: DateTime<Utc>,
) -> anyhow::Result<EmailBindOutcome> {
    if !email_verified {
        tracing::warn!(
            org = %org_id,
            "refusing directory subject bind: email is not verified"
        );
        return Ok(EmailBindOutcome::Refused);
    }
    let normalized = email.trim().to_ascii_lowercase();
    if normalized.is_empty() || sub.trim().is_empty() {
        tracing::warn!(
            org = %org_id,
            "refusing directory subject bind: empty email or sub"
        );
        return Ok(EmailBindOutcome::Refused);
    }
    let people = store::people_by_email_in_org(tx, org_id, &normalized).await?;
    let person = match match_single_email(people, &normalized, |p| &p.email) {
        EmailMatch::Matched(p) => p,
        EmailMatch::NotFound => return Ok(EmailBindOutcome::NotFound),
        EmailMatch::Ambiguous => {
            tracing::warn!(
                org = %org_id,
                "refusing directory subject bind: ambiguous email match among active people"
            );
            return Ok(EmailBindOutcome::Refused);
        }
    };
    let roles = store::actor_roles(tx, org_id, &person.actor).await?;
    if roles.is_empty() {
        tracing::warn!(
            org = %org_id,
            person = %person.id,
            "refusing directory subject bind: matched person has no active roles"
        );
        return Ok(EmailBindOutcome::Refused);
    }
    if require_unbound
        && suite_db::subject_for_person(tx, org_id, issuer, person.id)
            .await?
            .is_some()
    {
        tracing::warn!(
            org = %org_id,
            person = %person.id,
            "refusing directory subject bind: person already has a bound subject"
        );
        return Ok(EmailBindOutcome::Refused);
    }
    if require_seat_pending
        && suite_db::get_directory_notice(tx, org_id, "seat_pending", &person.id.to_string())
            .await?
            .is_none()
    {
        return Ok(EmailBindOutcome::NotFound);
    }
    match suite_db::check_or_bind_subject_with_restore(tx, org_id, issuer, person.id, sub, now)
        .await?
    {
        (suite_db::SubjectCheck::Matched, restored_suspension) => Ok(EmailBindOutcome::Bound {
            person,
            roles,
            newly_bound: false,
            restored_suspension,
        }),
        (suite_db::SubjectCheck::Bound, restored_suspension) => Ok(EmailBindOutcome::Bound {
            person,
            roles,
            newly_bound: true,
            restored_suspension,
        }),
        (suite_db::SubjectCheck::Conflict, _) => {
            tracing::warn!(
                org = %org_id,
                person = %person.id,
                "refusing directory subject bind: subject conflict"
            );
            Ok(EmailBindOutcome::Refused)
        }
    }
}

/// Re-checks in a short read transaction (always rolled back before HTTP) that
/// a paid seat is still owed for `pending`: the enforced link still matches,
/// the expected marker (`seat_pending` or `seat_refused`) still exists, the
/// person is still active with a company role, and their bound `sub` matches.
async fn seat_still_owed_before_http(
    state: &AppState,
    pending: &PendingSeatAdd,
    prior: PriorSeatAttempt<'_>,
) -> bool {
    let mut tx = match state.store.begin(pending.org_id).await {
        Ok(tx) => tx,
        Err(e) => {
            tracing::error!(
                org = %pending.org_id,
                person = %pending.person_id,
                "pre-HTTP seat re-check tx begin failed: {e:#}"
            );
            return false;
        }
    };
    let expected_kind = match prior {
        PriorSeatAttempt::Refused { .. } => "seat_refused",
        PriorSeatAttempt::Fresh | PriorSeatAttempt::Pending { .. } => "seat_pending",
    };
    let subject_key = pending.person_id.to_string();

    let owed = async {
        let Some(link) = suite_db::get_link(&mut tx).await? else {
            tracing::debug!(
                org = %pending.org_id,
                person = %pending.person_id,
                "skipping add_seat: directory link removed before HTTP call"
            );
            return Ok::<bool, anyhow::Error>(false);
        };
        if !link.enforced() || link.directory_organisation_id != pending.directory_organisation_id {
            tracing::debug!(
                org = %pending.org_id,
                person = %pending.person_id,
                "skipping add_seat: directory link disabled or changed before HTTP call"
            );
            return Ok(false);
        }
        if suite_db::get_directory_notice(&mut tx, pending.org_id, expected_kind, &subject_key)
            .await?
            .is_none()
        {
            tracing::debug!(
                org = %pending.org_id,
                person = %pending.person_id,
                marker = expected_kind,
                "skipping add_seat: seat marker cleared before HTTP call"
            );
            return Ok(false);
        }
        let Some(person) = store::people(&mut tx, pending.org_id)
            .await?
            .into_iter()
            .find(|p| p.id == pending.person_id)
        else {
            tracing::debug!(
                org = %pending.org_id,
                person = %pending.person_id,
                "skipping add_seat: person removed before HTTP call"
            );
            return Ok(false);
        };
        let roles = store::actor_roles(&mut tx, pending.org_id, &person.actor).await?;
        if !has_company_role(&roles) {
            tracing::debug!(
                org = %pending.org_id,
                person = %pending.person_id,
                "skipping add_seat: person no longer holds a company role before HTTP call"
            );
            return Ok(false);
        }
        let current_sub =
            suite_db::subject_for_person(&mut tx, pending.org_id, &link.issuer, pending.person_id)
                .await?;
        if current_sub.as_deref() != Some(pending.sub.as_str()) {
            tracing::debug!(
                org = %pending.org_id,
                person = %pending.person_id,
                "skipping add_seat: person subject binding changed before HTTP call"
            );
            return Ok(false);
        }
        Ok(true)
    }
    .await;

    let _ = tx.rollback().await;
    match owed {
        Ok(ok) => ok,
        Err(e) => {
            tracing::error!(
                org = %pending.org_id,
                person = %pending.person_id,
                "pre-HTTP seat re-check failed: {e:#}"
            );
            false
        }
    }
}

/// Calls `OrganisationDirectory::add_seat` outside any database transaction
/// (zero locks held) and records `person.seat_added` or `person.seat_refused`
/// (clearing `seat_pending` on success or refusal, or updating retry state on
/// transient failure) in a new transaction.
///
/// Returns `(seat_result_json, optional_emitted_event_kind)`.
pub(crate) async fn execute_post_commit_seat(
    state: &AppState,
    pending: PendingSeatAdd,
    prior: PriorSeatAttempt<'_>,
) -> Option<(Value, Option<String>)> {
    let dir = state.directory.as_deref()?;
    if !seat_still_owed_before_http(state, &pending, prior).await {
        return None;
    }
    let outcome = dir
        .add_seat(pending.directory_organisation_id, &pending.sub)
        .await;
    let now = (state.clock)();
    let subject_key = pending.person_id.to_string();

    let mut tx = match state.store.begin(pending.org_id).await {
        Ok(tx) => tx,
        Err(e) => {
            tracing::error!(org = %pending.org_id, person = %pending.person_id, "seat record tx begin failed: {e:#}");
            return None;
        }
    };

    let result = match outcome {
        Ok(seat) => {
            if let Err(e) = suite_db::clear_directory_notice(
                &mut tx,
                pending.org_id,
                "seat_pending",
                &subject_key,
            )
            .await
            {
                tracing::error!(org = %pending.org_id, "clear seat_pending notice failed: {e:#}");
                let _ = tx.rollback().await;
                return None;
            }
            if let Err(e) = suite_db::clear_directory_notice(
                &mut tx,
                pending.org_id,
                "seat_refused",
                &subject_key,
            )
            .await
            {
                tracing::error!(org = %pending.org_id, "clear seat_refused notice failed: {e:#}");
                let _ = tx.rollback().await;
                return None;
            }
            let payload = json!({
                "person_id": pending.person_id,
                "actor": pending.actor,
                "added": seat.added,
                "seat_count": seat.seat_count,
                "seats_used": seat.seats_used,
                "max_seats": seat.max_seats,
            });
            if let Err(e) = store::append_event(
                &mut tx,
                pending.org_id,
                "person.seat_added",
                Some(pending.person_id),
                &pending.recorded_by,
                &payload,
                now,
            )
            .await
            {
                tracing::error!(org = %pending.org_id, "append person.seat_added failed: {e:#}");
                let _ = tx.rollback().await;
                return None;
            }
            (
                json!({
                    "status": "added",
                    "added": seat.added,
                    "seat_count": seat.seat_count,
                    "seats_used": seat.seats_used,
                    "max_seats": seat.max_seats,
                }),
                Some("person.seat_added".to_owned()),
            )
        }
        Err(DirectoryError::SeatRefused(refusal)) => {
            let reason = refusal.as_str();
            let same_reason_persisted =
                matches!(prior, PriorSeatAttempt::Refused { reason: prev } if prev == reason);
            if let Err(e) = suite_db::clear_directory_notice(
                &mut tx,
                pending.org_id,
                "seat_pending",
                &subject_key,
            )
            .await
            {
                tracing::error!(org = %pending.org_id, "clear seat_pending on refusal failed: {e:#}");
                let _ = tx.rollback().await;
                return None;
            }
            let notice_details = json!({
                "person_id": pending.person_id,
                "actor": pending.actor,
                "name": pending.name,
                "email": pending.email,
                "sub": pending.sub,
                "reason": reason,
                "last_attempt_at": now,
                "same_reason_persisted": same_reason_persisted,
            });
            if let Err(e) = suite_db::upsert_directory_notice(
                &mut tx,
                pending.org_id,
                "seat_refused",
                &subject_key,
                Some(pending.person_id),
                &notice_details,
                now,
            )
            .await
            {
                tracing::error!(org = %pending.org_id, "upsert seat_refused notice failed: {e:#}");
                let _ = tx.rollback().await;
                return None;
            }
            // Deliberate exception to "every write appends an event": when a
            // retry gets the exact same refusal reason, we update only the
            // notice's retry-state (`last_attempt_at` / `same_reason_persisted`)
            // and emit no event so hourly retries never spam the event log.
            let event = if !same_reason_persisted {
                let payload = json!({
                    "person_id": pending.person_id,
                    "actor": pending.actor,
                    "reason": reason,
                });
                if let Err(e) = store::append_event(
                    &mut tx,
                    pending.org_id,
                    "person.seat_refused",
                    Some(pending.person_id),
                    &pending.recorded_by,
                    &payload,
                    now,
                )
                .await
                {
                    tracing::error!(org = %pending.org_id, "append person.seat_refused failed: {e:#}");
                    let _ = tx.rollback().await;
                    return None;
                }
                Some("person.seat_refused".to_owned())
            } else {
                None
            };
            (
                json!({
                    "status": "refused",
                    "reason": reason,
                }),
                event,
            )
        }
        Err(e) => {
            tracing::warn!(
                org = %pending.org_id,
                person = %pending.person_id,
                error = %e,
                "directory add_seat failed with non-refusal error; role stands"
            );
            // Notice-only retry-state update (deliberately emits no audit event):
            // records the transient attempt timestamp and backoff state so hourly
            // reconciliation retries durably without spamming the event log.
            match prior {
                PriorSeatAttempt::Refused { reason: prev } => {
                    let notice_details = json!({
                        "person_id": pending.person_id,
                        "actor": pending.actor,
                        "name": pending.name,
                        "email": pending.email,
                        "sub": pending.sub,
                        "reason": prev,
                        "last_attempt_at": now,
                        "same_reason_persisted": false,
                    });
                    let _ = suite_db::upsert_directory_notice(
                        &mut tx,
                        pending.org_id,
                        "seat_refused",
                        &subject_key,
                        Some(pending.person_id),
                        &notice_details,
                        now,
                    )
                    .await;
                }
                PriorSeatAttempt::Fresh | PriorSeatAttempt::Pending { .. } => {
                    let err_tag = directory_error_tag(&e);
                    let (same_reason_persisted, first_failed_at) = match prior {
                        PriorSeatAttempt::Pending {
                            last_error,
                            first_failed_at,
                        } => (last_error == Some(err_tag), first_failed_at.unwrap_or(now)),
                        _ => (false, now),
                    };
                    let notice_details = json!({
                        "person_id": pending.person_id,
                        "actor": pending.actor,
                        "name": pending.name,
                        "email": pending.email,
                        "sub": pending.sub,
                        "last_error": err_tag,
                        "last_attempt_at": now,
                        "first_failed_at": first_failed_at,
                        "same_reason_persisted": same_reason_persisted,
                    });
                    let _ = suite_db::upsert_directory_notice(
                        &mut tx,
                        pending.org_id,
                        "seat_pending",
                        &subject_key,
                        Some(pending.person_id),
                        &notice_details,
                        now,
                    )
                    .await;
                }
            }
            if let Err(ce) = tx.commit().await {
                tracing::error!(org = %pending.org_id, "commit transient seat retry timestamp failed: {ce:#}");
            }
            return None;
        }
    };

    if let Err(e) = tx.commit().await {
        tracing::error!(org = %pending.org_id, "commit seat record failed: {e:#}");
        return None;
    }
    Some(result)
}

/// Outcome of applying a live pending grant inside an RLS-scoped transaction.
pub(crate) struct AppliedGrant {
    pub person: Person,
    pub roles: Vec<Role>,
    pub grant_id: Uuid,
    pub pending_seat: Option<PendingSeatAdd>,
}

/// Applies the unique live, unexpired pending grant for `(org_id, email)`
/// inside `tx`, turning it into an active person with its roles, binding
/// `(org_id, issuer, person.id) <-> sub`, marking the grant applied, and
/// recording `person.added` with `via: "directory_grant"` and `grant_id`.
///
/// Idempotent: returns `Ok(None)` when no single live grant matches or when
/// the person / grant has already taken effect. Caller must hold `lock_roles`
/// and `lock_people` (or be inside a transaction that acquires them).
#[allow(clippy::too_many_arguments)]
pub(crate) async fn apply_pending_grant_in_tx(
    tx: &mut store::Tx,
    org_id: Uuid,
    directory_organisation_id: Uuid,
    issuer: &str,
    email: &str,
    sub: &str,
    fallback_name: Option<&str>,
    triggered_by: &str,
    now: DateTime<Utc>,
) -> anyhow::Result<Option<AppliedGrant>> {
    let email = email.trim().to_ascii_lowercase();
    if email.is_empty() {
        return Ok(None);
    }

    let open = suite_db::list_open_role_grants_for_email(tx, org_id, &email).await?;
    let mut live: Vec<suite_db::DirectoryRoleGrant> = open
        .into_iter()
        .filter(|g| {
            g.directory_organisation_id == directory_organisation_id
                && g.issuer == issuer
                && derive_grant_state(g.granted_at, g.cancelled_at, g.applied_at, now)
                    == GrantState::Pending
        })
        .collect();
    if live.len() != 1 {
        return Ok(None);
    }
    let grant = live.pop().unwrap();

    // Idempotency: if this subject or email already belongs to an active person
    // in this company, do not duplicate them.
    if suite_db::active_person_by_subject(tx, org_id, issuer, sub)
        .await?
        .is_some()
    {
        return Ok(None);
    }
    if !store::people_by_email_in_org(tx, org_id, &email)
        .await?
        .is_empty()
    {
        return Ok(None);
    }

    let actor = pick_available_actor(tx, org_id, &grant.actor, now).await?;
    let name = if !grant.name.trim().is_empty() {
        grant.name.clone()
    } else {
        fallback_name
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&actor)
            .to_owned()
    };

    let Some(person) = store::insert_person(
        tx,
        &NewPerson {
            org_id,
            actor: &actor,
            email: &email,
            name: &name,
            created_at: now,
            created_by: &grant.granted_by,
        },
    )
    .await?
    else {
        return Ok(None);
    };

    store::set_actor_roles(tx, org_id, &person.actor, &grant.roles).await?;
    if grant.roles.contains(&Role::Admin) && store::sign_in_admins(tx, org_id).await?.len() > 1 {
        suite_db::clear_directory_notices_of_kind(tx, org_id, "last_admin_removal_blocked").await?;
    }

    match suite_db::check_or_bind_subject(tx, org_id, issuer, person.id, sub, now).await? {
        suite_db::SubjectCheck::Matched | suite_db::SubjectCheck::Bound => {}
        suite_db::SubjectCheck::Conflict => {
            anyhow::bail!("subject conflict while applying directory role grant");
        }
    }

    if !suite_db::mark_role_grant_applied(tx, org_id, grant.id, person.id, triggered_by, now)
        .await?
    {
        return Ok(None);
    }

    store::append_event(
        tx,
        org_id,
        "person.added",
        Some(person.id),
        triggered_by,
        &json!({
            "actor": person.actor,
            "email": person.email,
            "name": person.name,
            "roles": grant.roles,
            "via": "directory_grant",
            "grant_id": grant.id,
            "granted_by": grant.granted_by,
        }),
        now,
    )
    .await?;

    let pending_seat = if has_company_role(&grant.roles) {
        record_seat_pending_in_tx(tx, org_id, &person, Some(sub), now).await?;
        Some(PendingSeatAdd {
            org_id,
            directory_organisation_id,
            person_id: person.id,
            actor: person.actor.clone(),
            name: person.name.clone(),
            email: person.email.clone(),
            sub: sub.to_owned(),
            recorded_by: triggered_by.to_owned(),
        })
    } else {
        None
    };

    Ok(Some(AppliedGrant {
        person,
        roles: grant.roles,
        grant_id: grant.id,
        pending_seat,
    }))
}

async fn pick_available_actor(
    tx: &mut store::Tx,
    org_id: Uuid,
    preferred: &str,
    now: DateTime<Utc>,
) -> anyhow::Result<String> {
    let base = if valid_actor(preferred) {
        preferred.to_owned()
    } else {
        "member".to_owned()
    };
    for suffix in 0..1000u32 {
        let candidate = if suffix == 0 {
            base.clone()
        } else {
            let tail = format!("-{}", suffix + 1);
            let max_prefix = 64usize.saturating_sub(tail.len());
            let prefix: String = base.chars().take(max_prefix).collect();
            format!("{prefix}{tail}")
        };
        if store::person_by_actor_in_org(tx, org_id, &candidate)
            .await?
            .is_none()
            && !store::has_live_agent_connection_actor(tx, org_id, &candidate, now).await?
        {
            return Ok(candidate);
        }
    }
    anyhow::bail!("could not allocate unique actor name for pending grant")
}

/// Runs outbound directory calls BEFORE `commands::run` opens its locked
/// transaction, so no database advisory lock is ever held across outbound HTTP.
pub(crate) async fn preflight(
    state: &AppState,
    actor: &Actor,
    command_name: &str,
    input: &Value,
    preview: bool,
) -> Result<Preflight, CommandError> {
    if !matches!(
        command_name,
        "person.add" | "person.invite" | "person.set_roles"
    ) {
        return Ok(Preflight::None);
    }
    let (Some(suite), Some(dir)) = (state.suite.as_deref(), state.directory.as_deref()) else {
        return Ok(Preflight::None);
    };
    let Some(route) = state.store.suite_route_for_org(actor.org_id).await? else {
        return Ok(Preflight::None);
    };
    if route.issuer != suite.issuer {
        return Ok(Preflight::None);
    }
    let Some(spec) = payvy_domain::commands::find(command_name) else {
        return Ok(Preflight::None);
    };

    match command_name {
        "person.add" => {
            let parsed: Add = serde_json::from_value(input.clone())
                .map_err(|e| CommandError::Invalid(e.to_string()))?;
            preflight_add(state, dir, &suite.issuer, actor, spec, parsed, preview).await
        }
        "person.invite" => {
            let parsed: Invite = serde_json::from_value(input.clone())
                .map_err(|e| CommandError::Invalid(e.to_string()))?;
            preflight_invite(state, dir, &suite.issuer, actor, spec, parsed, preview).await
        }
        "person.set_roles" => {
            let parsed: SetRoles = serde_json::from_value(input.clone())
                .map_err(|e| CommandError::Invalid(e.to_string()))?;
            preflight_set_roles(state, dir, &suite.issuer, actor, spec, parsed, preview).await
        }
        _ => Ok(Preflight::None),
    }
}

async fn check_admin_preflight(
    tx: &mut store::Tx,
    actor: &Actor,
    spec: &payvy_domain::commands::CommandSpec,
) -> Result<(), CommandError> {
    let roles = crate::permissions::roles(tx, actor).await?;
    if !crate::permissions::allowed(actor, &roles, spec) {
        return Err(CommandError::Forbidden(format!(
            "{} requires the {} role",
            spec.name,
            spec.permission.label()
        )));
    }
    Ok(())
}

async fn preflight_add(
    state: &AppState,
    dir: &dyn crate::directory::OrganisationDirectory,
    issuer: &str,
    actor: &Actor,
    spec: &payvy_domain::commands::CommandSpec,
    input: Add,
    preview: bool,
) -> Result<Preflight, CommandError> {
    let (email, _name, target_actor, roles) = parse_add_fields(&input)?;
    if !has_company_role(&roles) {
        return Ok(Preflight::None);
    }
    let now = (state.clock)();
    let mut tx = state.store.begin(actor.org_id).await?;
    check_admin_preflight(&mut tx, actor, spec).await?;
    let Some(link) = suite_db::get_link(&mut tx).await? else {
        let _ = tx.rollback().await;
        return Ok(Preflight::None);
    };
    if link.issuer != issuer || !link.enforced() {
        let _ = tx.rollback().await;
        return Ok(Preflight::None);
    }
    if store::has_live_agent_connection_actor(&mut tx, actor.org_id, &target_actor, now).await? {
        let _ = tx.rollback().await;
        return Err(CommandError::Conflict(format!(
            "{target_actor} is already used by an active agent connection; revoke it in Settings > Agents or pass a different actor"
        )));
    }
    if store::person_by_actor_in_org(&mut tx, actor.org_id, &target_actor)
        .await?
        .is_some()
        || !store::people_by_email_in_org(&mut tx, actor.org_id, &email)
            .await?
            .is_empty()
    {
        let _ = tx.rollback().await;
        return Err(CommandError::Conflict(format!(
            "someone here already signs in as {target_actor} or with {email}; pass a different actor, or person.remove them first"
        )));
    }
    let open_grants =
        suite_db::list_open_role_grants_for_email(&mut tx, actor.org_id, &email).await?;
    if let Some(existing) = open_grants.into_iter().find(|g| {
        derive_grant_state(g.granted_at, g.cancelled_at, g.applied_at, now) == GrantState::Pending
    }) {
        let _ = tx.rollback().await;
        if existing.roles == roles {
            return Err(CommandError::Conflict(
                "already invited with these roles".into(),
            ));
        }
        return Ok(Preflight::AddUpdateGrant);
    }

    // Inviting requires a bound Payvy Admin (`suite_subjects`) in this company
    // who is an organisation owner or admin.
    let inviter_sub =
        match store::person_by_actor_in_org(&mut tx, actor.org_id, &actor.name).await? {
            Some(p) => suite_db::subject_for_person(&mut tx, actor.org_id, issuer, p.id).await?,
            None => None,
        };
    let _ = tx.rollback().await;

    let Some(inviter_sub) = inviter_sub else {
        return Err(CommandError::Forbidden(
            "only an organisation owner or admin signed in through shared sign-in can invite people to this company".into(),
        ));
    };

    if preview {
        // Preview never sends an invitation or adds a seat; check directory
        // membership via the 60s cached member list to tell whether they're already a member.
        let members = match fetch_all_members_cached(
            dir,
            &state.membership_cache,
            actor.org_id,
            link.directory_organisation_id,
            now,
        )
        .await
        {
            FetchMembersOutcome::Members(m) => m,
            FetchMembersOutcome::AppNotEnabled => {
                return Err(CommandError::Forbidden(
                    "Payvy is not enabled for this directory organisation".into(),
                ));
            }
            FetchMembersOutcome::PagingError(_) => {
                return Err(CommandError::Directory(
                    "the organisation directory returned an incomplete member list; try again shortly".into(),
                ));
            }
            FetchMembersOutcome::DirectoryError(e) => return Err(map_invite_directory_error(e)),
        };
        let inviter_allowed = members
            .iter()
            .find(|m| m.sub == inviter_sub)
            .is_some_and(|m| m.role.can_invite());
        if !inviter_allowed {
            return Err(CommandError::Forbidden(
                "only an organisation owner or admin can invite people to this company; sign in as an organisation owner or admin and try again".into(),
            ));
        }
        return match match_single_email(members, &email, |m| &m.email) {
            EmailMatch::Matched(m) => Ok(Preflight::AddPreviewMember { sub: m.sub }),
            EmailMatch::NotFound | EmailMatch::Ambiguous => Ok(Preflight::AddPreviewGrant),
        };
    }

    let open_url = state
        .auth
        .as_ref()
        .map(|a| format!("{}/sign-in", a.public_url));
    match dir
        .invite_member(
            link.directory_organisation_id,
            &inviter_sub,
            &email,
            open_url.as_deref(),
        )
        .await
    {
        Ok(InviteOutcome::AlreadyMember { sub }) => Ok(Preflight::AddAlreadyMember {
            directory_organisation_id: link.directory_organisation_id,
            issuer: link.issuer,
            sub,
        }),
        Ok(InviteOutcome::Invited {
            invitation_id,
            expires_at,
            email_sent,
        }) => Ok(Preflight::AddInvited {
            directory_organisation_id: link.directory_organisation_id,
            issuer: link.issuer,
            invitation_id,
            invitation_expires_at: expires_at,
            email_sent,
        }),
        Err(e) => Err(map_invite_directory_error(e)),
    }
}

async fn preflight_invite(
    state: &AppState,
    dir: &dyn crate::directory::OrganisationDirectory,
    issuer: &str,
    actor: &Actor,
    spec: &payvy_domain::commands::CommandSpec,
    input: Invite,
    preview: bool,
) -> Result<Preflight, CommandError> {
    let now = (state.clock)();
    let mut tx = state.store.begin(actor.org_id).await?;
    check_admin_preflight(&mut tx, actor, spec).await?;
    let Some(link) = suite_db::get_link(&mut tx).await? else {
        let _ = tx.rollback().await;
        return Ok(Preflight::None);
    };
    if link.issuer != issuer || !link.enforced() {
        let _ = tx.rollback().await;
        return Ok(Preflight::None);
    }

    // Check if the input names an existing active person first.
    if input.grant_id.is_none() {
        let existing_person = if let Some(raw_actor) = input.actor.as_deref() {
            let a = raw_actor.trim().to_lowercase();
            store::person_by_actor_in_org(&mut tx, actor.org_id, &a).await?
        } else if let Some(raw_email) = input.email.as_deref() {
            let e = raw_email.trim().to_ascii_lowercase();
            store::people_by_email_in_org(&mut tx, actor.org_id, &e)
                .await?
                .into_iter()
                .next()
        } else {
            None
        };
        if let Some(p) = existing_person {
            let roles = store::actor_roles(&mut tx, actor.org_id, &p.actor).await?;
            let _ = tx.rollback().await;
            if is_vendor_owner_only(&roles) {
                return Ok(Preflight::None);
            }
            return Err(CommandError::Conflict(
                "this company uses shared sign-in; emailed sign-in links are off for company members".into(),
            ));
        }
    }

    // Look up a pending grant by grant_id, email, or actor.
    let target_grant = if let Some(gid) = input.grant_id {
        suite_db::get_role_grant(&mut tx, actor.org_id, gid).await?
    } else {
        let open = suite_db::list_open_role_grants(&mut tx, actor.org_id).await?;
        let needle_email = input
            .email
            .as_deref()
            .map(|s| s.trim().to_ascii_lowercase());
        let needle_actor = input
            .actor
            .as_deref()
            .map(|s| s.trim().to_ascii_lowercase());
        open.into_iter().find(|g| {
            needle_email.as_deref().is_some_and(|e| g.email == e)
                || needle_actor
                    .as_deref()
                    .is_some_and(|a| g.actor == a || g.email == a)
        })
    };

    let Some(grant) = target_grant else {
        let _ = tx.rollback().await;
        return Err(CommandError::NotFound("person or pending grant"));
    };
    match derive_grant_state(grant.granted_at, grant.cancelled_at, grant.applied_at, now) {
        GrantState::Pending => {}
        GrantState::Expired => {
            let _ = tx.rollback().await;
            return Err(CommandError::Conflict(
                "this pending grant has expired; add the person again to send a new invitation"
                    .into(),
            ));
        }
        GrantState::Cancelled => {
            let _ = tx.rollback().await;
            return Err(CommandError::Conflict(
                "this pending grant was cancelled".into(),
            ));
        }
        GrantState::Applied => {
            let _ = tx.rollback().await;
            return Err(CommandError::Conflict(
                "this pending grant has already taken effect".into(),
            ));
        }
    }

    if let Err(err) = check_grant_invite_throttle(&grant, now) {
        let _ = tx.rollback().await;
        return Err(err);
    }

    let inviter_sub =
        match store::person_by_actor_in_org(&mut tx, actor.org_id, &actor.name).await? {
            Some(p) => suite_db::subject_for_person(&mut tx, actor.org_id, issuer, p.id).await?,
            None => None,
        };
    let _ = tx.rollback().await;

    let Some(inviter_sub) = inviter_sub else {
        return Err(CommandError::Forbidden(
            "only an organisation owner or admin signed in through shared sign-in can check organisation invitations".into(),
        ));
    };

    if preview {
        return Ok(Preflight::InvitePreviewGrant { grant_id: grant.id });
    }

    let open_url = state
        .auth
        .as_ref()
        .map(|a| format!("{}/sign-in", a.public_url));
    let outcome = dir
        .invite_member(
            link.directory_organisation_id,
            &inviter_sub,
            &grant.email,
            open_url.as_deref(),
        )
        .await
        .map_err(map_invite_directory_error)?;

    Ok(Preflight::InviteGrantRechecked {
        grant_id: grant.id,
        directory_organisation_id: link.directory_organisation_id,
        issuer: link.issuer,
        outcome,
    })
}

async fn preflight_set_roles(
    state: &AppState,
    dir: &dyn crate::directory::OrganisationDirectory,
    issuer: &str,
    actor: &Actor,
    spec: &payvy_domain::commands::CommandSpec,
    input: SetRoles,
    preview: bool,
) -> Result<Preflight, CommandError> {
    let target_actor = input.actor.trim().to_lowercase();
    let new_roles = validate_roles(input.roles)?;
    if !has_company_role(&new_roles) {
        return Ok(Preflight::None);
    }
    let now = (state.clock)();
    let mut tx = state.store.begin(actor.org_id).await?;
    check_admin_preflight(&mut tx, actor, spec).await?;
    let Some(link) = suite_db::get_link(&mut tx).await? else {
        let _ = tx.rollback().await;
        return Ok(Preflight::None);
    };
    if link.issuer != issuer || !link.enforced() {
        let _ = tx.rollback().await;
        return Ok(Preflight::None);
    }
    let Some(person) = store::person_by_actor_in_org(&mut tx, actor.org_id, &target_actor).await?
    else {
        let _ = tx.rollback().await;
        return Ok(Preflight::None);
    };
    let before = store::actor_roles(&mut tx, actor.org_id, &person.actor).await?;
    if has_company_role(&before) {
        let _ = tx.rollback().await;
        return Ok(Preflight::None);
    }
    if suite_db::subject_for_person(&mut tx, actor.org_id, issuer, person.id)
        .await?
        .is_some()
    {
        let _ = tx.rollback().await;
        return Ok(Preflight::None);
    }
    let target_email = person.email.clone();
    let _ = tx.rollback().await;

    // Unbound person gaining their first company role: check if they're already
    // a member in the directory so we can bind their `sub` and add their seat.
    // Previews use the 60s per-company cache and surface rate-limit/outage errors;
    // commits always re-check live and fall back to durable `seat_pending` on outage.
    let outcome = if preview {
        fetch_all_members_cached(
            dir,
            &state.membership_cache,
            actor.org_id,
            link.directory_organisation_id,
            now,
        )
        .await
    } else {
        fetch_all_members(dir, link.directory_organisation_id).await
    };
    match outcome {
        FetchMembersOutcome::Members(members) => {
            if let EmailMatch::Matched(m) = match_single_email(members, &target_email, |m| &m.email)
            {
                return Ok(Preflight::SetRolesMatchedSub(m.sub));
            }
            Ok(Preflight::None)
        }
        FetchMembersOutcome::AppNotEnabled if preview => Err(CommandError::Forbidden(
            "Payvy is not enabled for this directory organisation".into(),
        )),
        FetchMembersOutcome::PagingError(_) if preview => Err(CommandError::Directory(
            "the organisation directory returned an incomplete member list; try again shortly"
                .into(),
        )),
        FetchMembersOutcome::DirectoryError(e) if preview => Err(map_invite_directory_error(e)),
        _ => Ok(Preflight::None),
    }
}

async fn require_matching_enforced_link(
    tx: &mut store::Tx,
    expected_directory_org_id: Uuid,
    expected_issuer: &str,
) -> Result<suite_db::SuiteLink, CommandError> {
    let Some(link) = suite_db::get_link_for_update(tx).await? else {
        return Err(CommandError::Conflict(
            "this company's directory link changed while this request was in flight; try again"
                .into(),
        ));
    };
    if !link.enforced() {
        return Err(CommandError::Conflict(
            "shared sign-in is disabled for this company; re-enable it or try again".into(),
        ));
    }
    if link.directory_organisation_id != expected_directory_org_id || link.issuer != expected_issuer
    {
        return Err(CommandError::Conflict(
            "this company's directory link changed while this request was in flight; try again"
                .into(),
        ));
    }
    Ok(link)
}

fn check_grant_invite_throttle(
    grant: &suite_db::DirectoryRoleGrant,
    now: DateTime<Utc>,
) -> Result<(), CommandError> {
    if now - grant.last_invited_at < Duration::minutes(INVITE_AGAIN_MINUTES) {
        return Err(CommandError::Conflict(format!(
            "{} was invited less than {INVITE_AGAIN_MINUTES} minutes ago; give the email a moment to arrive",
            grant.name
        )));
    }
    Ok(())
}

pub async fn list(cx: &mut Cx<'_>) -> Result<Value, CommandError> {
    let mut people = Vec::new();
    let access = store::people_access(&mut cx.tx, cx.org).await?;
    let suspended: HashMap<Uuid, suite_db::DirectorySuspension> =
        suite_db::list_suspended_people(&mut cx.tx, cx.org)
            .await?
            .into_iter()
            .map(|s| (s.person_id, s))
            .collect();
    for p in store::people(&mut cx.tx, cx.org).await? {
        let roles = store::actor_roles(&mut cx.tx, cx.org, &p.actor).await?;
        let mut row = json!(p);
        row["roles"] = json!(roles);
        if let Some(a) = access.iter().find(|a| a.person_id == p.id) {
            row["invited_at"] = json!(a.invited_at);
            row["invited_by"] = json!(a.invited_by);
            row["last_signed_in_at"] = json!(a.last_signed_in_at);
        }
        if let Some(s) = suspended.get(&p.id) {
            row["directory_status"] = json!("not_in_organisation");
            row["directory_suspended_at"] = json!(s.suspended_at);
        }
        people.push(row);
    }
    let linked = suite_db::get_link(&mut cx.tx).await?.is_some();
    if !linked {
        return Ok(json!({ "people": people }));
    }
    let open_grants = suite_db::list_open_role_grants(&mut cx.tx, cx.org).await?;
    let live_emails: HashSet<String> = open_grants
        .iter()
        .filter(|g| {
            derive_grant_state(g.granted_at, g.cancelled_at, g.applied_at, cx.now)
                == GrantState::Pending
        })
        .map(|g| g.email.clone())
        .collect();
    let mut pending_grants = Vec::new();
    let mut seen_expired_emails = HashSet::new();
    for g in &open_grants {
        match derive_grant_state(g.granted_at, g.cancelled_at, g.applied_at, cx.now) {
            GrantState::Pending => pending_grants.push(grant_view(g, cx.now)),
            GrantState::Expired => {
                if is_expired_grant_visible(g.granted_at, cx.now)
                    && !live_emails.contains(&g.email)
                    && seen_expired_emails.insert(g.email.clone())
                {
                    pending_grants.push(grant_view(g, cx.now));
                }
            }
            GrantState::Cancelled | GrantState::Applied => {}
        }
    }
    Ok(json!({
        "people": people,
        "pending_grants": pending_grants,
        "directory_linked": true,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Add {
    email: String,
    name: String,
    actor: Option<String>,
    roles: Option<Vec<Role>>,
    #[serde(default)]
    send_invitation: bool,
}

fn parse_add_fields(input: &Add) -> Result<(String, String, String, Vec<Role>), CommandError> {
    let roles = validate_roles(input.roles.clone().unwrap_or_else(|| vec![Role::ApClerk]))?;
    let email = input.email.trim().to_lowercase();
    let Some((local, domain)) = email.split_once('@') else {
        return Err(CommandError::Invalid("email needs an @".into()));
    };
    if local.is_empty() || domain.is_empty() || email.contains(char::is_whitespace) {
        return Err(CommandError::Invalid(format!(
            "{email} isn't an email address"
        )));
    }
    let name = text(Some(input.name.clone()))
        .ok_or_else(|| CommandError::Invalid("name can't be empty".into()))?;
    let actor = match text(input.actor.clone()) {
        Some(a) => a.to_lowercase(),
        None => local.split('+').next().unwrap_or(local).to_owned(),
    };
    if !valid_actor(&actor) {
        return Err(CommandError::Invalid(format!(
            "actor {actor:?} must be a-z 0-9 . _ - (up to 64), starting with a letter or digit; pass actor to choose one"
        )));
    }
    Ok((email, name, actor, roles))
}

pub(crate) fn valid_actor(a: &str) -> bool {
    let mut chars = a.chars();
    a.len() <= 64
        && chars
            .next()
            .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "._-".contains(c))
}

pub async fn add(cx: &mut Cx<'_>, input: Add) -> Result<Value, CommandError> {
    let (email, name, actor, roles) = parse_add_fields(&input)?;
    let preflight = std::mem::replace(&mut cx.people_preflight, Preflight::None);

    match preflight {
        Preflight::AddUpdateGrant => {
            store::lock_people(&mut cx.tx, cx.org).await?;
            let Some(link) = suite_db::get_link_for_update(&mut cx.tx).await? else {
                return Err(CommandError::Conflict(
                    "this company's directory link changed while this request was in flight; try again"
                        .into(),
                ));
            };
            if !link.enforced() {
                return Err(CommandError::Conflict(
                    "shared sign-in is disabled for this company; re-enable it or try again".into(),
                ));
            }
            let open =
                suite_db::list_open_role_grants_for_email(&mut cx.tx, cx.org, &email).await?;
            let existing = open
                .into_iter()
                .find(|g| {
                    derive_grant_state(g.granted_at, g.cancelled_at, g.applied_at, cx.now)
                        == GrantState::Pending
                })
                .ok_or(CommandError::NotFound("pending grant"))?;
            if existing.roles == roles {
                return Err(CommandError::Conflict(
                    "already invited with these roles".into(),
                ));
            }
            let updated = suite_db::update_role_grant_roles(
                &mut cx.tx,
                cx.org,
                existing.id,
                &roles,
                &cx.actor.name,
                cx.now,
            )
            .await?;
            cx.emit(
                "person.grant_updated",
                updated.id,
                json!({
                    "grant_id": updated.id,
                    "email": updated.email,
                    "from": existing.roles,
                    "to": updated.roles,
                }),
            )
            .await?;
            return Ok(json!({
                "pending_grant": grant_view(&updated, cx.now),
                "updated": true,
                "adds_paid_seat": true,
                "seat_note": SEAT_PREVIEW_ADDS_ON_JOIN,
                "next": "invited through your organisation; takes effect when they join",
            }));
        }
        Preflight::AddPreviewGrant => {
            if store::has_live_agent_connection_actor(&mut cx.tx, cx.org, &actor, cx.now).await? {
                return Err(CommandError::Conflict(format!(
                    "{actor} is already used by an active agent connection; revoke it in Settings > Agents or pass a different actor"
                )));
            }
            if store::person_by_actor_in_org(&mut cx.tx, cx.org, &actor)
                .await?
                .is_some()
                || !store::people_by_email_in_org(&mut cx.tx, cx.org, &email)
                    .await?
                    .is_empty()
            {
                return Err(CommandError::Conflict(format!(
                    "someone here already signs in as {actor} or with {email}; pass a different actor, or person.remove them first"
                )));
            }
            return Ok(json!({
                "pending_grant": {
                    "email": email,
                    "name": name,
                    "actor": actor,
                    "roles": roles,
                    "granted_by": cx.actor.name,
                    "granted_at": cx.now,
                    "expires_at": grant_expires_at(cx.now),
                    "state": GrantState::Pending,
                },
                "adds_paid_seat": true,
                "seat_note": SEAT_PREVIEW_ADDS_ON_JOIN,
                "next": "invited through your organisation; takes effect when they join",
            }));
        }
        Preflight::AddInvited {
            directory_organisation_id,
            issuer,
            invitation_id,
            invitation_expires_at,
            email_sent,
        } => {
            store::lock_people(&mut cx.tx, cx.org).await?;
            // Re-read the link inside the locked transaction so a concurrent
            // break-glass disable or link change between preflight and commit
            // cannot write a grant against a stale link.
            require_matching_enforced_link(&mut cx.tx, directory_organisation_id, &issuer).await?;
            if store::has_live_agent_connection_actor(&mut cx.tx, cx.org, &actor, cx.now).await? {
                return Err(CommandError::Conflict(format!(
                    "{actor} is already used by an active agent connection; revoke it in Settings > Agents or pass a different actor"
                )));
            }
            if store::person_by_actor_in_org(&mut cx.tx, cx.org, &actor)
                .await?
                .is_some()
                || !store::people_by_email_in_org(&mut cx.tx, cx.org, &email)
                    .await?
                    .is_empty()
            {
                return Err(CommandError::Conflict(format!(
                    "someone here already signs in as {actor} or with {email}; pass a different actor, or person.remove them first"
                )));
            }
            let open =
                suite_db::list_open_role_grants_for_email(&mut cx.tx, cx.org, &email).await?;
            if let Some(existing) = open.into_iter().find(|g| {
                derive_grant_state(g.granted_at, g.cancelled_at, g.applied_at, cx.now)
                    == GrantState::Pending
            }) {
                if existing.roles == roles {
                    return Err(CommandError::Conflict(
                        "already invited with these roles".into(),
                    ));
                }
                let updated = suite_db::update_role_grant_roles(
                    &mut cx.tx,
                    cx.org,
                    existing.id,
                    &roles,
                    &cx.actor.name,
                    cx.now,
                )
                .await?;
                cx.emit(
                    "person.grant_updated",
                    updated.id,
                    json!({
                        "grant_id": updated.id,
                        "email": updated.email,
                        "from": existing.roles,
                        "to": updated.roles,
                    }),
                )
                .await?;
                return Ok(json!({
                    "pending_grant": grant_view(&updated, cx.now),
                    "updated": true,
                    "adds_paid_seat": true,
                    "seat_note": SEAT_PREVIEW_ADDS_ON_JOIN,
                    "next": "invited through your organisation; takes effect when they join",
                }));
            }
            let grant = suite_db::insert_role_grant(
                &mut cx.tx,
                &suite_db::NewDirectoryRoleGrant {
                    id: Uuid::new_v4(),
                    org_id: cx.org,
                    directory_organisation_id,
                    issuer: &issuer,
                    email: &email,
                    name: &name,
                    actor: &actor,
                    roles: &roles,
                    granted_by: &cx.actor.name,
                    granted_at: cx.now,
                    invitation_id,
                    invitation_expires_at,
                },
            )
            .await?;
            cx.emit(
                "person.grant_created",
                grant.id,
                json!({
                    "grant_id": grant.id,
                    "email": grant.email,
                    "name": grant.name,
                    "actor": grant.actor,
                    "roles": grant.roles,
                    "directory_organisation_id": grant.directory_organisation_id,
                    "invitation_id": grant.invitation_id,
                    "invitation_expires_at": grant.invitation_expires_at,
                    "expires_at": grant_expires_at(grant.granted_at),
                    "email_sent": email_sent,
                }),
            )
            .await?;
            return Ok(json!({
                "pending_grant": grant_view(&grant, cx.now),
                "email_sent": email_sent,
                "adds_paid_seat": true,
                "seat_note": SEAT_PREVIEW_ADDS_ON_JOIN,
                "next": "invited through your organisation; takes effect when they join",
            }));
        }
        Preflight::AddPreviewMember { sub } => {
            let link = suite_db::get_link(&mut cx.tx)
                .await?
                .ok_or(CommandError::NotFound("suite link"))?;
            if !link.enforced() {
                return Err(CommandError::Conflict(
                    "shared sign-in is disabled for this company; re-enable it or try again".into(),
                ));
            }
            return add_linked_member_in_tx(
                cx,
                &email,
                &name,
                &actor,
                &roles,
                link.directory_organisation_id,
                &link.issuer,
                &sub,
            )
            .await;
        }
        Preflight::AddAlreadyMember {
            directory_organisation_id,
            issuer,
            sub,
        } => {
            return add_linked_member_in_tx(
                cx,
                &email,
                &name,
                &actor,
                &roles,
                directory_organisation_id,
                &issuer,
                &sub,
            )
            .await;
        }
        _ => {}
    }

    // Unlinked company or Vendor owner-only: exact existing behaviour (no directory calls).
    if store::has_live_agent_connection_actor(&mut cx.tx, cx.org, &actor, cx.now).await? {
        return Err(CommandError::Conflict(format!(
            "{actor} is already used by an active agent connection; revoke it in Settings > Agents or pass a different actor"
        )));
    }
    let person = store::insert_person(
        &mut cx.tx,
        &NewPerson {
            org_id: cx.org,
            actor: &actor,
            email: &email,
            name: &name,
            created_at: cx.now,
            created_by: &cx.actor.name,
        },
    )
    .await?
    .ok_or_else(|| {
        CommandError::Conflict(format!(
            "someone here already signs in as {actor} or with {email}; pass a different actor, or person.remove them first"
        ))
    })?;
    store::set_actor_roles(&mut cx.tx, cx.org, &actor, &roles).await?;
    if roles.contains(&Role::Admin) && store::sign_in_admins(&mut cx.tx, cx.org).await?.len() > 1 {
        suite_db::clear_directory_notices_of_kind(&mut cx.tx, cx.org, "last_admin_removal_blocked")
            .await?;
    }
    cx.emit(
        "person.added",
        person.id,
        json!({ "actor": person.actor, "email": person.email, "name": person.name, "roles": roles }),
    )
    .await?;
    let invitation = if input.send_invitation {
        Some(send_invitation(cx, &person, &roles).await?)
    } else {
        None
    };
    let mut person = json!(person);
    person["roles"] = json!(roles);
    Ok(json!({
        "person": person,
        "invitation": invitation,
        "next": match invitation {
            Some("sent") => "they were emailed how to sign in",
            _ => "they open the web app and ask for a sign-in link with this email",
        },
    }))
}

#[allow(clippy::too_many_arguments)]
async fn add_linked_member_in_tx(
    cx: &mut Cx<'_>,
    email: &str,
    name: &str,
    actor: &str,
    roles: &[Role],
    directory_organisation_id: Uuid,
    issuer: &str,
    sub: &str,
) -> Result<Value, CommandError> {
    store::lock_people(&mut cx.tx, cx.org).await?;
    // Re-read the link inside the locked transaction so a concurrent break-glass
    // disable or link change between preflight and commit is refused.
    require_matching_enforced_link(&mut cx.tx, directory_organisation_id, issuer).await?;
    if store::has_live_agent_connection_actor(&mut cx.tx, cx.org, actor, cx.now).await? {
        return Err(CommandError::Conflict(format!(
            "{actor} is already used by an active agent connection; revoke it in Settings > Agents or pass a different actor"
        )));
    }
    let person = store::insert_person(
        &mut cx.tx,
        &NewPerson {
            org_id: cx.org,
            actor,
            email,
            name,
            created_at: cx.now,
            created_by: &cx.actor.name,
        },
    )
    .await?
    .ok_or_else(|| {
        CommandError::Conflict(format!(
            "someone here already signs in as {actor} or with {email}; pass a different actor, or person.remove them first"
        ))
    })?;
    store::set_actor_roles(&mut cx.tx, cx.org, actor, roles).await?;
    if roles.contains(&Role::Admin) && store::sign_in_admins(&mut cx.tx, cx.org).await?.len() > 1 {
        suite_db::clear_directory_notices_of_kind(&mut cx.tx, cx.org, "last_admin_removal_blocked")
            .await?;
    }
    match suite_db::check_or_bind_subject(&mut cx.tx, cx.org, issuer, person.id, sub, cx.now)
        .await?
    {
        suite_db::SubjectCheck::Matched | suite_db::SubjectCheck::Bound => {}
        suite_db::SubjectCheck::Conflict => {
            return Err(CommandError::Conflict(
                "that directory account is already bound to another person in this company".into(),
            ));
        }
    }
    cx.emit(
        "person.added",
        person.id,
        json!({ "actor": person.actor, "email": person.email, "name": person.name, "roles": roles }),
    )
    .await?;

    if !cx.preview {
        record_seat_pending_in_tx(&mut cx.tx, cx.org, &person, Some(sub), cx.now).await?;
        cx.seat_after_commit = Some(PendingSeatAdd {
            org_id: cx.org,
            directory_organisation_id,
            person_id: person.id,
            actor: person.actor.clone(),
            name: person.name.clone(),
            email: person.email.clone(),
            sub: sub.to_owned(),
            recorded_by: cx.actor.name.clone(),
        });
    }

    let mut person_json = json!(person);
    person_json["roles"] = json!(roles);
    Ok(json!({
        "person": person_json,
        "invitation": null,
        "adds_paid_seat": true,
        "seat_note": SEAT_PREVIEW_ADDS_NOW,
        "next": "they sign in through your organisation's shared sign-in",
    }))
}

/// How long before the same person can be invited again.
const INVITE_AGAIN_MINUTES: i64 = 5;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Invite {
    #[serde(default)]
    actor: Option<String>,
    #[serde(default)]
    email: Option<String>,
    #[serde(default)]
    grant_id: Option<Uuid>,
}

/// Emails someone who can already sign in how to do it. It carries no
/// sign-in link: they ask for one with their address, as anyone does.
/// In a linked company, re-checks a pending directory grant and never sends
/// Payvy's own link email for company members.
pub async fn invite(cx: &mut Cx<'_>, input: Invite) -> Result<Value, CommandError> {
    let preflight = std::mem::replace(&mut cx.people_preflight, Preflight::None);
    match preflight {
        Preflight::InvitePreviewGrant { grant_id } => {
            let grant = suite_db::get_role_grant_for_update(&mut cx.tx, cx.org, grant_id)
                .await?
                .ok_or(CommandError::NotFound("pending grant"))?;
            check_grant_invite_throttle(&grant, cx.now)?;
            return Ok(json!({
                "grant_id": grant.id,
                "email": grant.email,
                "pending_grant": grant_view(&grant, cx.now),
                "message": "will re-check whether they have joined your organisation",
            }));
        }
        Preflight::InviteGrantRechecked {
            grant_id,
            directory_organisation_id,
            issuer,
            outcome,
        } => {
            store::lock_people(&mut cx.tx, cx.org).await?;
            require_matching_enforced_link(&mut cx.tx, directory_organisation_id, &issuer).await?;
            let grant = suite_db::get_role_grant_for_update(&mut cx.tx, cx.org, grant_id)
                .await?
                .ok_or(CommandError::NotFound("pending grant"))?;
            if derive_grant_state(
                grant.granted_at,
                grant.cancelled_at,
                grant.applied_at,
                cx.now,
            ) != GrantState::Pending
            {
                return Err(CommandError::Conflict(
                    "this pending grant is no longer active".into(),
                ));
            }
            check_grant_invite_throttle(&grant, cx.now)?;
            match outcome {
                InviteOutcome::AlreadyMember { sub } => {
                    let triggered_by = cx.actor.name.clone();
                    let applied = apply_pending_grant_in_tx(
                        &mut cx.tx,
                        cx.org,
                        directory_organisation_id,
                        &issuer,
                        &grant.email,
                        &sub,
                        Some(&grant.name),
                        &triggered_by,
                        cx.now,
                    )
                    .await?;
                    if let Some(applied) = applied {
                        cx.events.push("person.added".to_owned());
                        if !cx.preview {
                            cx.seat_after_commit = applied.pending_seat;
                        }
                        let mut person_json = json!(applied.person);
                        person_json["roles"] = json!(applied.roles);
                        return Ok(json!({
                            "joined": true,
                            "grant_id": applied.grant_id,
                            "email": grant.email,
                            "person": person_json,
                            "adds_paid_seat": has_company_role(&applied.roles),
                        }));
                    }
                    return Ok(json!({
                        "joined": true,
                        "grant_id": grant.id,
                        "email": grant.email,
                    }));
                }
                InviteOutcome::Invited {
                    invitation_id,
                    expires_at,
                    email_sent,
                } => {
                    let updated = suite_db::update_role_grant_invitation(
                        &mut cx.tx,
                        cx.org,
                        grant.id,
                        invitation_id,
                        expires_at,
                        &cx.actor.name,
                        cx.now,
                    )
                    .await?;
                    cx.emit(
                        "person.grant_checked",
                        updated.id,
                        json!({
                            "grant_id": updated.id,
                            "email": updated.email,
                            "joined": false,
                            "email_sent": email_sent,
                            "invitation_id": invitation_id,
                            "invitation_expires_at": expires_at,
                        }),
                    )
                    .await?;
                    return Ok(json!({
                        "joined": false,
                        "grant_id": updated.id,
                        "email": updated.email,
                        "email_sent": email_sent,
                        "invitation_id": invitation_id,
                        "invitation_expires_at": expires_at,
                        "pending_grant": grant_view(&updated, cx.now),
                        "message": if email_sent {
                            "they haven't joined yet; a fresh organisation invitation was sent"
                        } else {
                            "they haven't joined yet; their organisation invitation is still pending"
                        },
                    }));
                }
            }
        }
        _ => {}
    }

    let actor = input
        .actor
        .as_deref()
        .map(|s| s.trim().to_lowercase())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| CommandError::Invalid("actor is required".into()))?;
    let (person, invited_at) = store::person_for_invitation(&mut cx.tx, cx.org, &actor)
        .await?
        .ok_or(CommandError::NotFound("person"))?;
    let roles = store::actor_roles(&mut cx.tx, cx.org, &person.actor).await?;
    if suite_db::get_link(&mut cx.tx).await?.is_some() && !is_vendor_owner_only(&roles) {
        return Err(CommandError::Conflict(
            "this company uses shared sign-in; emailed sign-in links are off for company members"
                .into(),
        ));
    }
    if cx.auth.is_none() {
        return Err(CommandError::Conflict(
            "this server sends no email (PAYVY_PUBLIC_URL is not set); tell them to open the web app and enter their address".into(),
        ));
    }
    if let Some(at) = invited_at
        && cx.now - at < Duration::minutes(INVITE_AGAIN_MINUTES)
    {
        return Err(CommandError::Conflict(format!(
            "{} was invited less than {INVITE_AGAIN_MINUTES} minutes ago; give the email a moment to arrive",
            person.name
        )));
    }
    let invitation = send_invitation(cx, &person, &roles).await?;
    Ok(json!({
        "invited": person.actor,
        "email": person.email,
        "invitation": invitation,
        "invited_at": cx.now,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GrantCancel {
    grant_id: Uuid,
}

/// Cancels a live pending directory role grant in a linked company.
/// Does not withdraw the upstream directory invitation.
pub async fn grant_cancel(cx: &mut Cx<'_>, input: GrantCancel) -> Result<Value, CommandError> {
    let grant = suite_db::get_role_grant_for_update(&mut cx.tx, cx.org, input.grant_id)
        .await?
        .ok_or(CommandError::NotFound("pending grant"))?;
    match derive_grant_state(
        grant.granted_at,
        grant.cancelled_at,
        grant.applied_at,
        cx.now,
    ) {
        GrantState::Pending => {}
        GrantState::Cancelled => {
            return Err(CommandError::Conflict(
                "this pending grant is already cancelled".into(),
            ));
        }
        GrantState::Expired => {
            return Err(CommandError::Conflict(
                "this pending grant has already expired".into(),
            ));
        }
        GrantState::Applied => {
            return Err(CommandError::Conflict(
                "this pending grant has already taken effect".into(),
            ));
        }
    }
    suite_db::cancel_role_grant(&mut cx.tx, cx.org, grant.id, &cx.actor.name, cx.now).await?;
    cx.emit(
        "person.grant_cancelled",
        grant.id,
        json!({
            "grant_id": grant.id,
            "email": grant.email,
            "actor": grant.actor,
            "roles": grant.roles,
        }),
    )
    .await?;
    Ok(json!({
        "cancelled": true,
        "grant_id": grant.id,
        "email": grant.email,
        "note": "Pending grant cancelled. Their organisation invitation was not withdrawn; manage organisation invitations in your directory.",
    }))
}

/// Records the invitation and queues its mail for after the commit. Answers
/// `sent`, or `not_configured` when this server has no way to send mail (the
/// person is still added; nothing is recorded as an invitation).
async fn send_invitation(
    cx: &mut Cx<'_>,
    person: &Person,
    roles: &[Role],
) -> Result<&'static str, CommandError> {
    let Some(auth) = cx.auth else {
        return Ok("not_configured");
    };
    let company = store::organization(&mut cx.tx, cx.org)
        .await?
        .map(|o| o.name)
        .unwrap_or_default();
    // The inviter by the name people know them by, when they sign in here.
    let invited_by = store::people(&mut cx.tx, cx.org)
        .await?
        .into_iter()
        .find(|p| p.actor == cx.actor.name)
        .map(|p| p.name)
        .unwrap_or_else(|| cx.actor.name.clone());
    let role_words: Vec<&str> = roles.iter().map(|r| role_word(*r)).collect();
    store::mark_person_invited(&mut cx.tx, cx.org, person.id, cx.now, &cx.actor.name).await?;
    cx.emit(
        "person.invited",
        person.id,
        json!({ "actor": person.actor, "email": person.email }),
    )
    .await?;
    cx.mail_after_commit
        .push(crate::emails::invitation(&crate::emails::Invitation {
            to: &person.email,
            name: &person.name,
            company: &company,
            invited_by: &invited_by,
            roles: &role_words,
            public_url: &auth.public_url,
        }));
    Ok("sent")
}

fn role_word(role: Role) -> &'static str {
    match role {
        Role::Admin => "Admin",
        Role::ApClerk => "AP clerk",
        Role::Approver => "Approver",
        Role::PaymentReleaser => "Payment releaser",
        Role::VendorOwner => "Vendor owner",
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Remove {
    actor: String,
}

/// A bill whose open approval step would have no remaining eligible approver
/// if the person were removed or lost `Permission::Approve`.
#[derive(Debug, Clone)]
pub(crate) struct StrandedApproval {
    pub bill_id: uuid::Uuid,
    pub invoice_number: String,
    pub step_id: String,
}

/// Outcome of [`remove_person_in_cx`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RemoveOutcome {
    Removed { id: Uuid, events: Vec<String> },
    NotFound,
    SkippedLastAdmin { id: Uuid, recorded_event: bool },
    SkippedVendorOwner { id: Uuid },
}

/// Outcome of [`suspend_unbound_person_in_cx`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SuspendOutcome {
    Suspended {
        id: Uuid,
        newly_suspended: bool,
        revoked_connections: usize,
    },
    NotFound,
    SkippedLastAdmin {
        id: Uuid,
        recorded_event: bool,
    },
    SkippedVendorOwner {
        id: Uuid,
    },
}

/// Records an active `last_admin_removal_blocked` notice (for Waiting on you)
/// and emits `directory.reconcile_skipped_last_admin` ONLY on the state
/// transition (first time this Admin is blocked, not on subsequent hourly runs).
async fn record_last_admin_removal_blocked(
    tx: &mut store::Tx,
    org_id: Uuid,
    person: &Person,
    by: &str,
    trigger: &str,
    now: chrono::DateTime<chrono::Utc>,
) -> anyhow::Result<bool> {
    let details = json!({
        "actor": person.actor,
        "person_id": person.id,
        "name": person.name,
        "email": person.email,
        "reason": "last_admin",
        "trigger": trigger,
    });
    let state_changed = suite_db::upsert_directory_notice(
        tx,
        org_id,
        "last_admin_removal_blocked",
        &person.actor,
        Some(person.id),
        &details,
        now,
    )
    .await?;
    if state_changed {
        tracing::warn!(
            org = %org_id,
            actor = %person.actor,
            trigger = %trigger,
            "directory removal skipped for last admin"
        );
        store::append_event(
            tx,
            org_id,
            "directory.reconcile_skipped_last_admin",
            Some(person.id),
            by,
            &details,
            now,
        )
        .await?;
    }
    Ok(state_changed)
}

/// Single shared removal path used by `person.remove` and by organisation
/// directory revocations (membership webhook, sign-in membership re-check,
/// and hourly reconciliation).
///
/// For directory-driven removals (`reason.is_some()`):
/// - Takes role and people locks.
/// - Never removes Vendor owner-only people (outside parties).
/// - Never removes the last Admin: skips removal, upserts a Waiting-on-you
///   notice, and emits `directory.reconcile_skipped_last_admin` once per state
///   change.
/// - Warns and records `person.removal_stranded_approvals` in the same
///   transaction if removing that person strands an open approval step.
///
/// For a person caller (`reason.is_none()`), refuses if any bill would be
/// stranded.
///
/// Marks the person removed, deletes their roles, subject binding, suspension,
/// and notices, revokes their person API keys, ends their sessions (and logout
/// routing entries), revokes any OAuth agent connections they approved, and
/// appends `connection.revoked`, optional `person.removal_stranded_approvals`,
/// and `person.removed` events — all inside `cx.tx`.
pub(crate) async fn remove_person_in_cx(
    cx: &mut Cx<'_>,
    actor: &str,
    removed_by: &str,
    reason: Option<&str>,
) -> Result<RemoveOutcome, CommandError> {
    if let Some(trigger) = reason {
        store::lock_roles(&mut cx.tx, cx.org).await?;
        store::lock_people(&mut cx.tx, cx.org).await?;
        let Some(person) = store::person_by_actor_in_org(&mut cx.tx, cx.org, actor).await? else {
            return Ok(RemoveOutcome::NotFound);
        };
        let roles = store::actor_roles(&mut cx.tx, cx.org, actor).await?;
        if is_vendor_owner_only(&roles) {
            return Ok(RemoveOutcome::SkippedVendorOwner { id: person.id });
        }
        if is_last_admin(&mut cx.tx, cx.org, actor).await? {
            let recorded = record_last_admin_removal_blocked(
                &mut cx.tx, cx.org, &person, removed_by, trigger, cx.now,
            )
            .await?;
            return Ok(RemoveOutcome::SkippedLastAdmin {
                id: person.id,
                recorded_event: recorded,
            });
        }
    }
    let stranded = find_stranded_approvals(cx, actor).await?;
    if reason.is_none()
        && let Some(first) = stranded.first()
    {
        return Err(CommandError::Conflict(format!(
            "bill {} is waiting on {actor}'s approval (step {}) and nobody else can still approve that step; have them approve or reject it first — it keeps the workflow version it arrived under",
            first.invoice_number, first.step_id
        )));
    }
    let Some(id) = store::remove_person(&mut cx.tx, cx.org, actor, cx.now, removed_by).await?
    else {
        return Ok(RemoveOutcome::NotFound);
    };
    let subject_key = id.to_string();
    suite_db::clear_directory_notice(&mut cx.tx, cx.org, "seat_pending", &subject_key).await?;
    suite_db::clear_directory_notice(&mut cx.tx, cx.org, "seat_refused", &subject_key).await?;
    let conn_by = match reason {
        Some(r) => format!("system:{r}"),
        None => "system:approver_removed".to_owned(),
    };
    let conn_reason = reason.unwrap_or("approver_removed");
    let revoked_conns =
        store::revoke_connections_approved_by(&mut cx.tx, cx.org, actor, &conn_by, cx.now).await?;
    let mut emitted = Vec::with_capacity(revoked_conns.len() + 2);
    for conn_id in revoked_conns {
        store::append_event(
            &mut cx.tx,
            cx.org,
            "connection.revoked",
            Some(conn_id),
            removed_by,
            &json!({ "connection_id": conn_id, "reason": conn_reason, "approver": actor }),
            cx.now,
        )
        .await?;
        emitted.push("connection.revoked".to_owned());
    }
    if let Some(r) = reason
        && !stranded.is_empty()
    {
        let bills_json: Vec<Value> = stranded
            .iter()
            .map(|s| {
                json!({
                    "bill_id": s.bill_id,
                    "invoice_number": s.invoice_number,
                    "step_id": s.step_id,
                })
            })
            .collect();
        tracing::warn!(
            org = %cx.org,
            actor = %actor,
            reason = %r,
            stranded_bills = stranded.len(),
            "directory removal left open bills with no eligible approver"
        );
        store::append_event(
            &mut cx.tx,
            cx.org,
            "person.removal_stranded_approvals",
            Some(id),
            removed_by,
            &json!({
                "actor": actor,
                "reason": r,
                "bills": bills_json,
            }),
            cx.now,
        )
        .await?;
        emitted.push("person.removal_stranded_approvals".to_owned());
    }
    let payload = match reason {
        Some(r) => json!({ "actor": actor, "reason": r }),
        None => json!({ "actor": actor }),
    };
    store::append_event(
        &mut cx.tx,
        cx.org,
        "person.removed",
        Some(id),
        removed_by,
        &payload,
        cx.now,
    )
    .await?;
    emitted.push("person.removed".to_owned());
    Ok(RemoveOutcome::Removed {
        id,
        events: emitted,
    })
}

/// Suspends an active, unbound person in a linked company whose email does not
/// match any directory member (or who left via `member.left` webhook).
///
/// - Vendor owner-only people are outside parties and are left untouched.
/// - The last Admin is never suspended: skipped with a once-per-state-change
///   `directory.reconcile_skipped_last_admin` event and Waiting-on-you notice.
/// - Otherwise: revokes person API keys, ends sessions (and logout routes),
///   revokes approved MCP agent connections, preserves `people` and
///   `actor_roles`, records `directory_suspensions` ("Not in the organisation"),
///   and emits `person.directory_suspended` once per state change.
pub(crate) async fn suspend_unbound_person_in_cx(
    cx: &mut Cx<'_>,
    actor: &str,
    by: &str,
    reason: &str,
) -> Result<SuspendOutcome, CommandError> {
    store::lock_roles(&mut cx.tx, cx.org).await?;
    store::lock_people(&mut cx.tx, cx.org).await?;
    let Some(person) = store::person_by_actor_in_org(&mut cx.tx, cx.org, actor).await? else {
        return Ok(SuspendOutcome::NotFound);
    };
    let roles = store::actor_roles(&mut cx.tx, cx.org, actor).await?;
    if is_vendor_owner_only(&roles) {
        return Ok(SuspendOutcome::SkippedVendorOwner { id: person.id });
    }
    if is_last_admin(&mut cx.tx, cx.org, actor).await? {
        let recorded =
            record_last_admin_removal_blocked(&mut cx.tx, cx.org, &person, by, reason, cx.now)
                .await?;
        return Ok(SuspendOutcome::SkippedLastAdmin {
            id: person.id,
            recorded_event: recorded,
        });
    }

    store::revoke_person_credentials(&mut cx.tx, cx.org, person.id, &person.actor, cx.now).await?;
    let conn_by = format!("system:{reason}");
    let revoked_conns =
        store::revoke_connections_approved_by(&mut cx.tx, cx.org, &person.actor, &conn_by, cx.now)
            .await?;
    for conn_id in &revoked_conns {
        store::append_event(
            &mut cx.tx,
            cx.org,
            "connection.revoked",
            Some(*conn_id),
            by,
            &json!({ "connection_id": conn_id, "reason": reason, "approver": person.actor }),
            cx.now,
        )
        .await?;
    }

    let newly_suspended =
        suite_db::record_directory_suspension(&mut cx.tx, cx.org, person.id, reason, cx.now)
            .await?;
    if newly_suspended {
        store::append_event(
            &mut cx.tx,
            cx.org,
            "person.directory_suspended",
            Some(person.id),
            by,
            &json!({
                "actor": person.actor,
                "person_id": person.id,
                "email": person.email,
                "reason": reason,
            }),
            cx.now,
        )
        .await?;
    }

    Ok(SuspendOutcome::Suspended {
        id: person.id,
        newly_suspended,
        revoked_connections: revoked_conns.len(),
    })
}

/// Revokes sessions, person API keys, and approved OAuth agent connections for
/// every active company person (excluding Vendor owner-only outside parties)
/// in a linked company when the directory disables this application for the
/// organisation. Preserves `people` and `actor_roles` so re-enabling the app
/// does not lose company role configuration.
pub(crate) async fn revoke_company_access(
    tx: &mut store::Tx,
    org_id: uuid::Uuid,
    now: chrono::DateTime<chrono::Utc>,
    by: &str,
    reason: &str,
) -> anyhow::Result<usize> {
    let people = store::people(tx, org_id).await?;
    let mut revoked_people = 0usize;
    let conn_by = format!("system:{reason}");
    for p in &people {
        let roles = store::actor_roles(tx, org_id, &p.actor).await?;
        if is_vendor_owner_only(&roles) {
            continue;
        }
        store::revoke_person_credentials(tx, org_id, p.id, &p.actor, now).await?;
        let revoked_conns =
            store::revoke_connections_approved_by(tx, org_id, &p.actor, &conn_by, now).await?;
        for conn_id in revoked_conns {
            store::append_event(
                tx,
                org_id,
                "connection.revoked",
                Some(conn_id),
                by,
                &json!({ "connection_id": conn_id, "reason": reason, "approver": p.actor }),
                now,
            )
            .await?;
        }
        revoked_people += 1;
    }
    store::append_event(
        tx,
        org_id,
        "company.suite_app_disabled",
        Some(org_id),
        by,
        &json!({ "reason": reason, "affected_people": revoked_people }),
        now,
    )
    .await?;
    Ok(revoked_people)
}

pub async fn remove(cx: &mut Cx<'_>, input: Remove) -> Result<Value, CommandError> {
    let actor = input.actor.trim().to_lowercase();
    let people = store::lock_people(&mut cx.tx, cx.org).await?;
    if !people.contains(&actor) {
        return Err(CommandError::NotFound("person"));
    }
    if cx.actor.kind == ActorKind::Person && cx.actor.name == actor {
        return Err(CommandError::Forbidden(
            "you can't remove yourself; ask someone else who signs in here".into(),
        ));
    }
    if people.len() <= 1 {
        return Err(CommandError::Conflict(format!(
            "{actor} is the last person who can sign in; add someone else first"
        )));
    }
    protect_last_admin(cx, &actor).await?;
    let roles_before = store::actor_roles(&mut cx.tx, cx.org, &actor).await?;
    let linked = suite_db::get_link(&mut cx.tx).await?.is_some();
    let removed_by = cx.actor.name.clone();
    let RemoveOutcome::Removed {
        events: emitted, ..
    } = remove_person_in_cx(cx, &actor, &removed_by, None).await?
    else {
        return Err(CommandError::NotFound("person"));
    };
    cx.events.extend(emitted);
    let mut out = json!({
        "removed": actor,
        "note": "signed out everywhere; their past actions stay on the record",
    });
    if linked && has_company_role(&roles_before) {
        out["seat_note"] = json!(SEAT_PREVIEW_NOT_REMOVED);
    }
    Ok(out)
}

fn validate_roles(mut roles: Vec<Role>) -> Result<Vec<Role>, CommandError> {
    if roles.is_empty() || roles.len() > 5 {
        return Err(CommandError::Invalid(
            "choose at least one role (at most five)".into(),
        ));
    }
    roles.sort();
    let original = roles.len();
    roles.dedup();
    if roles.len() != original {
        return Err(CommandError::Invalid("a role is listed twice".into()));
    }
    Ok(roles)
}
/// Taking away the approval ability of the last person who could still
/// approve a waiting bill's step would strand that bill: it keeps the
/// workflow version it arrived under. So role loss (and removal) is
/// refused exactly when the actor is that last eligible approver —
/// an "all" step needs everyone who hasn't approved yet; an "any" step
/// (named or open to anyone) needs only one eligible approver left.
/// "Eligible" is whatever `duties::turn` — the same code that actually
/// approves bills — says for that bill, built the way bills.rs builds
/// it, so the two can never drift: whoever already approved a step on
/// the bill, and (when the company rule is on) whoever entered it or
/// uploaded its document, are out, having the role notwithstanding.
/// Role changes at other times stay possible, and queued notices
/// recheck eligibility before send.
async fn approver_strand_refusal(cx: &mut Cx<'_>, actor: &str) -> Result<(), CommandError> {
    if let Some(first) = find_stranded_approvals(cx, actor).await?.into_iter().next() {
        return Err(CommandError::Conflict(format!(
            "bill {} is waiting on {actor}'s approval (step {}) and nobody else can still approve that step; have them approve or reject it first — it keeps the workflow version it arrived under",
            first.invoice_number, first.step_id
        )));
    }
    Ok(())
}

async fn find_stranded_approvals(
    cx: &mut Cx<'_>,
    actor: &str,
) -> Result<Vec<StrandedApproval>, CommandError> {
    use payvy_domain::bills::State;
    use payvy_domain::permissions::Permission;
    use payvy_domain::workflow::{Require, Status, StepKind, Workflow};
    let roles = store::actor_roles(&mut cx.tx, cx.org, actor).await?;
    if !Permission::Approve.allows(&roles) {
        return Ok(Vec::new());
    }
    // Who in the company can approve, by actor.
    let mut can_approve: std::collections::HashMap<String, bool> = std::collections::HashMap::new();
    for p in store::people(&mut cx.tx, cx.org).await? {
        let r = store::actor_roles(&mut cx.tx, cx.org, &p.actor).await?;
        can_approve.insert(p.actor, Permission::Approve.allows(&r));
    }
    let rules = payvy_domain::duties::Rules {
        submitter_cannot_approve: store::approval_rules(&mut cx.tx)
            .await?
            .submitter_cannot_approve,
    };
    let approver_people: Vec<String> = can_approve
        .iter()
        .filter(|(_, ok)| **ok)
        .map(|(name, _)| name.clone())
        .collect();
    let bills = store::list_bills(&mut cx.tx, Some(State::Open), None, None, 5_000).await?;
    if bills.is_empty() {
        return Ok(Vec::new());
    }
    let wf_ids: Vec<uuid::Uuid> = bills.iter().filter_map(|b| b.workflow_id).collect();
    let workflows: std::collections::HashMap<uuid::Uuid, Workflow> =
        store::workflows_by_id(&mut cx.tx, &wf_ids)
            .await?
            .into_iter()
            .collect();
    let ids: Vec<uuid::Uuid> = bills.iter().map(|b| b.id).collect();
    let (approvals, signals) = store::facts(&mut cx.tx, &ids).await?;
    let uploaders = store::bill_uploaders(&mut cx.tx, &ids).await?;
    let limits = store::auto_pay_limits(&mut cx.tx).await?;
    let builtin = Workflow::builtin_default();
    let mut stranded = Vec::new();
    for bill in &bills {
        let wf = bill
            .workflow_id
            .and_then(|id| workflows.get(&id))
            .unwrap_or(&builtin);
        let a: Vec<_> = approvals
            .iter()
            .filter(|(b, _)| *b == bill.id)
            .map(|(_, a)| a.clone())
            .collect();
        let s: Vec<_> = signals
            .iter()
            .filter(|(b, _)| *b == bill.id)
            .map(|(_, s)| s.clone())
            .collect();
        let progress =
            super::bills::evaluate(cx, bill, wf, &a, &s, limits.for_vendor(bill.vendor_id)).await?;
        let Status::AwaitingApproval {
            step_id,
            waiting_on,
            ..
        } = &progress.status
        else {
            continue;
        };
        let Some(step) = wf.steps.iter().find(|s| &s.id == step_id) else {
            continue;
        };
        let StepKind::Approve { require, .. } = &step.kind else {
            continue;
        };
        // The same turn computation that approves bills decides who
        // could still approve this step; flag only when the actor can
        // approve and is the last such person: an "all" step still waits
        // on them, or an "any" step has nobody else left.
        let uploaded_by: Vec<String> = uploaders
            .iter()
            .filter(|(b, _)| *b == bill.id)
            .map(|(_, u)| u.clone())
            .collect();
        let Some(turn) = payvy_domain::duties::turn(
            &payvy_domain::duties::Context {
                workflow: wf,
                status: &progress.status,
                amount_cents: bill.amount_cents,
                currency: &bill.currency,
                approvals: &a,
                entered_by: &bill.created_by,
                uploaded_by: &uploaded_by,
                people: &approver_people,
                rules,
                rule_approvals: &progress.rule_approvals,
            },
            actor,
            true,
        ) else {
            continue;
        };
        if !turn.can_approve {
            continue;
        }
        let last_eligible = match require {
            Require::All => waiting_on.iter().any(|w| w == actor),
            // turn's others for a named step is the step's names, without
            // checking they still hold Approve (in bills.rs it only
            // feeds a "who else" message). Here it decides a refusal, so
            // count only others who can still approve.
            Require::Any => !turn
                .others
                .iter()
                .any(|o| can_approve.get(o).copied().unwrap_or(false)),
        };
        if last_eligible {
            stranded.push(StrandedApproval {
                bill_id: bill.id,
                invoice_number: bill.invoice_number.clone(),
                step_id: step_id.clone(),
            });
        }
    }
    Ok(stranded)
}

pub(crate) async fn is_last_admin(
    tx: &mut store::Tx,
    org_id: uuid::Uuid,
    actor: &str,
) -> anyhow::Result<bool> {
    let admins = store::sign_in_admins(tx, org_id).await?;
    Ok(admins.len() == 1 && admins[0] == actor)
}

async fn protect_last_admin(cx: &mut Cx<'_>, actor: &str) -> Result<(), CommandError> {
    if is_last_admin(&mut cx.tx, cx.org, actor).await? {
        return Err(CommandError::Conflict(
            "this is the last admin who can sign in; give another person the Admin role first"
                .into(),
        ));
    }
    Ok(())
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetRoles {
    actor: String,
    roles: Vec<Role>,
}
pub async fn set_roles(cx: &mut Cx<'_>, input: SetRoles) -> Result<Value, CommandError> {
    let preflight = std::mem::replace(&mut cx.people_preflight, Preflight::None);
    let actor = input.actor.trim().to_lowercase();
    let roles = validate_roles(input.roles)?;
    let person = store::people(&mut cx.tx, cx.org)
        .await?
        .into_iter()
        .find(|p| p.actor == actor)
        .ok_or(CommandError::NotFound("person"))?;
    let mut before = store::actor_roles(&mut cx.tx, cx.org, &actor).await?;
    before.sort();
    if before == roles {
        return Err(CommandError::Conflict(
            "these roles are already assigned".into(),
        ));
    }
    if !roles.contains(&Role::Admin) {
        protect_last_admin(cx, &actor).await?;
    }
    if !payvy_domain::permissions::Permission::Approve.allows(&roles) {
        approver_strand_refusal(cx, &actor).await?;
    }
    store::set_actor_roles(&mut cx.tx, cx.org, &actor, &roles).await?;
    if roles.contains(&Role::Admin) && store::sign_in_admins(&mut cx.tx, cx.org).await?.len() > 1 {
        suite_db::clear_directory_notices_of_kind(&mut cx.tx, cx.org, "last_admin_removal_blocked")
            .await?;
    }
    if before.contains(&Role::Admin) && !roles.contains(&Role::Admin) {
        let revoked_conns = store::revoke_connections_approved_by(
            &mut cx.tx,
            cx.org,
            &actor,
            "system:approver_lost_admin",
            cx.now,
        )
        .await?;
        for conn_id in revoked_conns {
            cx.emit(
                "connection.revoked",
                conn_id,
                json!({ "connection_id": conn_id, "reason": "approver_lost_admin", "approver": actor }),
            )
            .await?;
        }
    }

    let link = suite_db::get_link_for_update(&mut cx.tx).await?;
    let had_company = has_company_role(&before);
    let has_company = has_company_role(&roles);
    let mut seat_fields: Option<(bool, Option<&'static str>)> = None;

    if let Some(link) = link.filter(|l| l.enforced()) {
        if !had_company && has_company {
            let existing_sub =
                suite_db::subject_for_person(&mut cx.tx, cx.org, &link.issuer, person.id).await?;
            let sub = match existing_sub {
                Some(s) => Some(s),
                None => {
                    if let Preflight::SetRolesMatchedSub(matched_sub) = preflight {
                        match suite_db::check_or_bind_subject(
                            &mut cx.tx,
                            cx.org,
                            &link.issuer,
                            person.id,
                            &matched_sub,
                            cx.now,
                        )
                        .await?
                        {
                            suite_db::SubjectCheck::Matched | suite_db::SubjectCheck::Bound => {
                                Some(matched_sub)
                            }
                            suite_db::SubjectCheck::Conflict => None,
                        }
                    } else {
                        None
                    }
                }
            };
            if let Some(sub) = sub {
                if !cx.preview {
                    record_seat_pending_in_tx(&mut cx.tx, cx.org, &person, Some(&sub), cx.now)
                        .await?;
                    cx.seat_after_commit = Some(PendingSeatAdd {
                        org_id: cx.org,
                        directory_organisation_id: link.directory_organisation_id,
                        person_id: person.id,
                        actor: person.actor.clone(),
                        name: person.name.clone(),
                        email: person.email.clone(),
                        sub,
                        recorded_by: cx.actor.name.clone(),
                    });
                }
                seat_fields = Some((true, Some(SEAT_PREVIEW_ADDS_NOW)));
            } else {
                // Unbound person gaining their first company role: record the
                // durable `seat_pending` marker now so their seat is added as
                // soon as they bind via sign-in, `member.joined`, or reconciliation.
                if !cx.preview {
                    record_seat_pending_in_tx(&mut cx.tx, cx.org, &person, None, cx.now).await?;
                }
                seat_fields = Some((true, Some(SEAT_PREVIEW_ADDS_ON_JOIN)));
            }
        } else if had_company && !has_company {
            // Removing someone's last company role never lowers seats; clear any
            // open seat notices since they no longer hold a company role.
            let subject_key = person.id.to_string();
            suite_db::clear_directory_notice(&mut cx.tx, cx.org, "seat_refused", &subject_key)
                .await?;
            suite_db::clear_directory_notice(&mut cx.tx, cx.org, "seat_pending", &subject_key)
                .await?;
            seat_fields = Some((false, Some(SEAT_PREVIEW_NOT_REMOVED)));
        } else {
            seat_fields = Some((false, None));
        }
    }

    cx.emit(
        "person.roles_changed",
        person.id,
        json!({ "actor": actor, "from": before, "to": roles }),
    )
    .await?;
    let mut person = json!(person);
    person["roles"] = json!(roles);
    let mut out = json!({ "person": person });
    if let Some((adds_paid_seat, note)) = seat_fields {
        out["adds_paid_seat"] = json!(adds_paid_seat);
        if let Some(note) = note {
            out["seat_note"] = json!(note);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::valid_actor;

    #[test]
    fn actor_names() {
        assert!(valid_actor("robert"));
        assert!(valid_actor("r.oneill-2"));
        assert!(!valid_actor(""));
        assert!(!valid_actor("-robert"));
        assert!(!valid_actor("Robert"));
        assert!(!valid_actor("rob ert"));
    }
}
