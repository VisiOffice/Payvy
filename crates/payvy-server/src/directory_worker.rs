//! Hourly organisation directory reconciliation worker.
//!
//! Pages through every linked company's directory member list and revokes any
//! active Payvy person who is no longer present:
//! - Bound people (`suite_subjects`) are matched by their provider `sub`.
//! - Unbound people (never signed in through shared sign-in yet) are matched
//!   by verified email against the directory member list.
//!
//! Reuses the single shared removal path (`commands::people::remove_person_in_cx`)
//! in one transaction, never removes the last Admin (skips and records an event
//! instead), skips suspicious empty or mismatched member lists, and removes no
//! one on a directory outage.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use payvy_domain::directory::DirectoryError;
use payvy_store::{self as store, suite as db};
use serde_json::json;
use uuid::Uuid;

use crate::commands::people::{is_last_admin, remove_person_in_cx, revoke_company_access};
use crate::{Actor, AppState, commands};

const INTERVAL: Duration = Duration::from_secs(60 * 60);
const PAGE_LIMIT: u32 = 200;
const MAX_PAGES: usize = 1000;

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ReconcileReport {
    pub companies_checked: usize,
    pub companies_skipped_on_error: usize,
    pub companies_app_disabled: usize,
    pub people_removed: usize,
    pub last_admins_skipped: usize,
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
                    || report.companies_app_disabled > 0
                    || report.last_admins_skipped > 0 =>
            {
                tracing::info!(
                    checked = report.companies_checked,
                    skipped = report.companies_skipped_on_error,
                    disabled = report.companies_app_disabled,
                    removed = report.people_removed,
                    last_admins_skipped = report.last_admins_skipped,
                    "directory reconciliation completed"
                );
            }
            Ok(_) => {}
            Err(e) => tracing::warn!("directory reconciliation pass failed: {e:#}"),
        }
    }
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
        let mut live_subs = HashSet::new();
        let mut live_emails = HashSet::new();
        let mut cursor: Option<String> = None;
        let mut pages = 0usize;
        let mut failed = false;
        let mut app_disabled = false;

        loop {
            pages += 1;
            if pages > MAX_PAGES {
                tracing::warn!(
                    org = %route.org_id,
                    "directory reconciliation exceeded max pages; skipping company without removing anyone"
                );
                failed = true;
                break;
            }
            match dir
                .list_members(
                    route.directory_organisation_id,
                    cursor.as_deref(),
                    PAGE_LIMIT,
                )
                .await
            {
                Ok(page) => {
                    if page.organisation_id != route.directory_organisation_id {
                        tracing::warn!(
                            org = %route.org_id,
                            expected = %route.directory_organisation_id,
                            got = %page.organisation_id,
                            "directory reconciliation received mismatched organisation_id; skipping company without removing anyone"
                        );
                        failed = true;
                        break;
                    }
                    for m in page.members {
                        let email = m.email.trim().to_ascii_lowercase();
                        if !email.is_empty() {
                            live_emails.insert(email);
                        }
                        live_subs.insert(m.sub);
                    }
                    match page.next_cursor {
                        Some(next) if !next.is_empty() => cursor = Some(next),
                        _ => break,
                    }
                }
                Err(DirectoryError::AppNotEnabled) => {
                    app_disabled = true;
                    break;
                }
                Err(e) => {
                    // Outage, rate limit, or transient error: remove NO ONE.
                    tracing::warn!(
                        org = %route.org_id,
                        error = %e,
                        "directory reconciliation skipped company due to directory error"
                    );
                    failed = true;
                    break;
                }
            }
        }

        if failed {
            report.companies_skipped_on_error += 1;
            continue;
        }

        let now = (state.clock)();
        if app_disabled {
            let mut tx = state.store.begin(route.org_id).await?;
            if db::get_link(&mut tx)
                .await?
                .is_some_and(|l| l.directory_organisation_id == route.directory_organisation_id)
            {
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

        let mut tx = state.store.begin(route.org_id).await?;
        let Some(link) = db::get_link(&mut tx).await? else {
            tx.rollback().await?;
            continue;
        };
        if link.directory_organisation_id != route.directory_organisation_id
            || link.issuer != suite.issuer
        {
            tx.rollback().await?;
            continue;
        }

        store::lock_roles(&mut tx, route.org_id).await?;
        store::lock_people(&mut tx, route.org_id).await?;
        let active_people = store::people(&mut tx, route.org_id).await?;
        let bound = db::list_bound_active_people(&mut tx, route.org_id, &suite.issuer).await?;

        // Treat an empty member list for a company with active/bound people as
        // suspicious: skip and log, remove no one.
        if live_subs.is_empty() && (!bound.is_empty() || !active_people.is_empty()) {
            tracing::warn!(
                org = %route.org_id,
                directory_org = %route.directory_organisation_id,
                active_people = active_people.len(),
                bound_people = bound.len(),
                "directory reconciliation received empty member list for company with people; skipping without removing anyone"
            );
            tx.rollback().await?;
            report.companies_skipped_on_error += 1;
            continue;
        }

        let bound_by_person: HashMap<Uuid, String> =
            bound.into_iter().map(|b| (b.person_id, b.sub)).collect();

        let sys_actor = Actor::agent(route.org_id, "system:directory_reconcile");
        let mut cx = commands::system_cx(state, tx, route.org_id, &sys_actor, now).await?;
        let mut removed_here = 0usize;

        for p in active_people {
            let bound_sub = bound_by_person.get(&p.id);
            let still_member = match bound_sub {
                Some(sub) => live_subs.contains(sub),
                None => live_emails.contains(&p.email.trim().to_ascii_lowercase()),
            };
            if still_member {
                continue;
            }
            if is_last_admin(&mut cx.tx, route.org_id, &p.actor).await? {
                tracing::warn!(
                    org = %route.org_id,
                    actor = %p.actor,
                    "directory reconciliation skipped removing last admin"
                );
                store::append_event(
                    &mut cx.tx,
                    route.org_id,
                    "directory.reconcile_skipped_last_admin",
                    Some(p.id),
                    "system:directory_reconcile",
                    &json!({
                        "actor": p.actor,
                        "person_id": p.id,
                        "reason": "last_admin",
                    }),
                    now,
                )
                .await?;
                report.last_admins_skipped += 1;
                continue;
            }
            if remove_person_in_cx(
                &mut cx,
                &p.actor,
                "system:directory_reconcile",
                Some("directory_reconciled"),
            )
            .await
            .map_err(|e| anyhow::anyhow!("reconcile remove {}: {e}", p.actor))?
            .is_some()
            {
                if let Some(sub) = bound_sub {
                    state.membership_cache.invalidate_person(route.org_id, sub);
                }
                removed_here += 1;
            }
        }
        cx.tx.commit().await?;
        report.companies_checked += 1;
        report.people_removed += removed_here;
    }

    Ok(report)
}
