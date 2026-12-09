//! The payment checker: asks the bank about every payment still going, and
//! about sent ones for two weeks (an ACH can come back as returned), through
//! the same `payment.refresh` command anyone can run, as the agent `bank`.
//! It also checks open Mercury invitations every few minutes through
//! `vendor.refresh_payee_invite`, so a completed one turns into a proposed
//! payee without anyone pressing "Check invitation". A person still accepts it.
//! And it pays bills whose workflow pays automatically (`bill.auto_pay`, as
//! the agent `workflow`) once they reach that step. Every few minutes it
//! reads the charges on cards vendors keep on file (`card.sync`), which marks
//! bills paid when a charge plainly pays them.

use std::time::Duration;

use payvy_store as store;
use serde_json::json;

use crate::commands::provider::{Capability, Provider};
use crate::commands::{self, Mode};
use crate::{Actor, AppState};

pub const ACTOR: &str = "bank";
const EVERY: Duration = Duration::from_secs(60);
const PER_TICK: i64 = 50;
/// Vendors take days to answer an invitation; minutes is plenty.
const INVITES_EVERY: chrono::Duration = chrono::Duration::minutes(5);
/// Card charges post within a day; a few minutes is prompt enough.
const CARDS_EVERY: Duration = Duration::from_secs(300);
/// Exported NACHA files are purged 14 days after the batch closes.
const NACHA_FILE_RETENTION_DAYS: i64 = 14;

pub async fn run(state: AppState) {
    tokio::join!(watch_card_windows(&state), run_regular(&state));
}

async fn card_windows(
    state: &AppState,
    since: chrono::DateTime<chrono::Utc>,
) -> anyhow::Result<Vec<(chrono::DateTime<chrono::Utc>, uuid::Uuid, uuid::Uuid)>> {
    let mut windows = Vec::new();
    for org in state.store.org_ids().await? {
        let mut tx = state.store.begin(org).await?;
        windows.extend(
            store::cards::funding::next_boundaries(&mut tx, since)
                .await?
                .into_iter()
                .map(|(at, card)| (at, org, card)),
        );
    }
    windows.sort_unstable();
    Ok(windows)
}

async fn watch_card_windows(state: &AppState) {
    let mut since = (state.clock)();
    loop {
        let windows = match card_windows(state, since).await {
            Ok(v) => v,
            Err(e) => {
                tracing::warn!("card window lookup: {e:#}");
                Vec::new()
            }
        };
        let delay = windows
            .first()
            .map(|(at, _, _)| (*at - (state.clock)()).to_std().unwrap_or_default())
            .unwrap_or(CARDS_EVERY);
        tokio::select! {
            _=state.card_window_changed.notified()=>{},
            _=tokio::time::sleep(delay.min(CARDS_EVERY))=>{}
        }
        let now = (state.clock)();
        for (_, org, card) in windows.into_iter().take_while(|(at, _, _)| *at <= now) {
            let actor = Actor::agent(org, "workflow");
            if let Err(e) = commands::run(
                state,
                &actor,
                "card.reconcile",
                json!({"vendor_card_id":card}),
                Mode::Commit {
                    confirm_token: None,
                },
            )
            .await
            {
                tracing::warn!(%org,%card,"card window reconciliation: {e}");
            }
        }
        since = now;
    }
}

async fn run_regular(state: &AppState) {
    let mut cards_at: Option<std::time::Instant> = None;
    loop {
        if cards_at.is_none_or(|t| t.elapsed() >= CARDS_EVERY) {
            cards_at = Some(std::time::Instant::now());
            if let Err(e) = sync_cards(state).await {
                tracing::warn!("card checker: {e:#}");
            }
            if let Err(e) = purge_expired_nacha_files(state).await {
                tracing::warn!("nacha file purge: {e:#}");
            }
            if let Err(e) = commands::portal_payee::expire(state).await {
                tracing::warn!("portal payment details expiry: {e:#}");
            }
        }
        if let Err(e) = tick(state).await {
            tracing::warn!("payment checker: {e:#}");
        }
        if let Err(e) = auto_pay(state).await {
            tracing::warn!("auto-pay: {e:#}");
        }
        if let Err(e) = check_invites(state).await {
            tracing::warn!("invitation checker: {e:#}");
        }
        if let Err(e) = suggest_po_matches(state).await {
            tracing::warn!("po match suggester: {e:#}");
        }
        tokio::time::sleep(EVERY).await;
    }
}

/// One pass over every organization. Returns how many payments changed.
pub async fn tick(state: &AppState) -> anyhow::Result<usize> {
    let mut changed = 0;
    for org in state.store.org_ids().await? {
        let mut tx = state.store.begin(org).await?;
        let ids = store::payments_to_check(
            &mut tx,
            (state.clock)(),
            chrono::Duration::minutes(2),
            chrono::Duration::days(14),
            PER_TICK,
        )
        .await?;
        tx.rollback().await?;
        for id in ids {
            let mode = Mode::Commit {
                confirm_token: None,
            };
            match commands::run(
                state,
                &Actor::agent(org, ACTOR),
                "payment.refresh",
                json!({ "payment_id": id }),
                mode,
            )
            .await
            {
                Ok(out) if out["result"]["changed"] == true => changed += 1,
                Ok(_) => {}
                Err(e) => tracing::warn!(payment = %id, "payment checker: {e}"),
            }
        }
    }
    Ok(changed)
}

/// One pass over open invitations not checked in the last few minutes.
/// Returns how many turned into payee proposals.
pub async fn check_invites(state: &AppState) -> anyhow::Result<usize> {
    let mut proposed = 0;
    for org in state.store.org_ids().await? {
        let mut tx = state.store.begin(org).await?;
        let ids =
            store::invites_to_check(&mut tx, (state.clock)(), INVITES_EVERY, PER_TICK).await?;
        tx.rollback().await?;
        for id in ids {
            let mode = Mode::Commit {
                confirm_token: None,
            };
            match commands::run(
                state,
                &Actor::agent(org, ACTOR),
                "vendor.refresh_payee_invite",
                json!({ "invite_id": id }),
                mode,
            )
            .await
            {
                Ok(out) if !out["result"]["invite"]["proposal_id"].is_null() => proposed += 1,
                Ok(_) => {}
                // "Not responded yet" and the like: try again next time.
                Err(commands::CommandError::Conflict(_)) => {}
                Err(e) => tracing::warn!(invite = %id, "invitation checker: {e}"),
            }
            let mut tx = state.store.begin(org).await?;
            store::mark_invite_checked(&mut tx, id, (state.clock)()).await?;
            tx.commit().await?;
        }
    }
    Ok(proposed)
}

/// Pays every bill that has reached an automatic pay step. Bills that can't
/// be paid this way yet (no accepted payee, no Mercury) wait quietly.
/// Returns how many payments were attempted.
pub async fn auto_pay(state: &AppState) -> anyhow::Result<usize> {
    let mut attempted = 0;
    for org in state.store.org_ids().await? {
        // Bills wait at their pay step while the plan excludes payments.
        if !crate::entitlements::company_allows(state, org, crate::entitlements::Need::Payments)
            .await?
        {
            continue;
        }
        let actor = Actor::agent(org, "workflow");
        let ready = commands::run(
            state,
            &actor,
            "bill.list",
            json!({ "status": "ready_to_pay", "limit": PER_TICK }),
            Mode::Commit {
                confirm_token: None,
            },
        )
        .await?;
        let ids: Vec<String> = ready["result"]["bills"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|b| b["bill"]["id"].as_str().map(str::to_owned))
            .collect();
        for id in ids {
            let mode = Mode::Commit {
                confirm_token: None,
            };
            match commands::run(
                state,
                &actor,
                "bill.auto_pay",
                json!({ "bill_id": id }),
                mode,
            )
            .await
            {
                Ok(_) => attempted += 1,
                Err(commands::CommandError::Conflict(_)) => {}
                Err(e) => tracing::warn!(bill = %id, "auto-pay: {e}"),
            }
        }
    }
    Ok(attempted)
}

/// Reads card charges for every company with a card on file. Returns how
/// many bills it marked paid.
pub async fn sync_cards(state: &AppState) -> anyhow::Result<usize> {
    let mut paid = 0;
    for org in state.store.org_ids().await? {
        let mut tx = state.store.begin(org).await?;
        // Any live paying connection that holds cards with a card on
        // file (#242): card.sync reads each against its own cards.
        let mut any = false;
        for c in store::live_paying_connections(&mut tx).await? {
            if Provider::of(&c).is_ok_and(|p| p.can(Capability::Cards))
                && !store::cards::vendor_cards_at(&mut tx, c.id)
                    .await?
                    .is_empty()
            {
                any = true;
                break;
            }
        }
        tx.rollback().await?;
        if !any {
            continue;
        }
        match commands::run(
            state,
            &Actor::agent(org, ACTOR),
            "card.sync",
            json!({}),
            Mode::Commit {
                confirm_token: None,
            },
        )
        .await
        {
            Ok(out) => paid += out["result"]["paid"].as_u64().unwrap_or(0) as usize,
            Err(e) => tracing::warn!(%org, "card checker: {e}"),
        }
    }
    Ok(paid)
}

/// Clears `file_sealed` on NACHA batches that closed at least 14 days ago,
/// preserving `sha256`, totals, and audit metadata forever. Returns the total
/// number of files purged across all organizations.
pub async fn purge_expired_nacha_files(state: &AppState) -> anyhow::Result<u64> {
    let now = (state.clock)();
    let cutoff = now - chrono::Duration::days(NACHA_FILE_RETENTION_DAYS);
    let mut purged = 0u64;
    for org in state.store.org_ids().await? {
        let mut tx = state.store.begin(org).await?;
        let n = store::nacha::purge_expired_files(&mut tx, cutoff, now).await?;
        tx.commit().await?;
        purged += n;
    }
    Ok(purged)
}

/// One pass over open, unallocated bills whose vendor has active POs: runs
/// `po.match_suggest` as `workflow`. Checks reader entitlement and model
/// configuration once per company before listing, excludes unmatchable bills
/// in SQL, orders never-tried/least-recently-tried first, and advances a
/// per-org cursor across ticks so skipped bills never starve newer ones.
pub async fn suggest_po_matches(state: &AppState) -> anyhow::Result<usize> {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};
    static CURSORS: OnceLock<
        Mutex<HashMap<uuid::Uuid, store::purchase_orders::PoSuggestionCursor>>,
    > = OnceLock::new();
    let cursors = CURSORS.get_or_init(|| Mutex::new(HashMap::new()));

    let mut processed = 0;
    for org in state.store.org_ids().await? {
        if !crate::entitlements::company_allows(state, org, crate::entitlements::Need::Reader)
            .await?
        {
            continue;
        }
        let mut tx = state.store.begin(org).await?;
        let po_enabled = store::purchase_orders::company_settings(&mut tx)
            .await?
            .enabled;
        let has_model =
            state.extractor.is_some() || store::reader_key(&mut tx, org).await?.is_some();
        if !po_enabled || !has_model {
            tx.rollback().await?;
            continue;
        }
        let after = cursors.lock().unwrap().get(&org).copied();
        let rows = store::purchase_orders::bills_needing_po_suggestion(
            &mut tx,
            PER_TICK,
            payvy_domain::purchase_orders::MAX_SUGGEST_ATTEMPTS as i64,
            after,
        )
        .await?;
        tx.rollback().await?;
        if rows.len() < PER_TICK as usize {
            cursors.lock().unwrap().remove(&org);
        } else if let Some(&(id, last_tried, received_at)) = rows.last() {
            cursors
                .lock()
                .unwrap()
                .insert(org, (last_tried, received_at, id));
        }
        let actor = Actor::agent(org, "workflow");
        for (id, _, _) in rows {
            match commands::run(
                state,
                &actor,
                "po.match_suggest",
                json!({ "bill_id": id }),
                Mode::Commit {
                    confirm_token: None,
                },
            )
            .await
            {
                Ok(out) if out["result"]["skipped_reason"].is_null() => processed += 1,
                Ok(_) => {}
                Err(e) => tracing::warn!(bill = %id, "po match suggester: {e}"),
            }
        }
    }
    Ok(processed)
}
