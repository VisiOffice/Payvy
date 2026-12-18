//! Renews and checks active OAuth 2.0 ledger connections through the command
//! registry (`ledger.maintain`). Runs independently of `ledger_worker` so
//! provider maintenance cannot stall queued bill or payment posts.

use payvy_store::ledger_oauth;
use serde_json::json;

use crate::{
    Actor, AppState,
    commands::{self, CommandError, Mode},
};

const EVERY: std::time::Duration = std::time::Duration::from_secs(60);
const PER_TICK: i64 = 50;

pub async fn run(state: AppState) {
    loop {
        if let Err(error) = tick(&state).await {
            tracing::warn!("Ledger OAuth maintenance: {error:#}");
        }
        tokio::time::sleep(EVERY).await;
    }
}

/// One maintenance pass across all orgs with due OAuth ledger connections.
/// Returns the number of connections successfully maintained in this pass.
pub async fn tick(state: &AppState) -> anyhow::Result<usize> {
    if state.ledger_oauth.is_empty() {
        return Ok(0);
    }
    let mut checked = 0;
    let mut attempted = 0i64;
    for org in state.store.org_ids().await? {
        let mut tx = state.store.begin(org).await?;
        let ids =
            ledger_oauth::due_oauth_connections(&mut tx, (state.clock)(), PER_TICK - attempted)
                .await?;
        tx.rollback().await?;
        for id in ids {
            attempted += 1;
            match commands::run(
                state,
                &Actor::agent(org, "ledger"),
                "ledger.maintain",
                json!({ "connection_id": id }),
                Mode::Commit {
                    confirm_token: None,
                },
            )
            .await
            {
                Ok(_) => checked += 1,
                Err(CommandError::Conflict(_) | CommandError::NotFound(_)) => {}
                Err(error) => {
                    tracing::warn!(connection = %id, "Ledger OAuth maintenance: {error}");
                }
            }
        }
        if attempted >= PER_TICK {
            break;
        }
    }
    Ok(checked)
}
