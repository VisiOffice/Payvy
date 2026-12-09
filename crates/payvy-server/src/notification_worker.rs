//! Workflow notification reconciliation, independent of bank configuration.
//! Time-based holds, role changes and reminders are picked up without a new event.
use crate::{
    Actor, AppState,
    commands::{self, CommandError, Mode},
};
use payvy_store as store;
use serde_json::json;
use uuid::Uuid;

pub async fn run(state: AppState) {
    loop {
        if let Err(e) = tick(&state).await {
            tracing::warn!("notification worker: {e:#}");
        }
        tokio::time::sleep(std::time::Duration::from_secs(60)).await;
    }
}
async fn reconcile(state: &AppState, org: Uuid) -> anyhow::Result<()> {
    let actor = Actor::agent(org, "notifications");
    let mut tx = state.store.begin(org).await?;
    let enabled = store::notification_settings(&mut tx, org).await?.enabled;
    tx.rollback().await?;
    if !enabled {
        return Ok(());
    }
    let mut after = None;
    loop {
        let mut tx = state.store.begin(org).await?;
        let ids = store::notification_bill_page(&mut tx, after).await?;
        tx.rollback().await?;
        if ids.is_empty() {
            break;
        }
        after = ids.last().copied();
        for id in ids {
            match commands::run(
                state,
                &actor,
                "notification.queue",
                json!({"bill_id":id}),
                Mode::Commit {
                    confirm_token: None,
                },
            )
            .await
            {
                Ok(_) | Err(CommandError::Conflict(_)) => {}
                Err(e) => tracing::warn!(bill=%id,"notification queue: {e}"),
            }
        }
    }
    // Open requests: reviewers, completers and sent-back requesters. Closed
    // requests are never backfilled; their notices are queued at closing.
    let mut after = None;
    loop {
        let mut tx = state.store.begin(org).await?;
        let ids = store::notification_request_page(&mut tx, after).await?;
        tx.rollback().await?;
        if ids.is_empty() {
            break;
        }
        after = ids.last().copied();
        for id in ids {
            match commands::run(
                state,
                &actor,
                "request_notification.queue",
                json!({"request_id":id}),
                Mode::Commit {
                    confirm_token: None,
                },
            )
            .await
            {
                Ok(_) | Err(CommandError::Conflict(_)) => {}
                Err(e) => tracing::warn!(request=%id,"request notification queue: {e}"),
            }
        }
    }
    Ok(())
}

/// Delivers due notices of one kind through `command`, five at a time. No
/// lock is held during mail delivery.
async fn deliver_due(
    state: &AppState,
    org: Uuid,
    ids: Vec<Uuid>,
    command: &'static str,
    key: &'static str,
) -> usize {
    let mut changed = 0;
    for batch in ids.chunks(5) {
        let mut tasks = tokio::task::JoinSet::new();
        for &id in batch {
            let state = state.clone();
            tasks.spawn(async move {
                commands::run(
                    &state,
                    &Actor::agent(org, "notifications"),
                    command,
                    json!({ key: id }),
                    Mode::Commit {
                        confirm_token: None,
                    },
                )
                .await
            });
        }
        while let Some(result) = tasks.join_next().await {
            match result {
                Ok(Ok(_)) => changed += 1,
                Ok(Err(CommandError::Conflict(_))) => {}
                Ok(Err(e)) => tracing::warn!("{command}: {e}"),
                Err(e) => tracing::warn!("{command} task: {e}"),
            }
        }
    }
    changed
}
/// Returns delivery attempts/cancellations settled through the command API.
pub async fn tick(state: &AppState) -> anyhow::Result<usize> {
    let mut changed = 0;
    for org in state.store.org_ids().await? {
        if let Err(e) = reconcile(state, org).await {
            tracing::warn!(%org,"notification reconciliation: {e:#}");
        }
        let now = (state.clock)();
        let mut tx = state.store.begin(org).await?;
        let remittances = store::remittances_due(&mut tx, now).await?;
        let bills = store::notifications_due(&mut tx, now).await?;
        let requests = store::request_notifications_due(&mut tx, now).await?;
        let messages = store::bill_messages::notices_due(&mut tx, now).await?;
        tx.rollback().await?;
        changed += deliver_due(
            state,
            org,
            remittances,
            "remittance.deliver",
            "remittance_id",
        )
        .await;
        changed += deliver_due(state, org, bills, "notification.deliver", "notification_id").await;
        changed += deliver_due(
            state,
            org,
            requests,
            "request_notification.deliver",
            "notification_id",
        )
        .await;
        changed += deliver_due(state, org, messages, "bill.message_deliver", "notice_id").await;
    }
    Ok(changed)
}
