//! Hourly organisation directory reconciliation worker.
//!
//! Pages through every linked company's directory member list and revokes any
//! bound Payvy person whose `sub` is no longer present, reusing the single
//! shared `revoke_person_access` path in one transaction. Idempotent, and a
//! directory outage removes no one.

use std::collections::HashSet;
use std::time::Duration;

use payvy_domain::directory::DirectoryError;
use payvy_store::suite as db;

use crate::AppState;
use crate::commands::people::{revoke_company_access, revoke_person_access};

const INTERVAL: Duration = Duration::from_secs(60 * 60);
const PAGE_LIMIT: u32 = 200;
const MAX_PAGES: usize = 1000;

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ReconcileReport {
    pub companies_checked: usize,
    pub companies_skipped_on_error: usize,
    pub companies_app_disabled: usize,
    pub people_removed: usize,
}

pub async fn run(state: AppState) {
    let mut interval = tokio::time::interval(INTERVAL);
    // Do not run immediately at boot; wait one tick or let startup finish cleanly.
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    interval.tick().await;
    loop {
        interval.tick().await;
        match tick(&state).await {
            Ok(report) if report.people_removed > 0 || report.companies_app_disabled > 0 => {
                tracing::info!(
                    checked = report.companies_checked,
                    skipped = report.companies_skipped_on_error,
                    disabled = report.companies_app_disabled,
                    removed = report.people_removed,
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
                    for m in page.members {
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

        let bound = db::list_bound_active_people(&mut tx, route.org_id, &suite.issuer).await?;
        let mut removed_here = 0usize;
        for b in bound {
            if !live_subs.contains(&b.sub)
                && revoke_person_access(
                    &mut tx,
                    route.org_id,
                    &b.actor,
                    now,
                    "system:directory_reconcile",
                    Some("directory_reconciled"),
                )
                .await?
                .is_some()
            {
                state
                    .membership_cache
                    .invalidate_person(route.org_id, &b.sub);
                removed_here += 1;
            }
        }
        tx.commit().await?;
        report.companies_checked += 1;
        report.people_removed += removed_here;
    }

    Ok(report)
}
