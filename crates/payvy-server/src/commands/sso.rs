//! OpenID Connect single sign-on administration commands (`sso.*`).
//!
//! All commands here are `person_only: true` and `Permission::Admin` (enforced
//! by `commands::run`). Client secrets are sealed under `PAYVY_SECRETS_KEY`
//! and never returned in responses, events, errors, or logs.

use std::collections::HashMap;

use payvy_store::{self as store, sso as db};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::entitlements::Need;
use crate::{auth, oidc, sso_auth};

use super::{CommandError, Cx, Empty};

const ISSUER_MAX: usize = 500;
const CLIENT_ID_MAX: usize = 255;
const CLIENT_SECRET_MAX: usize = 4096;
const HISTORY_DEFAULT: i64 = 50;
const HISTORY_MAX: i64 = 100;

fn sealer<'a>(cx: &Cx<'a>) -> Result<&'a crate::secrets::Sealer, CommandError> {
    cx.bank
        .map(|b| &b.sealer)
        .ok_or(CommandError::NotConfigured(
            "single sign-on isn't configured on this server (set PAYVY_SECRETS_KEY)",
        ))
}

fn redirect_uri(cx: &Cx<'_>) -> Option<String> {
    cx.auth().map(|a| sso_auth::redirect_uri(&a.public_url))
}

fn start_url(cx: &Cx<'_>, connection_id: Uuid) -> Option<String> {
    cx.auth()
        .map(|a| format!("{}/auth/sso/start?connection={connection_id}", a.public_url))
}

fn domain_view(d: &db::SsoDomain) -> Value {
    json!({
        "id": d.id,
        "domain": d.domain,
        "verify_token": d.verify_token,
        "txt_record": format!("payvy-verify={}", d.verify_token),
        "verified_at": d.verified_at,
        "created_by": d.created_by,
        "created_at": d.created_at,
    })
}

pub async fn get(cx: &mut Cx<'_>, _: Empty) -> Result<Value, CommandError> {
    let conn = db::get_connection(&mut cx.tx).await?;
    let redirect = redirect_uri(cx);
    let Some(c) = conn else {
        return Ok(json!({
            "configured": false,
            "connection": null,
            "domains": [],
            "bound_people": [],
            "redirect_uri": redirect,
            "start_url": null,
            "caller_is_sso_session": false,
            "caller_tested": false,
            "hosted": cx.hosted,
        }));
    };

    let domains: Vec<Value> = db::list_domains(&mut cx.tx, c.id)
        .await?
        .iter()
        .map(domain_view)
        .collect();
    let bound_map: HashMap<Uuid, chrono::DateTime<chrono::Utc>> =
        db::bound_person_ids(&mut cx.tx, c.id)
            .await?
            .into_iter()
            .collect();
    let people = store::people(&mut cx.tx, cx.org).await?;
    let bound_people: Vec<Value> = people
        .into_iter()
        .filter_map(|p| {
            bound_map.get(&p.id).map(|bound_at| {
                json!({
                    "person_id": p.id,
                    "actor": p.actor,
                    "name": p.name,
                    "email": p.email,
                    "bound_at": bound_at,
                })
            })
        })
        .collect();

    let caller_is_sso_session = cx.actor.sso_connection_id == Some(c.id);
    let caller_tested = c.last_test_actor.as_deref() == Some(cx.actor.name.as_str());
    let start = start_url(cx, c.id);

    Ok(json!({
        "configured": true,
        "connection": c,
        "domains": domains,
        "bound_people": bound_people,
        "redirect_uri": redirect,
        "start_url": start,
        "caller_is_sso_session": caller_is_sso_session,
        "caller_tested": caller_tested,
        "hosted": cx.hosted,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Configure {
    issuer: String,
    client_id: String,
    client_secret: Option<String>,
}

pub async fn configure(cx: &mut Cx<'_>, input: Configure) -> Result<Value, CommandError> {
    cx.require(Need::Sso).await?;
    let sealer = sealer(cx)?;
    if cx.auth().is_none() {
        return Err(CommandError::NotConfigured(
            "single sign-on needs PAYVY_PUBLIC_URL to be set",
        ));
    }

    let issuer = input.issuer.trim().to_owned();
    if issuer.is_empty() || issuer.len() > ISSUER_MAX {
        return Err(CommandError::Invalid(format!(
            "issuer must be between 1 and {ISSUER_MAX} characters"
        )));
    }
    oidc::validate_endpoint_url(&issuer, cfg!(debug_assertions))
        .map_err(|e| CommandError::Invalid(e.to_string()))?;

    let client_id = input.client_id.trim().to_owned();
    if client_id.is_empty()
        || client_id.len() > CLIENT_ID_MAX
        || client_id.chars().any(char::is_control)
    {
        return Err(CommandError::Invalid(format!(
            "client_id must be 1 to {CLIENT_ID_MAX} printable characters"
        )));
    }

    let new_secret = match input.client_secret {
        Some(s) if !s.is_empty() => {
            if s.len() > CLIENT_SECRET_MAX
                || s.contains('\0')
                || s.contains('\r')
                || s.contains('\n')
            {
                return Err(CommandError::Invalid(format!(
                    "client_secret must be at most {CLIENT_SECRET_MAX} characters with no line breaks"
                )));
            }
            Some(s)
        }
        _ => None,
    };

    // Ask the provider before taking the lock: sign-ins wait on the same
    // row, and must not wait on someone else's network call. A preview
    // calls nothing.
    if !cx.preview {
        oidc::fetch_discovery(&issuer)
            .await
            .map_err(|e| CommandError::Invalid(e.to_string()))?;
    }

    db::lock_sso(&mut cx.tx, cx.org).await?;
    store::suite::lock_suite(&mut cx.tx, cx.org).await?;
    if store::suite::get_link(&mut cx.tx)
        .await?
        .is_some_and(|l| l.enforced())
    {
        return Err(CommandError::Conflict(
            "per-company single sign-on cannot be configured while this company uses shared sign-in"
                .into(),
        ));
    }
    let existing = db::get_connection_for_update(&mut cx.tx).await?;
    if existing.is_none() && new_secret.is_none() {
        return Err(CommandError::Invalid(
            "client_secret is required when configuring single sign-on for the first time".into(),
        ));
    }

    let identity_changed = existing
        .as_ref()
        .is_some_and(|e| e.issuer != issuer || e.client_id != client_id);
    let was_required = existing.as_ref().is_some_and(|e| e.required);

    // Preview must change nothing and make no outbound network calls.
    if cx.preview {
        return Ok(json!({
            "action": if existing.is_some() { "update" } else { "create" },
            "issuer": issuer,
            "client_id": client_id,
            "secret_updated": new_secret.is_some(),
            "status_after": "draft",
            "will_clear_bindings": identity_changed,
            "will_turn_off_required": was_required,
            "redirect_uri": redirect_uri(cx),
        }));
    }

    let conn = match existing {
        None => {
            let id = Uuid::new_v4();
            let secret = new_secret.as_deref().expect("checked above");
            let sealed = sealer
                .seal(cx.org, &sso_auth::secret_purpose(id), secret)
                .map_err(CommandError::Internal)?;
            db::insert_connection(
                &mut cx.tx,
                id,
                cx.org,
                &issuer,
                &client_id,
                &sealed,
                &cx.actor.name,
                cx.now,
            )
            .await?
        }
        Some(prev) => {
            let sealed = match &new_secret {
                Some(secret) => sealer
                    .seal(cx.org, &sso_auth::secret_purpose(prev.id), secret)
                    .map_err(CommandError::Internal)?,
                None => prev.client_secret_sealed.clone(),
            };
            db::update_connection_config(
                &mut cx.tx,
                prev.id,
                &issuer,
                &client_id,
                &sealed,
                identity_changed,
                &cx.actor.name,
                cx.now,
            )
            .await?
        }
    };

    cx.emit(
        "sso.configured",
        conn.id,
        json!({
            "connection_id": conn.id,
            "issuer": conn.issuer,
            "client_id": conn.client_id,
            "status": conn.status,
            "bindings_cleared": identity_changed,
            "secret_updated": new_secret.is_some(),
        }),
    )
    .await?;

    Ok(json!({
        "connection": conn,
        "bindings_cleared": identity_changed,
        "redirect_uri": redirect_uri(cx),
        "start_url": start_url(cx, conn.id),
    }))
}

pub async fn activate(cx: &mut Cx<'_>, _: Empty) -> Result<Value, CommandError> {
    cx.require(Need::Sso).await?;
    db::lock_sso(&mut cx.tx, cx.org).await?;
    store::suite::lock_suite(&mut cx.tx, cx.org).await?;
    if store::suite::get_link(&mut cx.tx)
        .await?
        .is_some_and(|l| l.enforced())
    {
        return Err(CommandError::Conflict(
            "per-company single sign-on cannot be activated while this company uses shared sign-in"
                .into(),
        ));
    }
    let conn = db::get_connection_for_update(&mut cx.tx)
        .await?
        .ok_or(CommandError::NotFound("sso connection"))?;
    if conn.status == "active" {
        return Err(CommandError::Conflict(
            "single sign-on is already active".into(),
        ));
    }
    if conn.last_test_actor.as_deref() != Some(cx.actor.name.as_str()) {
        return Err(CommandError::Conflict(
            "complete a test sign-in with this connection before activating it".into(),
        ));
    }

    let updated =
        db::set_status(&mut cx.tx, conn.id, "active", false, &cx.actor.name, cx.now).await?;
    cx.emit(
        "sso.activated",
        updated.id,
        json!({
            "connection_id": updated.id,
            "issuer": updated.issuer,
        }),
    )
    .await?;

    Ok(json!({
        "connection": updated,
        "start_url": start_url(cx, updated.id),
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Require {
    required: bool,
}

pub async fn require(cx: &mut Cx<'_>, input: Require) -> Result<Value, CommandError> {
    db::lock_sso(&mut cx.tx, cx.org).await?;
    let conn = db::get_connection_for_update(&mut cx.tx)
        .await?
        .ok_or(CommandError::NotFound("sso connection"))?;

    if input.required == conn.required {
        return Err(CommandError::Conflict(if input.required {
            "single sign-on is already required".into()
        } else {
            "single sign-on is already not required".into()
        }));
    }

    let ended_link_sessions = if input.required {
        cx.require(Need::Sso).await?;
        if conn.status != "active" {
            return Err(CommandError::Conflict(
                "activate single sign-on before requiring it".into(),
            ));
        }
        if cx.actor.sso_connection_id != Some(conn.id) {
            return Err(CommandError::Forbidden(
                "requiring single sign-on must be turned on from a session started through this SSO connection".into(),
            ));
        }
        db::end_link_sessions(&mut cx.tx, cx.org, cx.now).await?
    } else {
        0
    };

    let updated =
        db::set_required(&mut cx.tx, conn.id, input.required, &cx.actor.name, cx.now).await?;
    cx.emit(
        "sso.required_changed",
        updated.id,
        json!({
            "connection_id": updated.id,
            "required": updated.required,
            "ended_link_sessions": ended_link_sessions,
        }),
    )
    .await?;

    Ok(json!({
        "connection": updated,
        "ended_link_sessions": ended_link_sessions,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetSessionHours {
    hours: i32,
}

pub async fn set_session_hours(
    cx: &mut Cx<'_>,
    input: SetSessionHours,
) -> Result<Value, CommandError> {
    if !(1..=24).contains(&input.hours) {
        return Err(CommandError::Invalid(
            "hours must be between 1 and 24".into(),
        ));
    }
    db::lock_sso(&mut cx.tx, cx.org).await?;
    let conn = db::get_connection_for_update(&mut cx.tx)
        .await?
        .ok_or(CommandError::NotFound("sso connection"))?;
    if conn.session_hours == input.hours {
        return Err(CommandError::Conflict(format!(
            "SSO session length is already {} hour(s)",
            input.hours
        )));
    }
    let previous = conn.session_hours;
    let updated =
        db::set_session_hours(&mut cx.tx, conn.id, input.hours, &cx.actor.name, cx.now).await?;
    cx.emit(
        "sso.session_hours_changed",
        updated.id,
        json!({
            "connection_id": updated.id,
            "previous_hours": previous,
            "session_hours": updated.session_hours,
        }),
    )
    .await?;
    Ok(json!({ "connection": updated }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DomainInput {
    domain: String,
}

pub async fn domain_add(cx: &mut Cx<'_>, input: DomainInput) -> Result<Value, CommandError> {
    let domain =
        oidc::validate_domain(&input.domain).map_err(|e| CommandError::Invalid(e.to_owned()))?;
    db::lock_sso(&mut cx.tx, cx.org).await?;
    let conn = db::get_connection_for_update(&mut cx.tx)
        .await?
        .ok_or(CommandError::NotFound("sso connection"))?;
    if db::get_domain(&mut cx.tx, conn.id, &domain)
        .await?
        .is_some()
    {
        return Err(CommandError::Conflict(format!(
            "domain {domain} is already added"
        )));
    }
    let token = auth::random_token().map_err(CommandError::Internal)?;
    let dom = db::insert_domain(
        &mut cx.tx,
        Uuid::new_v4(),
        cx.org,
        conn.id,
        &domain,
        &token,
        &cx.actor.name,
        cx.now,
    )
    .await?;
    cx.emit(
        "sso.domain_added",
        dom.id,
        json!({
            "connection_id": conn.id,
            "domain": dom.domain,
        }),
    )
    .await?;
    Ok(json!({ "domain": domain_view(&dom) }))
}

pub async fn domain_verify(cx: &mut Cx<'_>, input: DomainInput) -> Result<Value, CommandError> {
    let domain =
        oidc::validate_domain(&input.domain).map_err(|e| CommandError::Invalid(e.to_owned()))?;
    db::lock_sso(&mut cx.tx, cx.org).await?;
    let conn = db::get_connection_for_update(&mut cx.tx)
        .await?
        .ok_or(CommandError::NotFound("sso connection"))?;
    let dom = db::get_domain(&mut cx.tx, conn.id, &domain)
        .await?
        .ok_or(CommandError::NotFound("sso domain"))?;
    if dom.verified_at.is_some() {
        return Err(CommandError::Conflict(format!(
            "domain {domain} is already verified"
        )));
    }
    let expected = format!("payvy-verify={}", dom.verify_token);
    if cx.preview {
        return Ok(json!({
            "domain": domain_view(&dom),
            "expected_txt": expected,
            "verified": false,
        }));
    }

    let records = cx.txt_resolver.lookup_txt(&domain).await.map_err(|_| {
        CommandError::Conflict(format!(
            "could not look up DNS TXT records for {domain}; try again shortly"
        ))
    })?;
    if !records.iter().any(|r| r.trim() == expected) {
        return Err(CommandError::Conflict(format!(
            "DNS TXT record {expected} was not found on {domain}"
        )));
    }

    let verified = db::mark_domain_verified(&mut cx.tx, &conn, &domain, cx.now)
        .await?
        .ok_or_else(|| {
            CommandError::Conflict(format!(
                "domain {domain} is already verified by another company"
            ))
        })?;

    cx.emit(
        "sso.domain_verified",
        verified.id,
        json!({
            "connection_id": conn.id,
            "domain": verified.domain,
        }),
    )
    .await?;
    Ok(json!({ "domain": domain_view(&verified) }))
}

pub async fn domain_remove(cx: &mut Cx<'_>, input: DomainInput) -> Result<Value, CommandError> {
    let domain =
        oidc::validate_domain(&input.domain).map_err(|e| CommandError::Invalid(e.to_owned()))?;
    db::lock_sso(&mut cx.tx, cx.org).await?;
    let conn = db::get_connection_for_update(&mut cx.tx)
        .await?
        .ok_or(CommandError::NotFound("sso connection"))?;
    if !db::delete_domain(&mut cx.tx, &conn, &domain).await? {
        return Err(CommandError::NotFound("sso domain"));
    }
    cx.emit(
        "sso.domain_removed",
        conn.id,
        json!({
            "connection_id": conn.id,
            "domain": domain,
        }),
    )
    .await?;
    Ok(json!({ "removed": domain }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResetPerson {
    actor: String,
}

pub async fn reset_person(cx: &mut Cx<'_>, input: ResetPerson) -> Result<Value, CommandError> {
    let actor = input.actor.trim().to_lowercase();
    if actor.is_empty() {
        return Err(CommandError::Invalid("actor can't be empty".into()));
    }
    db::lock_sso(&mut cx.tx, cx.org).await?;
    let conn = db::get_connection_for_update(&mut cx.tx)
        .await?
        .ok_or(CommandError::NotFound("sso connection"))?;
    let person = store::person_by_actor_in_org(&mut cx.tx, cx.org, &actor)
        .await?
        .ok_or(CommandError::NotFound("person"))?;
    if !db::reset_person_subject(&mut cx.tx, conn.id, person.id).await? {
        return Err(CommandError::Conflict(format!(
            "{} has no recorded single sign-on binding",
            person.actor
        )));
    }
    cx.emit(
        "sso.person_reset",
        person.id,
        json!({
            "connection_id": conn.id,
            "person_id": person.id,
            "actor": person.actor,
        }),
    )
    .await?;
    Ok(json!({
        "reset": true,
        "actor": person.actor,
        "person_id": person.id,
    }))
}

pub async fn disable(cx: &mut Cx<'_>, _: Empty) -> Result<Value, CommandError> {
    // Never gated by hosted entitlements: a billing lapse must never block
    // turning SSO off.
    db::lock_sso(&mut cx.tx, cx.org).await?;
    let conn = db::get_connection_for_update(&mut cx.tx)
        .await?
        .ok_or(CommandError::NotFound("sso connection"))?;
    if conn.status == "disabled" && !conn.required {
        return Err(CommandError::Conflict(
            "single sign-on is already disabled".into(),
        ));
    }
    let was_required = conn.required;
    let updated = db::set_status(
        &mut cx.tx,
        conn.id,
        "disabled",
        false,
        &cx.actor.name,
        cx.now,
    )
    .await?;
    cx.emit(
        "sso.disabled",
        updated.id,
        json!({
            "connection_id": updated.id,
            "was_required": was_required,
        }),
    )
    .await?;
    Ok(json!({
        "connection": updated,
        "was_required": was_required,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct History {
    limit: Option<i64>,
}

pub async fn history(cx: &mut Cx<'_>, input: History) -> Result<Value, CommandError> {
    let limit = input.limit.unwrap_or(HISTORY_DEFAULT);
    if !(1..=HISTORY_MAX).contains(&limit) {
        return Err(CommandError::Invalid(format!(
            "limit must be between 1 and {HISTORY_MAX}"
        )));
    }
    let Some(_conn) = db::get_connection(&mut cx.tx).await? else {
        return Ok(json!({ "attempts": [] }));
    };
    let rows = db::list_history(&mut cx.tx, limit).await?;
    let attempts: Vec<Value> = rows
        .into_iter()
        .map(|a| {
            json!({
                "id": a.id,
                "is_test": a.is_test,
                "test_actor": a.test_actor,
                "email": a.email,
                "outcome": a.outcome,
                "created_at": a.created_at,
                "completed_at": a.used_at,
            })
        })
        .collect();
    Ok(json!({ "attempts": attempts }))
}
