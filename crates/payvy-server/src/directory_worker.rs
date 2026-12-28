//! Hourly organisation directory reconciliation worker.
//!
//! Pages through every linked company's directory member list and reconciles
//! active company people (excluding Vendor owner-only outside parties):
//! - Bound people (`suite_subjects`) missing from the member list are removed
//!   via the single shared removal path (`commands::people::remove_person_in_cx`),
//!   which protects the last Admin (recording once per state change and
//!   surfacing in Waiting on you).
//! - Unbound people (never signed in through shared sign-in yet) whose verified
//!   email matches no directory member are suspended via
//!   `commands::people::suspend_unbound_person_in_cx` (keys, sessions, and
//!   agent connections revoked; Payvy roles kept until an Admin removes them
//!   or they bind; shown as "Not in the organisation").
//! - Any paging failure (page error, mismatched `organisation_id`, missing
//!   `next_cursor` mid-list, cursor loop, truncated total) aborts the pass for
//!   that company without removing or suspending anyone.
//! - Suspicious empty member lists and proportional mass-removal/suspension
//!   lists (`would_remove + would_suspend > max(2, 20% of covered people)`)
//!   abort the pass without removing or suspending anyone, record
//!   `directory.reconcile_guard_triggered` once per state change, and surface
//!   a notice to Admins in Waiting on you.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use payvy_domain::directory::{
    DirectoryMember, GrantState, derive_grant_state, exceeds_removal_threshold, has_company_role,
    is_vendor_owner_only, removal_threshold, should_retry_seat,
};
use payvy_store::{self as store, suite as db};
use serde_json::json;
use uuid::Uuid;

use crate::commands::people::{
    EmailBindOutcome, PendingSeatAdd, PriorSeatAttempt, RemoveOutcome, SuspendOutcome,
    apply_pending_grant_in_tx, bind_person_by_verified_email_in_tx, execute_post_commit_seat,
    remove_person_in_cx, revoke_company_access, suspend_unbound_person_in_cx,
};
use crate::directory::{FetchMembersOutcome, fetch_all_members};
use crate::{Actor, AppState, commands};

const INTERVAL: Duration = Duration::from_secs(60 * 60);
const SEAT_PENDING_CRASH_GRACE_MINUTES: i64 = 5;

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ReconcileReport {
    pub companies_checked: usize,
    pub companies_skipped_on_error: usize,
    pub companies_skipped_on_guard: usize,
    pub companies_app_disabled: usize,
    pub people_removed: usize,
    pub people_suspended: usize,
    pub last_admins_skipped: usize,
    pub grants_applied: usize,
    pub seats_added: usize,
    pub seats_refused: usize,
}

pub async fn run(state: AppState) {
    let mut interval = tokio::time::interval(INTERVAL);
    // Do not run immediately at boot; wait one tick or let startup finish cleanly.
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    interval.tick().await;
    loop {
        interval.tick().await;
        match tick(&state).await {
            Ok(report)
                if report.people_removed > 0
                    || report.people_suspended > 0
                    || report.companies_app_disabled > 0
                    || report.companies_skipped_on_guard > 0
                    || report.last_admins_skipped > 0
                    || report.grants_applied > 0
                    || report.seats_added > 0
                    || report.seats_refused > 0 =>
            {
                tracing::info!(
                    checked = report.companies_checked,
                    skipped_error = report.companies_skipped_on_error,
                    skipped_guard = report.companies_skipped_on_guard,
                    disabled = report.companies_app_disabled,
                    removed = report.people_removed,
                    suspended = report.people_suspended,
                    last_admins_skipped = report.last_admins_skipped,
                    grants_applied = report.grants_applied,
                    seats_added = report.seats_added,
                    seats_refused = report.seats_refused,
                    "directory reconciliation completed"
                );
            }
            Ok(_) => {}
            Err(e) => tracing::warn!("directory reconciliation pass failed: {e:#}"),
        }
    }
}

/// Records an active `reconcile_guard_triggered` notice (for Admins in Waiting
/// on you) and emits `directory.reconcile_guard_triggered` ONLY on the initial
/// state transition (not every hour while the guard stays tripped).
async fn record_reconcile_guard(
    tx: &mut store::Tx,
    org_id: Uuid,
    reason: &str,
    details: &serde_json::Value,
    now: chrono::DateTime<chrono::Utc>,
) -> anyhow::Result<bool> {
    let state_changed = db::upsert_directory_notice(
        tx,
        org_id,
        "reconcile_guard_triggered",
        reason,
        None,
        details,
        now,
    )
    .await?;
    if state_changed {
        store::append_event(
            tx,
            org_id,
            "directory.reconcile_guard_triggered",
            Some(org_id),
            "system:directory_reconcile",
            details,
            now,
        )
        .await?;
    }
    Ok(state_changed)
}

/// Runs one reconciliation pass across every linked company.
pub async fn tick(state: &AppState) -> anyhow::Result<ReconcileReport> {
    let (Some(suite), Some(dir)) = (state.suite.as_deref(), state.directory.as_deref()) else {
        return Ok(ReconcileReport::default());
    };
    let routes = state
        .store
        .list_suite_routes_for_issuer(&suite.issuer)
        .await?;
    let mut report = ReconcileReport::default();

    for route in routes {
        let enforced_before_fetch = {
            let mut check_tx = state.store.begin(route.org_id).await?;
            let ok = db::get_link(&mut check_tx).await?.is_some_and(|l| {
                l.directory_organisation_id == route.directory_organisation_id
                    && l.issuer == suite.issuer
                    && l.enforced()
            });
            check_tx.rollback().await?;
            ok
        };
        if !enforced_before_fetch {
            continue;
        }

        let members = match fetch_all_members(dir, route.directory_organisation_id).await {
            FetchMembersOutcome::Members(m) => m,
            FetchMembersOutcome::AppNotEnabled => {
                let now = (state.clock)();
                let mut tx = state.store.begin(route.org_id).await?;
                db::lock_suite(&mut tx, route.org_id).await?;
                if db::get_link_for_update(&mut tx).await?.is_some_and(|l| {
                    l.directory_organisation_id == route.directory_organisation_id
                        && l.issuer == suite.issuer
                        && l.enforced()
                }) {
                    revoke_company_access(
                        &mut tx,
                        route.org_id,
                        now,
                        "system:directory_reconcile",
                        "directory_app_disabled",
                    )
                    .await?;
                    tx.commit().await?;
                    state.membership_cache.invalidate_org(route.org_id);
                    report.companies_app_disabled += 1;
                } else {
                    tx.rollback().await?;
                }
                continue;
            }
            FetchMembersOutcome::PagingError(reason) => {
                tracing::warn!(
                    org = %route.org_id,
                    directory_org = %route.directory_organisation_id,
                    reason = %reason,
                    "directory reconciliation aborted company pass due to paging failure; removing no one"
                );
                report.companies_skipped_on_error += 1;
                continue;
            }
            FetchMembersOutcome::DirectoryError(e) => {
                // Outage, rate limit, or transient error: remove NO ONE.
                tracing::warn!(
                    org = %route.org_id,
                    error = %e,
                    "directory reconciliation skipped company due to directory error"
                );
                report.companies_skipped_on_error += 1;
                continue;
            }
        };

        let mut live_subs = HashSet::with_capacity(members.len());
        let mut live_emails = HashSet::with_capacity(members.len());
        let mut members_by_email: HashMap<String, Vec<DirectoryMember>> =
            HashMap::with_capacity(members.len());
        for m in members {
            let email = m.email.trim().to_ascii_lowercase();
            live_subs.insert(m.sub.clone());
            if !email.is_empty() {
                live_emails.insert(email.clone());
                members_by_email.entry(email).or_default().push(m);
            }
        }

        let now = (state.clock)();
        let mut tx = state.store.begin(route.org_id).await?;
        db::lock_suite(&mut tx, route.org_id).await?;
        let Some(link) = db::get_link_for_update(&mut tx).await? else {
            tx.rollback().await?;
            continue;
        };
        if link.directory_organisation_id != route.directory_organisation_id
            || link.issuer != suite.issuer
            || !link.enforced()
        {
            tx.rollback().await?;
            continue;
        }

        store::lock_roles(&mut tx, route.org_id).await?;
        store::lock_people(&mut tx, route.org_id).await?;
        let active_people = store::people(&mut tx, route.org_id).await?;
        let bound = db::list_bound_active_people(&mut tx, route.org_id, &suite.issuer).await?;
        let bound_by_person: HashMap<Uuid, String> =
            bound.into_iter().map(|b| (b.person_id, b.sub)).collect();
        let already_suspended: HashSet<Uuid> = db::list_suspended_people(&mut tx, route.org_id)
            .await?
            .into_iter()
            .map(|s| s.person_id)
            .collect();

        // Filter out Vendor owner-only people (outside parties; never touched
        // by the directory).
        let mut directory_people = Vec::with_capacity(active_people.len());
        for p in active_people {
            let roles = store::actor_roles(&mut tx, route.org_id, &p.actor).await?;
            if is_vendor_owner_only(&roles) {
                continue;
            }
            directory_people.push(p);
        }

        let bound_directory_count = directory_people
            .iter()
            .filter(|p| bound_by_person.contains_key(&p.id))
            .count();
        let covered_people_count = directory_people
            .iter()
            .filter(|p| !already_suspended.contains(&p.id))
            .count();

        // Guard 1: treat an empty member list for a company with company people
        // as suspicious: remove no one, record once per state change, surface
        // to Admins.
        if live_subs.is_empty() && (!directory_people.is_empty() || bound_directory_count > 0) {
            tracing::warn!(
                org = %route.org_id,
                directory_org = %route.directory_organisation_id,
                active_people = directory_people.len(),
                bound_people = bound_directory_count,
                "directory reconciliation received empty member list for company with people; skipping without removing anyone"
            );
            record_reconcile_guard(
                &mut tx,
                route.org_id,
                "empty_member_list",
                &json!({
                    "reason": "empty_member_list",
                    "directory_organisation_id": route.directory_organisation_id,
                    "active_people": directory_people.len(),
                    "bound_people": bound_directory_count,
                }),
                now,
            )
            .await?;
            tx.commit().await?;
            report.companies_skipped_on_error += 1;
            report.companies_skipped_on_guard += 1;
            continue;
        }

        let mut still_members = Vec::new();
        let mut bound_to_remove: Vec<(store::Person, String)> = Vec::new();
        let mut unbound_to_suspend = Vec::new();

        for p in directory_people {
            match bound_by_person.get(&p.id) {
                Some(sub) => {
                    if live_subs.contains(sub) {
                        still_members.push(p);
                    } else {
                        bound_to_remove.push((p, sub.clone()));
                    }
                }
                None => {
                    if live_emails.contains(&p.email.trim().to_ascii_lowercase()) {
                        still_members.push(p);
                    } else {
                        unbound_to_suspend.push(p);
                    }
                }
            }
        }

        // Guard 2: proportional mass-removal/suspension guard. If
        // reconciliation would remove or newly suspend more than
        // max(2, 20% of the people the pass covers) in one company in one pass,
        // remove/suspend no one, record one event per state change, and
        // surface a notice to Admins in Waiting on you.
        let would_remove = bound_to_remove.len();
        let would_suspend = unbound_to_suspend
            .iter()
            .filter(|p| !already_suspended.contains(&p.id))
            .count();
        let would_affect = would_remove + would_suspend;
        if exceeds_removal_threshold(would_affect, covered_people_count) {
            let threshold = removal_threshold(covered_people_count);
            tracing::warn!(
                org = %route.org_id,
                directory_org = %route.directory_organisation_id,
                would_remove = would_remove,
                would_suspend = would_suspend,
                covered_people = covered_people_count,
                bound_people = bound_directory_count,
                threshold = threshold,
                "directory reconciliation exceeded proportional removal/suspension threshold; skipping without removing or suspending anyone"
            );
            record_reconcile_guard(
                &mut tx,
                route.org_id,
                "removal_threshold_exceeded",
                &json!({
                    "reason": "removal_threshold_exceeded",
                    "directory_organisation_id": route.directory_organisation_id,
                    "would_remove": would_remove,
                    "would_suspend": would_suspend,
                    "would_affect": would_affect,
                    "covered_people": covered_people_count,
                    "bound_people": bound_directory_count,
                    "threshold": threshold,
                }),
                now,
            )
            .await?;
            tx.commit().await?;
            report.companies_skipped_on_guard += 1;
            continue;
        }

        // Clean pass: clear any prior guard notices so a future guard trip
        // records a fresh state-change event.
        db::clear_directory_notices_of_kind(&mut tx, route.org_id, "reconcile_guard_triggered")
            .await?;

        // Clear resolved notices/suspensions for people currently listed in
        // the directory.
        for p in &still_members {
            db::clear_directory_notice(
                &mut tx,
                route.org_id,
                "last_admin_removal_blocked",
                &p.actor,
            )
            .await?;
            if db::clear_directory_suspension(&mut tx, route.org_id, p.id).await? {
                store::append_event(
                    &mut tx,
                    route.org_id,
                    "person.directory_restored",
                    Some(p.id),
                    "system:directory_reconcile",
                    &json!({
                        "actor": p.actor,
                        "person_id": p.id,
                        "email": p.email,
                    }),
                    now,
                )
                .await?;
            }
        }

        let sys_actor = Actor::agent(route.org_id, "system:directory_reconcile");
        let mut cx = commands::system_cx(state, tx, route.org_id, &sys_actor, now).await?;
        let mut removed_here = 0usize;
        let mut suspended_here = 0usize;

        for (p, sub) in bound_to_remove {
            match remove_person_in_cx(
                &mut cx,
                &p.actor,
                "system:directory_reconcile",
                Some("directory_reconciled"),
            )
            .await
            .map_err(|e| anyhow::anyhow!("reconcile remove {}: {e}", p.actor))?
            {
                RemoveOutcome::Removed { .. } => {
                    state.membership_cache.invalidate_person(route.org_id, &sub);
                    removed_here += 1;
                }
                RemoveOutcome::SkippedLastAdmin { .. } => {
                    report.last_admins_skipped += 1;
                }
                RemoveOutcome::SkippedVendorOwner { .. } | RemoveOutcome::NotFound => {}
            }
        }

        for p in unbound_to_suspend {
            match suspend_unbound_person_in_cx(
                &mut cx,
                &p.actor,
                "system:directory_reconcile",
                "directory_reconciled",
            )
            .await
            .map_err(|e| anyhow::anyhow!("reconcile suspend {}: {e}", p.actor))?
            {
                SuspendOutcome::Suspended {
                    newly_suspended, ..
                } => {
                    if newly_suspended {
                        suspended_here += 1;
                    }
                }
                SuspendOutcome::SkippedLastAdmin { .. } => {
                    report.last_admins_skipped += 1;
                }
                SuspendOutcome::SkippedVendorOwner { .. } | SuspendOutcome::NotFound => {}
            }
        }

        enum OwnedPriorSeatAttempt {
            Fresh,
            Pending {
                last_error: Option<String>,
                first_failed_at: Option<chrono::DateTime<chrono::Utc>>,
            },
            Refused {
                reason: String,
            },
        }

        let mut grants_applied_here = 0usize;
        let mut seats_to_add: Vec<PendingSeatAdd> = Vec::new();
        let mut seats_to_retry: Vec<(PendingSeatAdd, OwnedPriorSeatAttempt)> = Vec::new();

        // Apply live, unexpired pending grants whose email now appears uniquely
        // in the directory member list (and matches exactly one live grant).
        let open_grants = db::list_open_role_grants(&mut cx.tx, route.org_id).await?;
        let live_grants: Vec<db::DirectoryRoleGrant> = open_grants
            .into_iter()
            .filter(|g| {
                g.directory_organisation_id == link.directory_organisation_id
                    && g.issuer == link.issuer
                    && derive_grant_state(g.granted_at, g.cancelled_at, g.applied_at, now)
                        == GrantState::Pending
            })
            .collect();
        let mut grant_email_counts: HashMap<&str, usize> = HashMap::new();
        for g in &live_grants {
            *grant_email_counts.entry(g.email.as_str()).or_insert(0) += 1;
        }
        for g in &live_grants {
            if grant_email_counts
                .get(g.email.as_str())
                .copied()
                .unwrap_or(0)
                != 1
            {
                continue;
            }
            let Some(matched_members) = members_by_email.get(&g.email) else {
                continue;
            };
            if matched_members.len() != 1 {
                continue;
            }
            let member = &matched_members[0];
            if let Some(applied) = apply_pending_grant_in_tx(
                &mut cx.tx,
                route.org_id,
                link.directory_organisation_id,
                &link.issuer,
                &member.email,
                &member.sub,
                Some(&member.name),
                "system:directory_reconcile",
                now,
            )
            .await?
            {
                grants_applied_here += 1;
                if let Some(seat) = applied.pending_seat {
                    seats_to_add.push(seat);
                }
            }
        }

        let mut seen_retry_people: HashSet<Uuid> =
            seats_to_add.iter().map(|s| s.person_id).collect();

        // Collect pending seats (from transient failures, crashes between commit
        // and `add_seat`, or `person.set_roles` "when they join") eligible for
        // retry under the same hourly / 24h persistent-reason bounds as refused
        // seats (never-attempted markers run immediately).
        let pending_seat_notices =
            db::list_directory_notices_of_kind(&mut cx.tx, route.org_id, "seat_pending").await?;
        for notice in pending_seat_notices {
            let Some(person_id) = notice.person_id else {
                continue;
            };
            if !seen_retry_people.insert(person_id) {
                continue;
            }
            let Some(person) = store::people(&mut cx.tx, route.org_id)
                .await?
                .into_iter()
                .find(|p| p.id == person_id)
            else {
                db::clear_directory_notice(
                    &mut cx.tx,
                    route.org_id,
                    "seat_pending",
                    &notice.subject_key,
                )
                .await?;
                continue;
            };
            let roles = store::actor_roles(&mut cx.tx, route.org_id, &person.actor).await?;
            if !has_company_role(&roles) {
                db::clear_directory_notice(
                    &mut cx.tx,
                    route.org_id,
                    "seat_pending",
                    &notice.subject_key,
                )
                .await?;
                continue;
            }
            let mut just_bound = false;
            let sub = match db::subject_for_person(
                &mut cx.tx,
                route.org_id,
                &link.issuer,
                person.id,
            )
            .await?
            {
                Some(s) => s,
                None => {
                    // Unbound person (e.g. `person.set_roles` "when they join"):
                    // directory `list_members` emails are trusted as verified the
                    // same way pending grant application trusts them.
                    let email_key = person.email.trim().to_ascii_lowercase();
                    let Some(matched_members) = members_by_email.get(&email_key) else {
                        continue;
                    };
                    if matched_members.len() != 1 {
                        tracing::warn!(
                            org = %route.org_id,
                            person = %person.id,
                            "reconciliation refusing subject bind for seat_pending: ambiguous directory email"
                        );
                        continue;
                    }
                    let member = &matched_members[0];
                    match bind_person_by_verified_email_in_tx(
                        &mut cx.tx,
                        route.org_id,
                        &link.issuer,
                        &member.email,
                        true,
                        &member.sub,
                        true,
                        false,
                        now,
                    )
                    .await?
                    {
                        EmailBindOutcome::Bound {
                            person: bound_p,
                            newly_bound,
                            restored_suspension,
                            ..
                        } if bound_p.id == person.id => {
                            if newly_bound {
                                store::append_event(
                                    &mut cx.tx,
                                    route.org_id,
                                    "person.directory_bound",
                                    Some(bound_p.id),
                                    "system:directory_reconcile",
                                    &json!({
                                        "actor": bound_p.actor,
                                        "person_id": bound_p.id,
                                        "issuer": link.issuer,
                                        "via": "directory_reconcile",
                                    }),
                                    now,
                                )
                                .await?;
                                just_bound = true;
                            }
                            if restored_suspension {
                                store::append_event(
                                    &mut cx.tx,
                                    route.org_id,
                                    "person.directory_restored",
                                    Some(bound_p.id),
                                    "system:directory_reconcile",
                                    &json!({
                                        "actor": bound_p.actor,
                                        "person_id": bound_p.id,
                                        "email": bound_p.email,
                                    }),
                                    now,
                                )
                                .await?;
                            }
                            member.sub.clone()
                        }
                        _ => continue,
                    }
                }
            };
            if !live_subs.contains(&sub) {
                continue;
            }
            let last_attempt_at = notice.details["last_attempt_at"]
                .as_str()
                .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                .map(|dt| dt.with_timezone(&chrono::Utc));
            let prior = if let Some(last_at) = last_attempt_at {
                let same_reason_persisted = notice.details["same_reason_persisted"]
                    .as_bool()
                    .unwrap_or(false);
                if !should_retry_seat(last_at, same_reason_persisted, now) {
                    continue;
                }
                let last_error = notice.details["last_error"].as_str().map(str::to_owned);
                let first_failed_at = notice.details["first_failed_at"]
                    .as_str()
                    .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                    .map(|dt| dt.with_timezone(&chrono::Utc));
                OwnedPriorSeatAttempt::Pending {
                    last_error,
                    first_failed_at,
                }
            } else {
                // Never attempted yet: if the person was just bound in this
                // pass, add the seat now; otherwise wait at least 5 minutes
                // before treating it as a crash leftover so we do not race an
                // in-flight post-commit call from a command or webhook.
                if !just_bound
                    && now - notice.last_seen_at
                        < chrono::Duration::minutes(SEAT_PENDING_CRASH_GRACE_MINUTES)
                {
                    continue;
                }
                OwnedPriorSeatAttempt::Fresh
            };
            seats_to_retry.push((
                PendingSeatAdd {
                    org_id: route.org_id,
                    directory_organisation_id: link.directory_organisation_id,
                    person_id: person.id,
                    actor: person.actor,
                    name: person.name,
                    email: person.email,
                    sub,
                    recorded_by: "system:directory_reconcile".to_owned(),
                },
                prior,
            ));
        }

        // Collect refused seats eligible for a bounded retry (at most once per
        // person per hour; skipped while the same reason persists < 24 hours).
        let seat_notices =
            db::list_directory_notices_of_kind(&mut cx.tx, route.org_id, "seat_refused").await?;
        for notice in seat_notices {
            let Some(person_id) = notice.person_id else {
                continue;
            };
            if !seen_retry_people.insert(person_id) {
                continue;
            }
            let Some(person) = store::people(&mut cx.tx, route.org_id)
                .await?
                .into_iter()
                .find(|p| p.id == person_id)
            else {
                db::clear_directory_notice(
                    &mut cx.tx,
                    route.org_id,
                    "seat_refused",
                    &notice.subject_key,
                )
                .await?;
                continue;
            };
            let roles = store::actor_roles(&mut cx.tx, route.org_id, &person.actor).await?;
            if !has_company_role(&roles) {
                db::clear_directory_notice(
                    &mut cx.tx,
                    route.org_id,
                    "seat_refused",
                    &notice.subject_key,
                )
                .await?;
                continue;
            }
            let Some(sub) =
                db::subject_for_person(&mut cx.tx, route.org_id, &link.issuer, person.id).await?
            else {
                continue;
            };
            if !live_subs.contains(&sub) {
                continue;
            }
            let last_attempt_at = notice.details["last_attempt_at"]
                .as_str()
                .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                .map(|dt| dt.with_timezone(&chrono::Utc))
                .unwrap_or(notice.last_seen_at);
            let same_reason_persisted = notice.details["same_reason_persisted"]
                .as_bool()
                .unwrap_or(false);
            if !should_retry_seat(last_attempt_at, same_reason_persisted, now) {
                continue;
            }
            let prev_reason = notice.details["reason"].as_str().unwrap_or("").to_owned();
            let prior = if prev_reason.is_empty() {
                OwnedPriorSeatAttempt::Fresh
            } else {
                OwnedPriorSeatAttempt::Refused {
                    reason: prev_reason,
                }
            };
            seats_to_retry.push((
                PendingSeatAdd {
                    org_id: route.org_id,
                    directory_organisation_id: link.directory_organisation_id,
                    person_id: person.id,
                    actor: person.actor,
                    name: person.name,
                    email: person.email,
                    sub,
                    recorded_by: "system:directory_reconcile".to_owned(),
                },
                prior,
            ));
        }

        cx.tx.commit().await?;

        // All seat calls run AFTER commit with zero database locks held.
        for seat in seats_to_add {
            if let Some((val, _)) =
                execute_post_commit_seat(state, seat, PriorSeatAttempt::Fresh).await
            {
                match val["status"].as_str() {
                    Some("added") => report.seats_added += 1,
                    Some("refused") => report.seats_refused += 1,
                    _ => {}
                }
            }
        }
        for (seat, prior) in seats_to_retry {
            let borrowed = match &prior {
                OwnedPriorSeatAttempt::Fresh => PriorSeatAttempt::Fresh,
                OwnedPriorSeatAttempt::Pending {
                    last_error,
                    first_failed_at,
                } => PriorSeatAttempt::Pending {
                    last_error: last_error.as_deref(),
                    first_failed_at: *first_failed_at,
                },
                OwnedPriorSeatAttempt::Refused { reason } => PriorSeatAttempt::Refused {
                    reason: reason.as_str(),
                },
            };
            if let Some((val, _)) = execute_post_commit_seat(state, seat, borrowed).await {
                match val["status"].as_str() {
                    Some("added") => report.seats_added += 1,
                    Some("refused") => report.seats_refused += 1,
                    _ => {}
                }
            }
        }

        report.companies_checked += 1;
        report.people_removed += removed_here;
        report.people_suspended += suspended_here;
        report.grants_applied += grants_applied_here;
    }

    Ok(report)
}
