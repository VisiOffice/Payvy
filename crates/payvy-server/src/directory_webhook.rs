//! Signed organisation directory membership webhook (`POST /webhooks/directory`).
//!
//! Signature verification:
//! - Timestamp header (`{prefix}-Timestamp`, default `X-Webhook-Timestamp`):
//!   Unix seconds, within 5 minutes of Payvy's clock in either direction.
//! - Signature header (`{prefix}-Signature`, default `X-Webhook-Signature`):
//!   `v1=` followed by lowercase hex HMAC-SHA256 over `"{timestamp}.{raw_body}"`,
//!   compared in constant time.
//! - Unknown organisation receives the exact same 400 refusal as a bad signature
//!   and changes nothing.
//! - Verified event IDs are deduplicated per company in `directory_webhook_events`
//!   inside the same transaction that performs the revocation.

use std::fmt;
use std::sync::Arc;

use axum::Json;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use hmac::{Hmac, Mac};
use payvy_domain::directory::{
    EmailMatch, MembershipEventKind, MembershipWebhookPayload, WEBHOOK_TOLERANCE_SECS,
    check_webhook_timestamp, match_single_email,
};
use payvy_store::{self as store, suite as db};
use serde_json::json;
use sha2::Sha256;

use crate::commands::people::{
    EmailBindOutcome, PendingSeatAdd, PriorSeatAttempt, apply_pending_grant_in_tx,
    bind_person_by_verified_email_in_tx, execute_post_commit_seat, pending_seat_for_person_in_tx,
    remove_person_in_cx, revoke_company_access, suspend_unbound_person_in_cx,
};
use crate::directory::{FetchMembersOutcome, fetch_all_members};
use crate::{Actor, AppState, commands};

pub const DEFAULT_HEADER_PREFIX: &str = "X-Webhook";

#[derive(Clone)]
pub struct MembershipWebhookConfig {
    secret: Arc<str>,
    timestamp_header: String,
    signature_header: String,
}

impl fmt::Debug for MembershipWebhookConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MembershipWebhookConfig")
            .field("secret", &"<redacted>")
            .field("timestamp_header", &self.timestamp_header)
            .field("signature_header", &self.signature_header)
            .finish()
    }
}

impl MembershipWebhookConfig {
    pub fn new(secret: &str, header_prefix: Option<&str>) -> anyhow::Result<Self> {
        anyhow::ensure!(
            !secret.is_empty()
                && !secret.contains('\0')
                && !secret.contains('\r')
                && !secret.contains('\n'),
            "PAYVY_MEMBERSHIP_WEBHOOK_SECRET must not be empty or contain line breaks"
        );
        let prefix = header_prefix
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(DEFAULT_HEADER_PREFIX)
            .to_ascii_lowercase();
        Ok(Self {
            secret: secret.into(),
            timestamp_header: format!("{prefix}-timestamp"),
            signature_header: format!("{prefix}-signature"),
        })
    }

    pub fn secret_bytes(&self) -> &[u8] {
        self.secret.as_bytes()
    }

    pub fn timestamp_header(&self) -> &str {
        &self.timestamp_header
    }

    pub fn signature_header(&self) -> &str {
        &self.signature_header
    }
}

/// Computes `v1=<lowercase hex HMAC-SHA256(secret, "{timestamp}.{body}")>`.
pub fn sign(secret: &[u8], timestamp: i64, body: &[u8]) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret).expect("HMAC takes any key length");
    mac.update(timestamp.to_string().as_bytes());
    mac.update(b".");
    mac.update(body);
    format!("v1={}", hex::encode(mac.finalize().into_bytes()))
}

/// Verifies a membership webhook delivery's timestamp (5-minute tolerance) and
/// HMAC-SHA256 signature in constant time.
pub fn verify(
    secret: &[u8],
    raw_timestamp: &str,
    body: &[u8],
    signature_header: &str,
    now_unix: i64,
) -> bool {
    let Some(ts) = check_webhook_timestamp(raw_timestamp, now_unix, WEBHOOK_TOLERANCE_SECS) else {
        return false;
    };
    let Some(sig_hex) = signature_header.trim().strip_prefix("v1=") else {
        return false;
    };
    let Ok(given_bytes) = hex::decode(sig_hex) else {
        return false;
    };
    let mut mac = Hmac::<Sha256>::new_from_slice(secret).expect("HMAC takes any key length");
    mac.update(ts.to_string().as_bytes());
    mac.update(b".");
    mac.update(body);
    mac.verify_slice(&given_bytes).is_ok()
}

fn refused() -> Response {
    (
        StatusCode::BAD_REQUEST,
        [(header::CACHE_CONTROL, "no-store")],
        Json(json!({ "message": "refused" })),
    )
        .into_response()
}

fn received() -> Response {
    (
        StatusCode::OK,
        [(header::CACHE_CONTROL, "no-store")],
        Json(json!({ "message": "received" })),
    )
        .into_response()
}

fn unavailable() -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        [(header::CACHE_CONTROL, "no-store")],
        Json(json!({ "message": "try again later" })),
    )
        .into_response()
}

pub async fn webhook(State(state): State<AppState>, headers: HeaderMap, body: Bytes) -> Response {
    let (Some(cfg), Some(suite)) = (state.membership_webhook.clone(), state.suite.clone()) else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": { "code": "not_configured", "message": "membership webhook is not configured" } })),
        )
            .into_response();
    };
    let (Some(raw_ts), Some(raw_sig)) = (
        headers
            .get(cfg.timestamp_header())
            .and_then(|v| v.to_str().ok()),
        headers
            .get(cfg.signature_header())
            .and_then(|v| v.to_str().ok()),
    ) else {
        return refused();
    };
    let now = (state.clock)();
    if !verify(cfg.secret_bytes(), raw_ts, &body, raw_sig, now.timestamp()) {
        tracing::warn!("directory membership webhook refused");
        return refused();
    }

    let Ok(payload) = serde_json::from_slice::<MembershipWebhookPayload>(&body) else {
        return refused();
    };
    let event_id = payload.id.trim();
    if event_id.is_empty() || event_id.len() > 255 {
        return refused();
    }

    // Look up linked Payvy company. An unknown organisation gets the EXACT same
    // refusal response as a bad signature and writes nothing.
    let route = match state
        .store
        .suite_route_for_directory_org(payload.organisation_id)
        .await
    {
        Ok(Some(r)) if r.issuer == suite.issuer => r,
        Ok(_) => return refused(),
        Err(e) => {
            tracing::error!("directory webhook route lookup: {e:#}");
            return unavailable();
        }
    };

    // For `member.joined`, short-circuit already-seen event IDs and disabled
    // links first, then look up the member's email from the directory OUTSIDE
    // any database transaction so no DB lock is ever held across outbound HTTP.
    let mut joined_member: Option<(String, String, String)> = None;
    if payload.kind() == MembershipEventKind::MemberJoined {
        let (already_seen, link_enforced) = match state.store.begin(route.org_id).await {
            Ok(mut check_tx) => {
                let seen = db::has_webhook_event(&mut check_tx, route.org_id, event_id).await;
                let enforced = db::get_link(&mut check_tx).await.map(|link| {
                    link.is_some_and(|l| {
                        l.directory_organisation_id == route.directory_organisation_id
                            && l.issuer == suite.issuer
                            && l.enforced()
                    })
                });
                let _ = check_tx.rollback().await;
                match (seen, enforced) {
                    (Ok(s), Ok(e)) => (s, e),
                    (Err(e), _) | (_, Err(e)) => {
                        tracing::error!("directory webhook pre-check: {e:#}");
                        return unavailable();
                    }
                }
            }
            Err(e) => {
                tracing::error!("directory webhook check tx begin: {e:#}");
                return unavailable();
            }
        };
        if already_seen {
            return received();
        }

        if !link_enforced {
            tracing::debug!(
                org = %route.org_id,
                "directory member.joined webhook skipped: company link is not enforced"
            );
        } else if payload.email_verified == Some(false) {
            tracing::warn!(
                org = %route.org_id,
                "directory member.joined webhook carried email_verified=false; skipping email match"
            );
        } else if let Some(sub) = payload
            .sub
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            && let Some(dir) = state.directory.as_deref()
        {
            match fetch_all_members(dir, route.directory_organisation_id).await {
                FetchMembersOutcome::Members(members) => {
                    if let Some(member) = members.iter().find(|m| m.sub == sub) {
                        let email = member.email.trim().to_ascii_lowercase();
                        if !email.is_empty()
                            && matches!(
                                match_single_email(members.clone(), &email, |m| &m.email),
                                EmailMatch::Matched(_)
                            )
                        {
                            joined_member = Some((sub.to_owned(), email, member.name.clone()));
                        }
                    }
                }
                FetchMembersOutcome::AppNotEnabled => {}
                FetchMembersOutcome::PagingError(_) | FetchMembersOutcome::DirectoryError(_) => {
                    return unavailable();
                }
            }
        }
    }

    let mut tx = match state.store.begin(route.org_id).await {
        Ok(tx) => tx,
        Err(e) => {
            tracing::error!("directory webhook tx begin: {e:#}");
            return unavailable();
        }
    };

    let first =
        match db::record_webhook_event(&mut tx, route.org_id, event_id, &payload.event_type, now)
            .await
        {
            Ok(f) => f,
            Err(e) => {
                tracing::error!("directory webhook dedupe: {e:#}");
                return unavailable();
            }
        };
    if !first {
        let _ = tx.rollback().await;
        return received();
    }

    let mut pending_seat: Option<PendingSeatAdd> = None;

    match payload.kind() {
        MembershipEventKind::MemberLeft => {
            let sub = payload
                .sub
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let mut handled_bound = false;
            if let Some(sub) = sub {
                match db::active_person_by_subject(&mut tx, route.org_id, &suite.issuer, sub).await
                {
                    Ok(Some(person)) => {
                        handled_bound = true;
                        let sys_actor = Actor::agent(route.org_id, "system:directory");
                        let mut cx =
                            match commands::system_cx(&state, tx, route.org_id, &sys_actor, now)
                                .await
                            {
                                Ok(cx) => cx,
                                Err(e) => {
                                    tracing::error!("directory webhook system cx: {e:#}");
                                    return unavailable();
                                }
                            };
                        if let Err(e) = remove_person_in_cx(
                            &mut cx,
                            &person.actor,
                            "system:directory",
                            Some("directory_member_left"),
                        )
                        .await
                        {
                            tracing::error!("directory webhook revoke person: {e:#}");
                            return unavailable();
                        }
                        tx = cx.tx;
                    }
                    Ok(None) => {}
                    Err(e) => {
                        tracing::error!("directory webhook lookup person: {e:#}");
                        return unavailable();
                    }
                }
                state.membership_cache.invalidate_person(route.org_id, sub);
            }

            // If no bound person matched `sub`, match unbound active people by
            // verified email using the exact same rules as reconciliation
            // (Vendor owner-only untouched, last Admin protected, unbound
            // people suspended rather than deleted).
            if !handled_bound && let Some(email) = payload.verified_email() {
                let candidates =
                    match store::people_by_email_in_org(&mut tx, route.org_id, &email).await {
                        Ok(p) => p,
                        Err(e) => {
                            tracing::error!("directory webhook lookup person by email: {e:#}");
                            return unavailable();
                        }
                    };
                let mut unbound = Vec::new();
                for candidate in candidates {
                    match db::subject_for_person(&mut tx, route.org_id, &suite.issuer, candidate.id)
                        .await
                    {
                        Ok(None) => unbound.push(candidate),
                        Ok(Some(_)) => {}
                        Err(e) => {
                            tracing::error!("directory webhook check subject binding: {e:#}");
                            return unavailable();
                        }
                    }
                }
                if !unbound.is_empty() {
                    let sys_actor = Actor::agent(route.org_id, "system:directory");
                    let mut cx = match commands::system_cx(
                        &state,
                        tx,
                        route.org_id,
                        &sys_actor,
                        now,
                    )
                    .await
                    {
                        Ok(cx) => cx,
                        Err(e) => {
                            tracing::error!("directory webhook system cx: {e:#}");
                            return unavailable();
                        }
                    };
                    for person in unbound {
                        if let Err(e) = suspend_unbound_person_in_cx(
                            &mut cx,
                            &person.actor,
                            "system:directory",
                            "directory_member_left",
                        )
                        .await
                        {
                            tracing::error!("directory webhook suspend unbound person: {e:#}");
                            return unavailable();
                        }
                    }
                    tx = cx.tx;
                }
            }
        }
        MembershipEventKind::AppDisabled => {
            if let Err(e) = revoke_company_access(
                &mut tx,
                route.org_id,
                now,
                "system:directory",
                "directory_app_disabled",
            )
            .await
            {
                tracing::error!("directory webhook revoke company: {e:#}");
                return unavailable();
            }
            state.membership_cache.invalidate_org(route.org_id);
        }
        MembershipEventKind::MemberJoined => {
            if let Some((sub, email, name)) = joined_member {
                if let Err(e) = db::lock_suite(&mut tx, route.org_id).await {
                    tracing::error!("directory webhook lock suite: {e:#}");
                    return unavailable();
                }
                let link_enforced = match db::get_link_for_update(&mut tx).await {
                    Ok(Some(l)) => {
                        l.directory_organisation_id == route.directory_organisation_id
                            && l.issuer == suite.issuer
                            && l.enforced()
                    }
                    Ok(None) => false,
                    Err(e) => {
                        tracing::error!("directory webhook get link: {e:#}");
                        return unavailable();
                    }
                };
                if link_enforced {
                    if let Err(e) = store::lock_roles(&mut tx, route.org_id).await {
                        tracing::error!("directory webhook lock roles: {e:#}");
                        return unavailable();
                    }
                    if let Err(e) = store::lock_people(&mut tx, route.org_id).await {
                        tracing::error!("directory webhook lock people: {e:#}");
                        return unavailable();
                    }
                    match apply_pending_grant_in_tx(
                        &mut tx,
                        route.org_id,
                        route.directory_organisation_id,
                        &suite.issuer,
                        &email,
                        &sub,
                        Some(&name),
                        "system:directory",
                        now,
                    )
                    .await
                    {
                        Ok(Some(applied)) => {
                            pending_seat = applied.pending_seat;
                        }
                        Ok(None) => {
                            // Bind an unbound person only when they have an open
                            // `seat_pending` marker and the webhook explicitly
                            // attests `email_verified == Some(true)` (missing
                            // value means unverified, matching `member.left`).
                            match bind_person_by_verified_email_in_tx(
                                &mut tx,
                                route.org_id,
                                &suite.issuer,
                                &email,
                                payload.email_verified == Some(true),
                                &sub,
                                true,
                                true,
                                now,
                            )
                            .await
                            {
                                Ok(EmailBindOutcome::Bound {
                                    person,
                                    roles,
                                    newly_bound,
                                    restored_suspension,
                                }) => {
                                    if newly_bound
                                        && let Err(e) = store::append_event(
                                            &mut tx,
                                            route.org_id,
                                            "person.directory_bound",
                                            Some(person.id),
                                            "system:directory",
                                            &json!({
                                                "actor": person.actor,
                                                "person_id": person.id,
                                                "issuer": suite.issuer,
                                                "via": "directory_webhook",
                                            }),
                                            now,
                                        )
                                        .await
                                    {
                                        tracing::error!(
                                            "directory webhook append person.directory_bound: {e:#}"
                                        );
                                        return unavailable();
                                    }
                                    if restored_suspension
                                        && let Err(e) = store::append_event(
                                            &mut tx,
                                            route.org_id,
                                            "person.directory_restored",
                                            Some(person.id),
                                            "system:directory",
                                            &json!({
                                                "actor": person.actor,
                                                "person_id": person.id,
                                                "email": person.email,
                                            }),
                                            now,
                                        )
                                        .await
                                    {
                                        tracing::error!(
                                            "directory webhook append person.directory_restored: {e:#}"
                                        );
                                        return unavailable();
                                    }
                                    if newly_bound {
                                        match pending_seat_for_person_in_tx(
                                            &mut tx,
                                            route.org_id,
                                            route.directory_organisation_id,
                                            &person,
                                            &roles,
                                            &sub,
                                            "system:directory",
                                        )
                                        .await
                                        {
                                            Ok(seat) => pending_seat = seat,
                                            Err(e) => {
                                                tracing::error!(
                                                    "directory webhook pending seat check: {e:#}"
                                                );
                                                return unavailable();
                                            }
                                        }
                                    }
                                }
                                Ok(EmailBindOutcome::NotFound | EmailBindOutcome::Refused) => {}
                                Err(e) => {
                                    tracing::error!("directory webhook bind unbound person: {e:#}");
                                    return unavailable();
                                }
                            }
                        }
                        Err(e) => {
                            tracing::error!("directory webhook apply grant: {e:#}");
                            return unavailable();
                        }
                    }
                }
            }
            if let Some(sub) = payload.sub.as_deref() {
                state.membership_cache.invalidate_person(route.org_id, sub);
            }
        }
        MembershipEventKind::MemberRoleChanged => {
            if let Some(sub) = payload.sub.as_deref() {
                state.membership_cache.invalidate_person(route.org_id, sub);
            }
        }
        MembershipEventKind::AppEnabled => {
            state.membership_cache.invalidate_org(route.org_id);
        }
        MembershipEventKind::Other => {}
    }

    if let Err(e) = tx.commit().await {
        tracing::error!("directory webhook commit: {e:#}");
        return unavailable();
    }
    if let Some(seat) = pending_seat {
        let _ = execute_post_commit_seat(&state, seat, PriorSeatAttempt::Fresh).await;
    }
    received()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn webhook_signature_verifies_and_rejects_tampering_or_stale_timestamp() {
        let secret = b"test-membership-webhook-secret-32-bytes";
        let now = 1_797_600_000i64;
        let body = br#"{"id":"evt-1","type":"member.left","organisation_id":"11111111-2222-3333-4444-555555555555","sub":"sub-1"}"#;
        let sig = sign(secret, now, body);
        assert!(verify(secret, &now.to_string(), body, &sig, now));
        assert!(verify(secret, &now.to_string(), body, &sig, now + 300));
        assert!(verify(secret, &now.to_string(), body, &sig, now - 300));
        assert!(!verify(secret, &now.to_string(), body, &sig, now + 301));
        assert!(!verify(secret, &now.to_string(), body, &sig, now - 301));
        assert!(!verify(secret, &now.to_string(), b"{}", &sig, now));
        assert!(!verify(b"wrong-secret", &now.to_string(), body, &sig, now));
        assert!(!verify(secret, &now.to_string(), body, "bad-format", now));
    }
}
