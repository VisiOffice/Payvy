//! Workflow emails about requests (docs/requests.md, docs/notifications.md).
//!
//! The same outbox discipline as bill notices (`notifications.rs`): claim
//! and commit `sending` before the non-idempotent provider call, hold no
//! lock across it, never replay an uncertain send. An email is a notice,
//! never an approval: it links to the request, where fresh access decides.
//!
//! Open notices (`approve`, `complete`, `sent_back`) are reconciled by the
//! notification worker through `request_notification.queue`. Terminal ones
//! (`completed`, `declined`) are queued only in the transaction that closes
//! the request (`queue_closing`), so switching notifications on never
//! emails anyone about requests that closed before.
use super::notifications::{auth, line};
use super::requests::{NoticeTargets, notice_targets};
use super::{CommandError, Cx};
use crate::mailer::{DeliveryFailure, Mail};
use chrono::Duration;
use payvy_domain::requests::Outcome;
use payvy_store::requests as st;
use payvy_store::{self as store, RequestNotification};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

const OPEN: [&str; 3] = ["approve", "complete", "sent_back"];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RequestInput {
    request_id: Uuid,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Deliver {
    notification_id: Uuid,
}

pub async fn list(cx: &mut Cx<'_>, input: RequestInput) -> Result<Value, CommandError> {
    // Loading checks the caller may see the request.
    notice_targets(cx, input.request_id, false).await?;
    Ok(json!({
        "notifications": store::request_notification_history(&mut cx.tx, input.request_id).await?
    }))
}

fn fresh(
    t: &NoticeTargets,
    kind: &str,
    person: &store::Person,
    reminder: i32,
    cx: &Cx<'_>,
) -> RequestNotification {
    RequestNotification {
        id: Uuid::new_v4(),
        request_id: t.request.id,
        revision: t.request.revision,
        step_id: t.step_id.clone(),
        kind: kind.to_owned(),
        person_id: person.id,
        actor: person.actor.clone(),
        email: person.email.clone(),
        reminder,
        status: "queued".into(),
        attempts: 0,
        created_at: cx.now,
        next_attempt_at: cx.now,
        attempted_at: None,
        finished_at: None,
        reason: None,
    }
}

async fn insert(cx: &mut Cx<'_>, n: &RequestNotification) -> Result<bool, CommandError> {
    if !store::insert_request_notification(&mut cx.tx, cx.org, n).await? {
        return Ok(false);
    }
    cx.emit(
        "request_notification.queued",
        n.request_id,
        json!({"notification_id": n.id, "request_id": n.request_id, "actor": n.actor,
               "kind": n.kind, "revision": n.revision, "step_id": n.step_id, "reminder": n.reminder}),
    )
    .await?;
    Ok(true)
}

/// Queues the open notices now due on one request: a first notice to each
/// person who can act, and approval reminders 48 hours after the first and
/// daily after that, at most three, while reminders are on.
pub async fn queue(cx: &mut Cx<'_>, input: RequestInput) -> Result<Value, CommandError> {
    let settings = store::notification_settings(&mut cx.tx, cx.org).await?;
    if !settings.enabled {
        return Err(CommandError::Conflict(
            "company notifications are off".into(),
        ));
    }
    auth(cx)?;
    let t = notice_targets(cx, input.request_id, true).await?;
    let Some(kind) = t.kind.filter(|k| OPEN.contains(k)) else {
        return Err(CommandError::Conflict(
            "no new notifications are due for this request".into(),
        ));
    };
    let mut queued = vec![];
    for person in &t.recipients {
        let latest = store::request_notification_latest(
            &mut cx.tx,
            t.request.id,
            t.request.revision,
            &t.step_id,
            kind,
            person.id,
        )
        .await?;
        let reminder = match latest {
            None => 0,
            Some(n)
                if settings.reminders
                    && kind == "approve"
                    && n.reminder < 3
                    && matches!(n.status.as_str(), "sent" | "logged")
                    && n.finished_at.is_some_and(|at| {
                        at + Duration::hours(if n.reminder == 0 { 48 } else { 24 }) <= cx.now
                    }) =>
            {
                n.reminder + 1
            }
            _ => continue,
        };
        let n = fresh(&t, kind, person, reminder, cx);
        if insert(cx, &n).await? {
            queued.push(n.id);
        }
    }
    if queued.is_empty() {
        return Err(CommandError::Conflict(
            "no new notifications are due for this request".into(),
        ));
    }
    Ok(json!({ "queued": queued }))
}

/// Queues the `completed` or `declined` notice for a request just closed in
/// this transaction. Best effort: with notifications off or no sender
/// configured it does nothing, and it never fails the close for that.
pub(super) async fn queue_closing(cx: &mut Cx<'_>, request_id: Uuid) -> Result<(), CommandError> {
    if !store::notification_settings(&mut cx.tx, cx.org)
        .await?
        .enabled
        || auth(cx).is_err()
    {
        return Ok(());
    }
    let t = notice_targets(cx, request_id, false).await?;
    let Some(kind) = t.kind.filter(|k| !OPEN.contains(k)) else {
        return Ok(());
    };
    for person in &t.recipients {
        let n = fresh(&t, kind, person, 0, cx);
        insert(cx, &n).await?;
    }
    Ok(())
}

async fn finish(
    cx: &mut Cx<'_>,
    n: &RequestNotification,
    status: &str,
    reason: Option<&str>,
    retry: Option<chrono::DateTime<chrono::Utc>>,
) -> Result<Value, CommandError> {
    store::finish_request_notification(&mut cx.tx, n.id, status, reason, (cx.clock)(), retry)
        .await?;
    cx.emit(
        "request_notification.delivery",
        n.request_id,
        json!({"notification_id": n.id, "request_id": n.request_id, "actor": n.actor, "kind": n.kind,
               "revision": n.revision, "step_id": n.step_id, "reminder": n.reminder,
               "status": status, "reason": reason, "retry_at": retry}),
    )
    .await?;
    Ok(json!({"notification": store::request_notification_get(&mut cx.tx, n.id).await?}))
}

fn money(cents: i64) -> String {
    format!("${}.{:02}", cents / 100, cents % 100)
}

/// The subject and text of one notice. Only what the recipient may see on
/// the request itself: never duplicates, bank details, other vendors or
/// custom answers. Everything a person typed goes through `line`.
fn compose(
    company: &str,
    t: &NoticeTargets,
    n: &RequestNotification,
    names: &[(String, String)],
    public_url: &str,
) -> (String, String) {
    let name = |actor: &str| {
        line(
            names
                .iter()
                .find(|(a, _)| a == actor)
                .map_or(actor, |(_, n)| n.as_str()),
        )
    };
    let workflow = line(&t.workflow_name);
    let vendor = t.vendor.as_deref().map_or("untitled".into(), line);
    let about = match t.amount_cents {
        Some(c) => format!("{vendor}, {}", money(c)),
        None => vendor.clone(),
    };
    let link = format!("{public_url}/requests/{}", t.request.id);
    let (subject, body) = match n.kind.as_str() {
        "approve" => (
            format!(
                "{}Request approval needed",
                if n.reminder > 0 { "Reminder: " } else { "" }
            ),
            format!(
                "{} needs your approval for {} on a {workflow} request ({about}), requested by {}.\n\nOpen the request and sign in to review it:\n{link}\n\nThis email does not approve the request. Its current workflow and your access determine what you can do.",
                line(company),
                line(&t.step_label),
                name(&t.request.requested_by),
            ),
        ),
        "complete" => (
            "Request ready to complete".into(),
            format!(
                "All approval steps are done for {workflow} ({about}). Open the request to {}:\n{link}\n\nThis email does not complete the request. Its current workflow and your access determine what you can do.",
                match t.outcome {
                    Outcome::NewVendor => "create the vendor",
                    Outcome::ExistingVendor => "file its documents",
                },
            ),
        ),
        "sent_back" => (
            "Request sent back for changes".into(),
            format!(
                "{} sent back your {workflow} request ({vendor}): \"{}\".\n\nUpdate what's needed and resubmit; approvals start over:\n{link}",
                name(t.request.sent_back_by.as_deref().unwrap_or_default()),
                line(t.request.sent_back_note.as_deref().unwrap_or_default()),
            ),
        ),
        "completed" => (
            "Request completed".into(),
            format!(
                "{} completed your {workflow} request ({vendor}). {}\n\n{link}",
                name(t.request.decided_by.as_deref().unwrap_or_default()),
                match t.outcome {
                    Outcome::NewVendor => "The vendor has been created.",
                    Outcome::ExistingVendor => "Its documents have been filed with the vendor.",
                },
            ),
        ),
        _ => (
            "Request declined".into(),
            format!(
                "{} declined your {workflow} request ({vendor}): \"{}\".\n\n{link}",
                name(t.request.decided_by.as_deref().unwrap_or_default()),
                line(t.request.decline_reason.as_deref().unwrap_or_default()),
            ),
        ),
    };
    (format!("{subject} · Payvy"), format!("{body}\n"))
}

pub async fn deliver(cx: &mut Cx<'_>, input: Deliver) -> Result<Value, CommandError> {
    let n = store::request_notification_get(&mut cx.tx, input.notification_id)
        .await?
        .ok_or(CommandError::NotFound("notification"))?;
    if n.status == "sending" {
        let n = store::request_notification_lock(&mut cx.tx, n.id)
            .await?
            .ok_or(CommandError::NotFound("notification"))?;
        if n.status == "sending"
            && n.attempted_at
                .is_some_and(|t| t + Duration::minutes(5) <= cx.now)
        {
            return finish(cx, &n, "unknown", Some("interrupted_send"), None).await;
        }
        return Err(CommandError::Conflict(
            "notification is already being delivered".into(),
        ));
    }
    let settings = store::notification_settings(&mut cx.tx, cx.org).await?;
    if !settings.enabled {
        return Err(CommandError::Conflict(
            "company notifications are off".into(),
        ));
    }
    let auth = auth(cx)?;
    // Same lock order as queue and the commands that close a request:
    // request, then notification. Everything is rechecked at send time.
    let t = notice_targets(cx, n.request_id, true).await?;
    let n = store::request_notification_lock(&mut cx.tx, n.id)
        .await?
        .ok_or(CommandError::NotFound("notification"))?;
    if n.status != "queued" || n.next_attempt_at > cx.now {
        return Err(CommandError::Conflict(
            "notification is not due for delivery".into(),
        ));
    }
    let still = t.kind == Some(n.kind.as_str())
        && t.request.revision == n.revision
        && t.step_id == n.step_id
        && t.recipients
            .iter()
            .any(|p| p.id == n.person_id && p.email == n.email && p.actor == n.actor)
        && (n.reminder == 0 || settings.reminders);
    if !still {
        return finish(cx, &n, "cancelled", Some("no_longer_actionable"), None).await;
    }
    let company = store::organization(&mut cx.tx, cx.org)
        .await?
        .ok_or(CommandError::NotFound("organization"))?;
    let names = st::people_names(&mut cx.tx, cx.org).await?;
    let (subject, text) = compose(&company.name, &t, &n, &names, &auth.public_url);
    if cx.preview {
        return Ok(json!({"notification": n, "subject": subject, "would_send": true}));
    }
    store::claim_request_notification(&mut cx.tx, n.id, cx.now).await?;
    cx.emit(
        "request_notification.sending",
        n.request_id,
        json!({"notification_id": n.id, "attempt": n.attempts + 1}),
    )
    .await?;
    let next = cx.store.begin(cx.org).await?;
    let previous = std::mem::replace(&mut cx.tx, next);
    previous.commit().await.map_err(anyhow::Error::from)?;
    // No locks across HTTP. A change after this checkpoint can't retract
    // mail in flight; the linked request always checks fresh access.
    let result = auth
        .mailer
        .deliver(Mail {
            to: n.email.clone(),
            reply_to: None,
            from_name: None,
            subject,
            text,
            html: None,
        })
        .await;
    let current = store::request_notification_lock(&mut cx.tx, n.id)
        .await?
        .ok_or(CommandError::NotFound("notification"))?;
    if current.status != "sending" {
        return Err(CommandError::Conflict(
            "delivery has already been settled".into(),
        ));
    }
    let (status, reason, retry) = match result {
        Ok(()) => (
            if auth.mailer.is_log() {
                "logged"
            } else {
                "sent"
            },
            None,
            None,
        ),
        Err(DeliveryFailure::RateLimited) if current.attempts < 5 => (
            "queued",
            Some("rate_limited"),
            Some((cx.clock)() + Duration::minutes(1_i64 << current.attempts)),
        ),
        Err(DeliveryFailure::RateLimited) => ("failed", Some("rate_limit_exhausted"), None),
        Err(DeliveryFailure::Refused) => ("failed", Some("provider_refused"), None),
        Err(DeliveryFailure::Uncertain) => ("unknown", Some("provider_uncertain"), None),
    };
    finish(cx, &current, status, reason, retry).await
}
