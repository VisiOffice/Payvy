//! Optional scheduled background catalog refresh for active ledger connections.
//!
//! Disabled unless `PAYVY_LEDGER_SYNC_INTERVAL_SECS` is configured (minimum 300
//! seconds). Runs independently of `ledger_worker` and `ledger_oauth_worker` so
//! a slow catalog sync never stalls queued bill/payment posts or token refresh.
//! Manual `ledger.sync` (and **Sync now** in Settings → Ledger) always remain
//! available regardless of whether scheduled sync is enabled.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use chrono::{DateTime, Utc};
use payvy_store::{self as store, ledger_oauth};
use serde_json::json;
use uuid::Uuid;

use crate::{
    Actor, AppState,
    commands::{self, CommandError, Mode},
};

const EVERY: Duration = Duration::from_secs(60);
const PER_TICK: usize = 10;
const FAILURE_COOLDOWN_SECS: i64 = 15 * 60;
pub const MIN_INTERVAL_SECS: u64 = 300;
pub const MAX_INTERVAL_SECS: u64 = 7 * 24 * 60 * 60;

/// Validate `PAYVY_LEDGER_SYNC_INTERVAL_SECS`. `None` or `Some(0)` disables
/// scheduled background catalog sync; values below 300 seconds or above 7 days
/// (604,800 seconds) are refused at startup.
pub fn parse_interval(seconds: Option<u64>) -> anyhow::Result<Option<Duration>> {
    match seconds {
        None | Some(0) => Ok(None),
        Some(s) if !(MIN_INTERVAL_SECS..=MAX_INTERVAL_SECS).contains(&s) => anyhow::bail!(
            "PAYVY_LEDGER_SYNC_INTERVAL_SECS must be between {MIN_INTERVAL_SECS} and {MAX_INTERVAL_SECS} seconds (or 0/unset to disable)"
        ),
        Some(s) => Ok(Some(Duration::from_secs(s))),
    }
}

/// Stateful scheduler tracking per-connection failure cooldowns across ticks.
pub struct LedgerSyncScheduler {
    interval: Duration,
    cooldowns: Mutex<HashMap<Uuid, DateTime<Utc>>>,
}

impl LedgerSyncScheduler {
    pub fn new(interval: Duration) -> Self {
        Self {
            interval,
            cooldowns: Mutex::new(HashMap::new()),
        }
    }

    /// Run one pass across all organizations, syncing at most `PER_TICK` due
    /// active ledger connections. Returns the number of connections synced.
    pub async fn tick(&self, state: &AppState) -> anyhow::Result<usize> {
        let interval = chrono::Duration::from_std(self.interval)
            .unwrap_or_else(|_| chrono::Duration::seconds(MIN_INTERVAL_SECS as i64));
        let failure_backoff =
            std::cmp::min(interval, chrono::Duration::seconds(FAILURE_COOLDOWN_SECS));
        let mut synced = 0usize;
        let mut attempted = 0usize;

        for org in state.store.org_ids().await? {
            if attempted >= PER_TICK {
                break;
            }
            let now = (state.clock)();
            let due_connection = {
                let mut tx = state.store.begin(org).await?;
                let conn = store::live_ledger_connection_read(&mut tx).await?;
                let candidate = match conn {
                    Some(c) if c.status == "active" => {
                        let needs_reauth = if c.auth_kind == "authorization_code" {
                            ledger_oauth::get_oauth_tokens(&mut tx, c.id)
                                .await?
                                .is_some_and(|t| t.needs_reauth)
                        } else {
                            false
                        };
                        if needs_reauth { None } else { Some(c) }
                    }
                    _ => None,
                };
                tx.rollback().await?;
                candidate
            };
            let Some(conn) = due_connection else {
                continue;
            };
            if self
                .cooldowns
                .lock()
                .expect("ledger sync cooldowns")
                .get(&conn.id)
                .is_some_and(|until| now < *until)
            {
                continue;
            }
            let due = conn
                .catalog_synced_at
                .is_none_or(|last| now.signed_duration_since(last) >= interval);
            if !due {
                continue;
            }

            attempted += 1;
            match commands::run(
                state,
                &Actor::agent(org, "ledger"),
                "ledger.sync",
                json!({}),
                Mode::Commit {
                    confirm_token: None,
                },
            )
            .await
            {
                Ok(_) => {
                    self.cooldowns
                        .lock()
                        .expect("ledger sync cooldowns")
                        .remove(&conn.id);
                    synced += 1;
                }
                Err(CommandError::Ledger {
                    code: "needs_auth", ..
                }) => {
                    tracing::warn!(
                        org = %org,
                        connection = %conn.id,
                        "Scheduled ledger catalog sync skipped: connection needs authentication"
                    );
                    self.cooldowns
                        .lock()
                        .expect("ledger sync cooldowns")
                        .insert(conn.id, now + interval);
                }
                Err(error) => {
                    tracing::warn!(
                        org = %org,
                        connection = %conn.id,
                        "Scheduled ledger catalog sync failed: {error}"
                    );
                    self.cooldowns
                        .lock()
                        .expect("ledger sync cooldowns")
                        .insert(conn.id, now + failure_backoff);
                }
            }
        }
        Ok(synced)
    }
}

/// Runs until the process stops.
pub async fn run(state: AppState, interval: Duration) {
    let scheduler = LedgerSyncScheduler::new(interval);
    loop {
        if let Err(error) = scheduler.tick(&state).await {
            tracing::warn!("Scheduled ledger catalog sync: {error:#}");
        }
        tokio::time::sleep(EVERY).await;
    }
}
