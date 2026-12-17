//! Airwallex's webhook. A person registers
//! `/webhooks/airwallex/{connection}` in Airwallex (Developer > Webhooks,
//! events `payout.transfer.*` and `issuing.card_transaction.*`) and pastes
//! its endpoint secret into Payvy (`bank.airwallex_webhook_secret`);
//! Airwallex signs each delivery:
//!
//! ```text
//! x-timestamp: <unix milliseconds>
//! x-signature: hex(HMAC-SHA256(secret, "{x-timestamp}{raw body}"))
//! ```
//!
//! A delivery is only a nudge. Payvy never takes a payment's state or a
//! card charge's amount from it: for transfer events it runs `payment.refresh`,
//! and for `issuing.card_transaction.*` events it runs `card.sync` for that
//! card, both as the agent `bank`, asking Airwallex itself. Verified event
//! ids are stored once, so repeats and out-of-order deliveries change nothing,
//! and a missed one is caught by the checker, which keeps polling.
//! Refusals say nothing about why: the same 400 and body for a bad
//! signature, an old timestamp, a missing secret and an unknown
//! connection.

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use payvy_store as store;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::commands::{self, Mode};
use crate::{Actor, AppState, payment_worker};

/// Deliveries signed longer ago than this are refused (5 minutes).
const TOLERANCE_MS: i64 = 5 * 60 * 1000;

/// What a connection's webhook secret is sealed as.
pub fn sealed_as(connection: Uuid) -> String {
    format!("airwallex-webhook:{connection}")
}

/// Signs a body the way Airwallex does. For tests and local fakes.
pub fn sign(secret: &str, timestamp_ms: i64, body: &[u8]) -> String {
    use hmac::{Hmac, Mac};
    use sha2::Sha256;
    let mut mac =
        Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("HMAC takes any key length");
    mac.update(timestamp_ms.to_string().as_bytes());
    mac.update(body);
    hex::encode(mac.finalize().into_bytes())
}

fn refused() -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({ "message": "refused" })),
    )
        .into_response()
}

fn unavailable() -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(json!({ "message": "try again later" })),
    )
        .into_response()
}

fn received() -> Response {
    (StatusCode::OK, Json(json!({ "message": "received" }))).into_response()
}

pub async fn webhook(
    State(state): State<AppState>,
    Path(connection): Path<Uuid>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let Some(bank) = state.bank.clone() else {
        return refused();
    };
    let (Some(timestamp), Some(signature)) = (
        headers.get("x-timestamp").and_then(|v| v.to_str().ok()),
        headers.get("x-signature").and_then(|v| v.to_str().ok()),
    ) else {
        return refused();
    };
    let org = match state.store.airwallex_org_for_connection(connection).await {
        Ok(Some(org)) => org,
        Ok(None) => return refused(),
        Err(e) => {
            tracing::error!("airwallex webhook route lookup: {e:#}");
            return unavailable();
        }
    };
    // The connection, its sealed secret and whether it is still live.
    let found = async {
        let mut tx = state.store.begin(org).await?;
        let c = store::get_connection(&mut tx, connection).await?;
        let live = match &c {
            Some(c) if c.retired_at.is_none() => store::airwallex::get(&mut tx, connection).await?,
            _ => None,
        };
        tx.rollback().await?;
        anyhow::Ok(live.and_then(|d| d.webhook_secret_sealed))
    }
    .await;
    let sealed = match found {
        Ok(Some(sealed)) => sealed,
        Ok(None) => return refused(),
        Err(e) => {
            tracing::error!(%connection, "airwallex webhook lookup: {e:#}");
            return unavailable();
        }
    };
    let secret = match bank.sealer.open(org, &sealed_as(connection), &sealed) {
        Ok(s) => s,
        Err(e) => {
            tracing::error!(%connection, "airwallex webhook secret: {e:#}");
            return unavailable();
        }
    };
    let now = (state.clock)();
    if !payvy_pay::airwallex::verify_webhook(
        secret.as_bytes(),
        timestamp,
        &body,
        signature,
        now.timestamp_millis(),
        TOLERANCE_MS,
    ) {
        tracing::warn!(%connection, "airwallex webhook refused");
        return refused();
    }
    let Ok(event) = serde_json::from_slice::<Value>(&body) else {
        return refused();
    };
    let Some(event_id) = event["id"].as_str().filter(|s| !s.is_empty()) else {
        return refused();
    };
    let name = event["name"].as_str().unwrap_or("");
    // Store the event once; only a first delivery goes on to refresh.
    let first = async {
        let mut tx = state.store.begin(org).await?;
        let first =
            store::airwallex::record_webhook_event(&mut tx, org, connection, event_id, name, now)
                .await?;
        tx.commit().await?;
        anyhow::Ok(first)
    }
    .await;
    let first = match first {
        Ok(f) => f,
        Err(e) => {
            tracing::error!(%connection, "airwallex webhook record: {e:#}");
            return unavailable();
        }
    };
    if !first {
        return received();
    }
    if name.starts_with("payout.transfer.") {
        // The transfer the event is about, under `data` (newer payloads) or
        // `data.object`. Only its ids are read; its state never is.
        let data = if event["data"]["id"].is_string() {
            &event["data"]
        } else {
            &event["data"]["object"]
        };
        let transfer = data["id"].as_str().map(str::to_owned);
        let request = data["request_id"].as_str().map(str::to_owned);
        if transfer.is_none() && request.is_none() {
            return received();
        }
        // Answer at once; ask Airwallex afterwards.
        tokio::spawn(async move {
            if let Err(e) = refresh(
                &state,
                org,
                connection,
                transfer.as_deref(),
                request.as_deref(),
            )
            .await
            {
                tracing::warn!(%connection, "airwallex webhook: {e:#}");
            }
        });
        return received();
    }
    if name.starts_with("issuing.card_transaction.") {
        // Only the card id is read; amounts and statuses come from Airwallex
        // via `card.sync`, never from the webhook payload.
        let card_id = event["data"]["card_id"]
            .as_str()
            .or_else(|| event["data"]["object"]["card_id"].as_str())
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let Some(card_id) = card_id else {
            return received();
        };
        tokio::spawn(async move {
            if let Err(e) = sync_card(&state, org, connection, &card_id).await {
                tracing::warn!(%connection, "airwallex card webhook: {e:#}");
            }
        });
        return received();
    }
    received()
}

/// Runs `card.sync` as the agent `bank` for the linked card identified by
/// Airwallex's `card_id` on `connection`. Returns `true` when the card was
/// found on file and synced.
pub async fn sync_card(
    state: &AppState,
    org: Uuid,
    connection: Uuid,
    card_id: &str,
) -> anyhow::Result<bool> {
    let mut tx = state.store.begin(org).await?;
    let linked = store::cards::vendor_card_by_card(&mut tx, connection, card_id).await?;
    tx.rollback().await?;
    let Some(card) = linked else {
        return Ok(false);
    };
    let mode = Mode::Commit {
        confirm_token: None,
    };
    match commands::run(
        state,
        &Actor::agent(org, payment_worker::ACTOR),
        "card.sync",
        json!({ "vendor_card_id": card.id }),
        mode,
    )
    .await
    {
        Ok(_) => Ok(true),
        Err(e) => {
            tracing::warn!(card = %card.id, "airwallex card webhook: {e}");
            Ok(false)
        }
    }
}

/// Asks Airwallex about every payment a transfer event may concern, via
/// `payment.refresh` as the agent `bank`. Returns how many changed.
pub async fn refresh(
    state: &AppState,
    org: Uuid,
    connection: Uuid,
    transfer_id: Option<&str>,
    request_id: Option<&str>,
) -> anyhow::Result<usize> {
    let mut tx = state.store.begin(org).await?;
    let ids = store::airwallex::payments_for_transfer(&mut tx, connection, transfer_id, request_id)
        .await?;
    tx.rollback().await?;
    let mut changed = 0;
    for id in ids {
        let mode = Mode::Commit {
            confirm_token: None,
        };
        match commands::run(
            state,
            &Actor::agent(org, payment_worker::ACTOR),
            "payment.refresh",
            json!({ "payment_id": id }),
            mode,
        )
        .await
        {
            Ok(out) if out["result"]["changed"] == true => changed += 1,
            Ok(_) => {}
            Err(e) => tracing::warn!(payment = %id, "airwallex webhook: {e}"),
        }
    }
    Ok(changed)
}
