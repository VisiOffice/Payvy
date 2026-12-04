//! The webhook sender: a short tick claims due endpoints (one attempt
//! in flight each), commits the `sending` row, does the HTTP with no
//! transaction or lock held, then records the outcome in a new
//! transaction. Only a 2xx advances an endpoint's cursor; a late result
//! for an endpoint that changed meanwhile is history only.

use std::time::Duration;

use chrono::{Duration as ChronoDuration, Utc};
use payvy_domain::webhooks::{FAILING_AFTER_SECONDS, backoff_seconds, kind_matches};
use payvy_store as store;
use serde_json::json;
use uuid::Uuid;

use crate::commands::events::EVENT_CURSOR_MARGIN_SECONDS;
use crate::{AppState, webhook_delivery};

const EVERY: Duration = Duration::from_secs(15);
const PAGE: usize = 500;
/// How soon an endpoint with nothing waiting is looked at again. Each
/// look is one query, and this is the longest a nudge waits behind an
/// idle check (a minute here made a delivery take over a minute).
const IDLE_SECONDS: i64 = 15;

pub async fn run(state: AppState) {
    loop {
        if let Err(e) = tick(&state).await {
            tracing::warn!("webhook worker: {e:#}");
        }
        tokio::time::sleep(EVERY).await;
    }
}

/// One pass over every organization. Returns deliveries attempted.
pub async fn tick(state: &AppState) -> anyhow::Result<usize> {
    let mut attempted = 0;
    for org in state.store.org_ids().await? {
        while let Some(prepared) = claim(state, org).await? {
            attempted += 1;
            send_and_record(state, org, prepared).await?;
        }
    }
    Ok(attempted)
}

/// What a claim committed: everything the send needs, read under the
/// claim's lock.
struct Prepared {
    delivery_id: Uuid,
    endpoint_id: Uuid,
    url: String,
    secret_sealed: Vec<u8>,
    previous_secret_sealed: Option<Vec<u8>>,
    previous_secret_until: Option<chrono::DateTime<Utc>>,
    body: String,
    through: i64,
    more: bool,
}

/// Claim one due endpoint in one transaction and commit the `sending`
/// row. Events are held back by the feed's margin, as in `event.list`.
async fn claim(state: &AppState, org: Uuid) -> anyhow::Result<Option<Prepared>> {
    let now = (state.clock)();
    let mut tx = state.store.begin(org).await?;
    let Some(endpoint) = store::webhooks::claim_due_endpoint(&mut tx, now).await? else {
        tx.rollback().await?;
        return Ok(None);
    };
    store::webhooks::close_stale_sending(&mut tx, endpoint.id, now).await?;
    let not_after = now - ChronoDuration::seconds(EVENT_CURSOR_MARGIN_SECONDS);
    let fetched = store::list_events_after(
        &mut tx,
        None,
        &[],
        endpoint.delivered_through_id,
        not_after,
        (PAGE + 1) as i64,
    )
    .await?;
    let matching: Vec<&store::Event> = fetched
        .iter()
        .filter(|e| kind_matches(&endpoint.kinds, &e.kind))
        .collect();
    if matching.is_empty() {
        match fetched.last() {
            // Events happened, none of a kind this endpoint asked for:
            // step past them, or a matching event further on would never
            // be reached. A full page means more to look through now.
            Some(last) => {
                let next = if fetched.len() > PAGE {
                    now
                } else {
                    now + ChronoDuration::seconds(IDLE_SECONDS)
                };
                store::webhooks::skip_events(&mut tx, endpoint.id, last.id, next).await?;
            }
            // Nothing to say yet: check again shortly, don't spin.
            None => {
                store::webhooks::set_next_attempt(
                    &mut tx,
                    endpoint.id,
                    now + ChronoDuration::seconds(IDLE_SECONDS),
                )
                .await?;
            }
        }
        tx.commit().await?;
        return Ok(None);
    }
    let page: Vec<&store::Event> = matching.iter().take(PAGE).copied().collect();
    let more = matching.len() > PAGE || fetched.len() > PAGE;
    let through = page.last().map_or(endpoint.delivered_through_id, |e| e.id);
    let delivery = store::webhooks::insert_delivery(
        &mut tx,
        org,
        endpoint.id,
        endpoint.delivered_through_id,
        through,
        page.len() as i32,
        endpoint.consecutive_failures + 1,
        now,
    )
    .await?;
    let body = json!({
        "delivery_id": delivery.id,
        "endpoint_id": endpoint.id,
        "sent_at": now.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        "after_id": endpoint.delivered_through_id,
        "through_id": through,
        "more": more,
        "events": page.iter().map(|e| json!({
            "id": e.id, "kind": e.kind, "entity_id": e.entity_id, "created_at": e.at,
        })).collect::<Vec<_>>(),
    })
    .to_string();
    let prepared = Prepared {
        delivery_id: delivery.id,
        endpoint_id: endpoint.id,
        url: endpoint.url.clone(),
        secret_sealed: endpoint.secret_sealed.clone(),
        previous_secret_sealed: endpoint.previous_secret_sealed.clone(),
        previous_secret_until: endpoint.previous_secret_until,
        body,
        through,
        more,
    };
    tx.commit().await?;
    Ok(Some(prepared))
}

async fn send_and_record(state: &AppState, org: Uuid, prepared: Prepared) -> anyhow::Result<()> {
    let now = (state.clock)();
    // Unseal outside any transaction. (tick never claims without a
    // secrets key; this return is only defensive.)
    let Some(bank) = state.bank.as_ref() else {
        return Ok(());
    };
    let purpose = secret_purpose(prepared.endpoint_id);
    let opened = (|| -> anyhow::Result<Vec<String>> {
        let mut secrets = vec![bank.sealer.open(org, &purpose, &prepared.secret_sealed)?];
        if let (Some(prev), Some(until)) = (
            &prepared.previous_secret_sealed,
            prepared.previous_secret_until,
        ) && until > now
        {
            secrets.push(bank.sealer.open(org, &purpose, prev)?);
        }
        Ok(secrets)
    })();
    let outcome = match opened {
        Ok(secrets) => {
            webhook_delivery::deliver(&prepared.url, &prepared.body, &secrets, now.timestamp())
                .await
        }
        Err(e) => {
            // A local configuration error, recorded like any other
            // failure (the cursor does not move).
            tracing::warn!(endpoint = %prepared.endpoint_id, "webhook secret: {e:#}");
            webhook_delivery::Outcome {
                status_code: None,
                failure: Some("connect"),
            }
        }
    };

    let recorded_at = (state.clock)();
    let mut tx = state.store.begin(org).await?;
    let Some(current) = store::webhooks::lock_endpoint(&mut tx, prepared.endpoint_id).await? else {
        tx.rollback().await?;
        return Ok(());
    };
    let changed = current.status != "active"
        || current.url != prepared.url
        || current.secret_sealed != prepared.secret_sealed;
    store::webhooks::finish_delivery(
        &mut tx,
        prepared.delivery_id,
        if outcome.delivered() {
            "delivered"
        } else {
            "failed"
        },
        outcome.failure,
        outcome.status_code,
        recorded_at,
    )
    .await?;
    if changed {
        // Paused, deleted, or its URL or secret changed since the
        // claim: the result is history, and moves no cursor or health.
        tx.commit().await?;
        return Ok(());
    }
    if outcome.delivered() {
        let next = if prepared.more {
            recorded_at
        } else {
            recorded_at + ChronoDuration::seconds(IDLE_SECONDS)
        };
        store::webhooks::record_success(
            &mut tx,
            prepared.endpoint_id,
            prepared.through,
            outcome.status_code.unwrap_or(200),
            next,
            recorded_at,
        )
        .await?;
    } else {
        let failures = current.consecutive_failures + 1;
        let next = recorded_at + ChronoDuration::seconds(backoff_seconds(failures));
        store::webhooks::record_failure(
            &mut tx,
            prepared.endpoint_id,
            outcome.status_code,
            next,
            recorded_at,
        )
        .await?;
        if let Some(start) =
            store::webhooks::failure_streak_start(&mut tx, prepared.endpoint_id).await?
            && recorded_at - start >= ChronoDuration::seconds(FAILING_AFTER_SECONDS)
        {
            store::webhooks::set_failing(&mut tx, prepared.endpoint_id).await?;
        }
    }
    tx.commit().await?;
    Ok(())
}

pub fn secret_purpose(endpoint_id: Uuid) -> String {
    format!("webhook:{endpoint_id}")
}

/// The body of a test delivery: equal cursors, no events.
pub fn test_body(
    endpoint_id: Uuid,
    delivery_id: Uuid,
    through: i64,
    now: chrono::DateTime<Utc>,
) -> String {
    json!({
        "delivery_id": delivery_id,
        "endpoint_id": endpoint_id,
        "sent_at": now.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        "after_id": through,
        "through_id": through,
        "more": false,
        "test": true,
        "events": [],
    })
    .to_string()
}
