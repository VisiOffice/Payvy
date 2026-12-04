//! Outgoing webhooks: addresses a company's Admin registers to be
//! nudged when events happen. A delivery lists event ids and kinds
//! only; the receiver reads the events from the event feed. Secrets are
//! sealed with PAYVY_SECRETS_KEY and shown exactly once.

use payvy_domain::webhooks::{check_url_shape, valid_kind_pattern};
use payvy_store as store;
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use super::{CommandError, Cx};

fn endpoint_view_bare(e: &store::webhooks::WebhookEndpoint) -> Value {
    json!({
        "id": e.id, "url": e.url, "kinds": e.kinds, "status": e.status,
        "delivered_through_id": e.delivered_through_id,
        "consecutive_failures": e.consecutive_failures,
        "next_attempt_at": e.next_attempt_at,
        "last_success_at": e.last_success_at,
        "last_failure_at": e.last_failure_at,
        "last_status_code": e.last_status_code,
        "created_by": e.created_by, "created_at": e.created_at,
        "previous_secret_until": e.previous_secret_until,
    })
}

fn new_secret() -> String {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).expect("system randomness");
    hex::encode(bytes)
}

fn validate_kinds(kinds: &Option<Vec<String>>) -> Result<Vec<String>, CommandError> {
    let kinds = kinds.clone().unwrap_or_default();
    if kinds.len() > 20 {
        return Err(CommandError::Invalid("kinds is at most 20 entries".into()));
    }
    for k in &kinds {
        if !valid_kind_pattern(k) {
            return Err(CommandError::Invalid(format!(
                "kind '{k}' is not an event kind or a prefix ending in .*"
            )));
        }
    }
    Ok(kinds)
}

/// Registration-time address check: shape, then resolve and check
/// every address, as at delivery time.
async fn validate_url(url: &str) -> Result<(), CommandError> {
    check_url_shape(url, cfg!(debug_assertions)).map_err(CommandError::Invalid)?;
    crate::webhook_delivery::resolve_checked(url)
        .await
        .map_err(|word| {
            CommandError::Invalid(if word == "refused_address" {
                "the address resolves to a private, loopback or link-local address; refusing to send to it".into()
            } else if word == "connect" {
                "the address could not be resolved".into()
            } else {
                word
            })
        })?;
    Ok(())
}

async fn must_endpoint(
    cx: &mut Cx<'_>,
    id: Uuid,
) -> Result<store::webhooks::WebhookEndpoint, CommandError> {
    store::webhooks::lock_endpoint(&mut cx.tx, id)
        .await?
        .filter(|e| e.status != "deleted")
        .ok_or(CommandError::NotFound("webhook endpoint"))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Create {
    url: String,
    kinds: Option<Vec<String>>,
}

pub async fn create(cx: &mut Cx<'_>, input: Create) -> Result<Value, CommandError> {
    let kinds = validate_kinds(&input.kinds)?;
    validate_url(&input.url).await?;
    if store::webhooks::count_live_endpoints(&mut cx.tx).await? >= 10 {
        return Err(CommandError::Conflict(
            "a company may have at most 10 webhook endpoints".into(),
        ));
    }
    let sealer = &cx.bank()?.sealer;
    let id = Uuid::new_v4();
    let secret = new_secret();
    let sealed = sealer.seal(cx.org, &crate::webhook_worker::secret_purpose(id), &secret)?;
    let through = store::webhooks::newest_event_id(&mut cx.tx).await?;
    let endpoint = store::webhooks::insert_endpoint(
        &mut cx.tx,
        id,
        cx.org,
        &input.url,
        &kinds,
        &sealed,
        through,
        &cx.actor.name,
        cx.now,
    )
    .await?;
    cx.emit(
        "webhook.created",
        endpoint.id,
        json!({ "endpoint_id": endpoint.id, "url": endpoint.url, "kinds": endpoint.kinds }),
    )
    .await?;
    // The secret is shown once, here; it is never stored in the clear,
    // and never appears in a list, an event or a delivery record.
    Ok(json!({ "endpoint": endpoint_view_bare(&endpoint), "secret": secret }))
}

pub async fn list(cx: &mut Cx<'_>) -> Result<Value, CommandError> {
    let mut out = Vec::new();
    for e in store::webhooks::list_endpoints(&mut cx.tx).await? {
        let last = store::webhooks::last_delivery(&mut cx.tx, e.id).await?;
        let mut view = endpoint_view_bare(&e);
        view["last_delivery"] = json!(last);
        out.push(view);
    }
    Ok(json!({ "endpoints": out }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Update {
    endpoint_id: Uuid,
    kinds: Option<Vec<String>>,
    url: Option<String>,
}

pub async fn update(cx: &mut Cx<'_>, input: Update) -> Result<Value, CommandError> {
    let endpoint = must_endpoint(cx, input.endpoint_id).await?;
    let kinds = match &input.kinds {
        Some(_) => Some(validate_kinds(&input.kinds)?),
        None => None,
    };
    let url = input
        .url
        .as_deref()
        .map(str::trim)
        .filter(|u| !u.is_empty());
    let kinds_change = kinds.as_ref().is_some_and(|k| *k != endpoint.kinds);
    let url_change = url.is_some_and(|u| u != endpoint.url);
    if !kinds_change && !url_change {
        return Err(CommandError::Conflict(
            "that changes nothing: give a new url or different kinds".into(),
        ));
    }
    let mut current = endpoint;
    if url_change {
        validate_url(url.unwrap()).await?;
        current =
            store::webhooks::update_endpoint_url(&mut cx.tx, current.id, url.unwrap()).await?;
    }
    if kinds_change {
        current =
            store::webhooks::update_endpoint_kinds(&mut cx.tx, current.id, kinds.as_ref().unwrap())
                .await?;
    }
    cx.emit(
        "webhook.updated",
        current.id,
        json!({ "endpoint_id": current.id, "url": current.url, "kinds": current.kinds }),
    )
    .await?;
    Ok(json!({ "endpoint": endpoint_view_bare(&current) }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ById {
    endpoint_id: Uuid,
}

pub async fn pause(cx: &mut Cx<'_>, input: ById) -> Result<Value, CommandError> {
    let endpoint = must_endpoint(cx, input.endpoint_id).await?;
    if endpoint.status == "paused" {
        return Err(CommandError::Conflict(
            "this webhook is already paused".into(),
        ));
    }
    let updated = store::webhooks::set_endpoint_status(
        &mut cx.tx,
        endpoint.id,
        "paused",
        endpoint.next_attempt_at,
    )
    .await?;
    cx.emit(
        "webhook.paused",
        updated.id,
        json!({ "endpoint_id": updated.id }),
    )
    .await?;
    Ok(json!({ "endpoint": endpoint_view_bare(&updated) }))
}

pub async fn resume(cx: &mut Cx<'_>, input: ById) -> Result<Value, CommandError> {
    let endpoint = must_endpoint(cx, input.endpoint_id).await?;
    if endpoint.status == "active" {
        return Err(CommandError::Conflict(
            "this webhook is already active".into(),
        ));
    }
    // Resuming continues from delivered_through_id: nothing was lost.
    let updated =
        store::webhooks::set_endpoint_status(&mut cx.tx, endpoint.id, "active", cx.now).await?;
    cx.emit(
        "webhook.resumed",
        updated.id,
        json!({ "endpoint_id": updated.id }),
    )
    .await?;
    Ok(json!({ "endpoint": endpoint_view_bare(&updated) }))
}

pub async fn rotate_secret(cx: &mut Cx<'_>, input: ById) -> Result<Value, CommandError> {
    let endpoint = must_endpoint(cx, input.endpoint_id).await?;
    let sealer = &cx.bank()?.sealer;
    let secret = new_secret();
    let sealed = sealer.seal(
        cx.org,
        &crate::webhook_worker::secret_purpose(endpoint.id),
        &secret,
    )?;
    let until = cx.now + chrono::Duration::hours(24);
    let updated =
        store::webhooks::rotate_endpoint_secret(&mut cx.tx, endpoint.id, &sealed, until).await?;
    cx.emit(
        "webhook.secret_rotated",
        updated.id,
        json!({ "endpoint_id": updated.id, "previous_secret_until": until }),
    )
    .await?;
    // Shown once, as at creation. The previous secret keeps signing
    // alongside it for 24 hours.
    Ok(json!({ "endpoint": endpoint_view_bare(&updated), "secret": secret }))
}

pub async fn delete(cx: &mut Cx<'_>, input: ById) -> Result<Value, CommandError> {
    let endpoint = must_endpoint(cx, input.endpoint_id).await?;
    let updated = store::webhooks::set_endpoint_status(
        &mut cx.tx,
        endpoint.id,
        "deleted",
        endpoint.next_attempt_at,
    )
    .await?;
    cx.emit(
        "webhook.deleted",
        updated.id,
        json!({ "endpoint_id": updated.id }),
    )
    .await?;
    Ok(json!({ "endpoint": endpoint_view_bare(&updated) }))
}

pub async fn test(cx: &mut Cx<'_>, input: ById) -> Result<Value, CommandError> {
    let endpoint = store::webhooks::get_endpoint(&mut cx.tx, input.endpoint_id)
        .await?
        .filter(|e| e.status != "deleted")
        .ok_or(CommandError::NotFound("webhook endpoint"))?;
    if cx.preview {
        return Ok(json!({ "would_send": true, "endpoint": endpoint_view_bare(&endpoint) }));
    }
    let sealer = &cx.bank()?.sealer;
    let purpose = crate::webhook_worker::secret_purpose(endpoint.id);
    let mut secrets = vec![sealer.open(cx.org, &purpose, &endpoint.secret_sealed)?];
    if let (Some(prev), Some(until)) = (
        &endpoint.previous_secret_sealed,
        endpoint.previous_secret_until,
    ) && until > cx.now
    {
        secrets.push(sealer.open(cx.org, &purpose, prev)?);
    }
    let delivery = store::webhooks::insert_delivery(
        &mut cx.tx,
        cx.org,
        endpoint.id,
        endpoint.delivered_through_id,
        endpoint.delivered_through_id,
        0,
        endpoint.consecutive_failures + 1,
        cx.now,
    )
    .await?;
    let body = crate::webhook_worker::test_body(
        endpoint.id,
        delivery.id,
        endpoint.delivered_through_id,
        cx.now,
    );
    let outcome =
        crate::webhook_delivery::deliver(&endpoint.url, &body, &secrets, cx.now.timestamp()).await;
    store::webhooks::finish_delivery(
        &mut cx.tx,
        delivery.id,
        if outcome.delivered() {
            "delivered"
        } else {
            "failed"
        },
        outcome.failure,
        outcome.status_code,
        cx.now,
    )
    .await?;
    let rows = store::webhooks::deliveries_for(&mut cx.tx, endpoint.id, 1).await?;
    Ok(json!({
        "delivery": rows.first(),
        "status_code": outcome.status_code,
        "failure": outcome.failure,
        "endpoint": endpoint_view_bare(&endpoint),
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Deliveries {
    endpoint_id: Uuid,
    limit: Option<i64>,
}

pub async fn deliveries(cx: &mut Cx<'_>, input: Deliveries) -> Result<Value, CommandError> {
    let endpoint = store::webhooks::get_endpoint(&mut cx.tx, input.endpoint_id)
        .await?
        .ok_or(CommandError::NotFound("webhook endpoint"))?;
    let limit = input.limit.unwrap_or(50).clamp(1, 200);
    let rows = store::webhooks::deliveries_for(&mut cx.tx, endpoint.id, limit).await?;
    Ok(json!({ "deliveries": rows }))
}
