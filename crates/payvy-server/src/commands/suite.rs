//! Shared sign-in and organisation directory administration commands (`suite.*`).
//!
//! All commands here are `person_only: true` (enforced by `commands::run`).
//! Linking an existing company requires a Payvy Admin who is also an owner of
//! the directory organisation, grants no role, refuses while per-company SSO
//! is on, and stops emailed links for this company.

use std::collections::{HashMap, HashSet};

use payvy_domain::calendar::Tz;
use payvy_domain::directory::DirectoryError;
use payvy_store::{self as store, sso as sso_db, suite as db};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::suite_auth::{self, CreateLinkedError};

use super::{CommandError, Cx, Empty};

fn require_suite_and_directory<'a>(
    cx: &Cx<'a>,
) -> Result<
    (
        &'a suite_auth::SuiteConfig,
        &'a dyn crate::directory::OrganisationDirectory,
    ),
    CommandError,
> {
    let suite = cx.suite.ok_or(CommandError::NotConfigured(
        "shared sign-in is not configured on this server (set PAYVY_SUITE_ISSUER, PAYVY_SUITE_CLIENT_ID, and PAYVY_SUITE_CLIENT_SECRET)",
    ))?;
    let dir = cx.directory.ok_or(CommandError::NotConfigured(
        "organisation directory is not configured on this server (set PAYVY_DIRECTORY_URL)",
    ))?;
    Ok((suite, dir))
}

async fn caller_suite_sub(cx: &mut Cx<'_>, issuer: &str) -> Result<Option<String>, CommandError> {
    if let Some(sub) = cx.actor.suite_sub.as_deref() {
        return Ok(Some(sub.to_owned()));
    }
    if let Some(person) = store::person_by_actor_in_org(&mut cx.tx, cx.org, &cx.actor.name).await? {
        return Ok(db::subject_for_person(&mut cx.tx, cx.org, issuer, person.id).await?);
    }
    Ok(None)
}

fn sso_is_on(conn: Option<&sso_db::SsoConnection>) -> bool {
    conn.is_some_and(|c| c.status == "active" || c.required)
}

pub async fn get(cx: &mut Cx<'_>, _: Empty) -> Result<Value, CommandError> {
    let link = db::get_link(&mut cx.tx).await?;
    let sso_conn = sso_db::get_connection(&mut cx.tx).await?;
    let sso_active = sso_is_on(sso_conn.as_ref());

    let Some(suite) = cx.suite else {
        return Ok(json!({
            "configured": false,
            "issuer": null,
            "linked": link.is_some(),
            "link": link.as_ref().map(link_view),
            "bound_people": [],
            "sso_active": sso_active,
            "caller_verified": false,
            "owned_organisations": [],
            "directory_error": false,
            "hosted": cx.hosted,
        }));
    };

    let bound_issuer = link
        .as_ref()
        .map(|l| l.issuer.as_str())
        .unwrap_or(suite.issuer.as_str());
    let bound_rows = db::list_bound_active_people(&mut cx.tx, cx.org, bound_issuer).await?;
    let bound_map: HashMap<Uuid, chrono::DateTime<chrono::Utc>> = bound_rows
        .into_iter()
        .map(|b| (b.person_id, b.bound_at))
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

    let caller_sub = caller_suite_sub(cx, &suite.issuer).await?;
    let caller_verified = caller_sub.is_some();

    let mut owned_organisations = Vec::new();
    let mut directory_error = false;
    if let (Some(sub), Some(dir)) = (caller_sub.as_deref(), cx.directory) {
        match dir.list_organisations(sub).await {
            Ok(orgs) => {
                let ids: Vec<Uuid> = orgs.iter().map(|o| o.organisation_id).collect();
                let linked_routes = cx
                    .store
                    .suite_routes_for_directory_orgs(&suite.issuer, &ids)
                    .await?;
                let linked_ids: HashSet<Uuid> = linked_routes
                    .into_iter()
                    .map(|r| r.directory_organisation_id)
                    .collect();
                for o in orgs {
                    if o.role.is_owner() && o.app_enabled {
                        owned_organisations.push(json!({
                            "organisation_id": o.organisation_id,
                            "name": o.name,
                            "app_enabled": o.app_enabled,
                            "already_linked": linked_ids.contains(&o.organisation_id),
                        }));
                    }
                }
            }
            Err(_) => {
                directory_error = true;
            }
        }
    }

    Ok(json!({
        "configured": true,
        "issuer": suite.issuer,
        "linked": link.is_some(),
        "link": link.as_ref().map(link_view),
        "bound_people": bound_people,
        "sso_active": sso_active,
        "caller_verified": caller_verified,
        "owned_organisations": owned_organisations,
        "directory_error": directory_error,
        "hosted": cx.hosted,
    }))
}

fn link_view(l: &db::SuiteLink) -> Value {
    json!({
        "org_id": l.org_id,
        "directory_organisation_id": l.directory_organisation_id,
        "issuer": l.issuer,
        "enforced": l.enforced(),
        "disabled_at": l.disabled_at,
        "disabled_reason": l.disabled_reason,
        "disabled_by": l.disabled_by,
        "linked_by": l.linked_by,
        "linked_at": l.linked_at,
        "updated_by": l.updated_by,
        "updated_at": l.updated_at,
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Link {
    directory_organisation_id: Uuid,
}

/// Links this existing Payvy company to an organisation in the directory.
///
/// Requires an existing Payvy Admin (`Permission::Admin`, `person_only: true`)
/// who is also an `Owner` of `directory_organisation_id`. Grants no roles,
/// refuses while per-company SSO is on, and stops emailed sign-in links for
/// this company.
pub async fn link(cx: &mut Cx<'_>, input: Link) -> Result<Value, CommandError> {
    let (suite, dir) = require_suite_and_directory(cx)?;
    let issuer = suite.issuer.clone();

    let caller_sub = caller_suite_sub(cx, &issuer).await?.ok_or_else(|| {
        CommandError::Forbidden(
            "verify your identity through shared sign-in before linking this company".into(),
        )
    })?;

    // Check directory ownership before taking DB locks.
    let dir_org = match dir
        .check_membership(&caller_sub, input.directory_organisation_id)
        .await
    {
        Ok(o) => o,
        Err(DirectoryError::NotMember | DirectoryError::NotFound) => {
            return Err(CommandError::Forbidden(
                "only an owner of the directory organisation can link an existing company".into(),
            ));
        }
        Err(DirectoryError::AppNotEnabled) => {
            return Err(CommandError::Forbidden(
                "Payvy is not enabled for that directory organisation".into(),
            ));
        }
        Err(e) => return Err(CommandError::Directory(e.to_string())),
    };
    if !dir_org.role.is_owner() {
        return Err(CommandError::Forbidden(
            "only an owner of the directory organisation can link an existing company".into(),
        ));
    }
    if !dir_org.app_enabled {
        return Err(CommandError::Forbidden(
            "Payvy is not enabled for that directory organisation".into(),
        ));
    }

    // Lock SSO first, then suite, to avoid deadlocks with `sso.activate`.
    sso_db::lock_sso(&mut cx.tx, cx.org).await?;
    db::lock_suite(&mut cx.tx, cx.org).await?;

    if db::get_link_for_update(&mut cx.tx).await?.is_some() {
        return Err(CommandError::Conflict(
            "this company is already linked to a directory organisation".into(),
        ));
    }
    let sso_conn = sso_db::get_connection_for_update(&mut cx.tx).await?;
    if sso_is_on(sso_conn.as_ref()) {
        return Err(CommandError::Conflict(
            "disable per-company single sign-on before linking this company to a directory organisation".into(),
        ));
    }
    if cx
        .store
        .suite_route_for_directory_org(input.directory_organisation_id)
        .await?
        .is_some()
    {
        return Err(CommandError::Conflict(
            "that directory organisation is already linked to another Payvy company".into(),
        ));
    }

    // If the caller has a `people` row in this company, ensure their subject
    // binding will not conflict.
    let caller_person = store::person_by_actor_in_org(&mut cx.tx, cx.org, &cx.actor.name).await?;
    if let Some(ref p) = caller_person
        && db::preview_subject_check(&mut cx.tx, cx.org, &issuer, p.id, &caller_sub).await?
            == db::SubjectCheck::Conflict
    {
        return Err(CommandError::Conflict(
            "your sign-in binding in this company points to a different subject; reset it first"
                .into(),
        ));
    }

    if cx.preview {
        return Ok(json!({
            "action": "link",
            "directory_organisation_id": input.directory_organisation_id,
            "organisation_name": dir_org.name,
            "issuer": issuer,
            "grants_roles": false,
            "will_stop_email_links": true,
        }));
    }

    let Some(created_link) = db::insert_link(
        &mut cx.tx,
        cx.org,
        input.directory_organisation_id,
        &issuer,
        &cx.actor.name,
        cx.now,
    )
    .await?
    else {
        return Err(CommandError::Conflict(
            "that directory organisation is already linked to another Payvy company".into(),
        ));
    };

    if let Some(ref p) = caller_person
        && db::check_or_bind_subject(&mut cx.tx, cx.org, &issuer, p.id, &caller_sub, cx.now).await?
            == db::SubjectCheck::Conflict
    {
        return Err(CommandError::Conflict(
            "your sign-in binding in this company points to a different subject".into(),
        ));
    }

    let ended_link_sessions = db::enforce_suite_sessions(&mut cx.tx, cx.org, cx.now).await?;
    cx.membership_cache
        .put(cx.org, &caller_sub, dir_org.clone(), cx.now);

    cx.emit(
        "company.suite_linked",
        cx.org,
        json!({
            "directory_organisation_id": created_link.directory_organisation_id,
            "issuer": created_link.issuer,
            "linked_by": cx.actor.name,
            "new_company": false,
            "ended_link_sessions": ended_link_sessions,
        }),
    )
    .await?;

    Ok(json!({
        "link": link_view(&created_link),
        "organisation_name": dir_org.name,
        "ended_link_sessions": ended_link_sessions,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateCompany {
    directory_organisation_id: Uuid,
    name: Option<String>,
    #[serde(default, deserialize_with = "payvy_domain::calendar::deserialize_zone")]
    time_zone: Tz,
}

/// Creates a new Payvy company linked to an unlinked directory organisation
/// owned by the caller. The owner becomes the new company's first Admin.
pub async fn create_company(cx: &mut Cx<'_>, input: CreateCompany) -> Result<Value, CommandError> {
    let (suite, _) = require_suite_and_directory(cx)?;
    let issuer = suite.issuer.clone();

    let caller_sub = caller_suite_sub(cx, &issuer).await?.ok_or_else(|| {
        CommandError::Forbidden(
            "verify your identity through shared sign-in before creating a linked company".into(),
        )
    })?;
    let caller_person = store::person_by_actor_in_org(&mut cx.tx, cx.org, &cx.actor.name)
        .await?
        .ok_or_else(|| {
            CommandError::Forbidden("creating a linked company requires a person account".into())
        })?;

    let created = suite_auth::create_linked_company(
        cx.app_state,
        input.directory_organisation_id,
        &caller_sub,
        &caller_person.email,
        Some(&caller_person.name),
        input.name.as_deref(),
        input.time_zone,
        cx.preview,
    )
    .await
    .map_err(|e| match e {
        CreateLinkedError::NotConfigured => {
            CommandError::NotConfigured("shared sign-in is not configured on this server")
        }
        CreateLinkedError::NotOwner => CommandError::Forbidden(
            "only an owner of the directory organisation can create a company for it".into(),
        ),
        CreateLinkedError::AppNotEnabled => {
            CommandError::Forbidden("Payvy is not enabled for that directory organisation".into())
        }
        CreateLinkedError::AlreadyLinked => CommandError::Conflict(
            "that directory organisation is already linked to a Payvy company".into(),
        ),
        CreateLinkedError::Invalid(msg) => CommandError::Invalid(msg),
        CreateLinkedError::DirectoryUnavailable => {
            CommandError::Directory("the organisation directory is currently unavailable".into())
        }
        CreateLinkedError::Internal(err) => CommandError::Internal(err),
    })?;

    cx.events.push("org.created".to_owned());
    cx.events.push("person.added".to_owned());
    cx.events.push("company.suite_linked".to_owned());

    let mut admin_json = json!(created.admin);
    admin_json["roles"] = json!([payvy_domain::permissions::Role::Admin]);

    Ok(json!({
        "organization": created.organization,
        "admin": admin_json,
        "link": link_view(&created.link),
    }))
}

/// Re-enables shared sign-in enforcement after break-glass recovery.
pub async fn enable(cx: &mut Cx<'_>, _: Empty) -> Result<Value, CommandError> {
    let (suite, dir) = require_suite_and_directory(cx)?;
    let issuer = suite.issuer.clone();

    sso_db::lock_sso(&mut cx.tx, cx.org).await?;
    db::lock_suite(&mut cx.tx, cx.org).await?;

    let link = db::get_link_for_update(&mut cx.tx)
        .await?
        .ok_or(CommandError::NotFound("suite link"))?;
    if link.enforced() {
        return Err(CommandError::Conflict(
            "shared sign-in is already enabled for this company".into(),
        ));
    }
    let sso_conn = sso_db::get_connection_for_update(&mut cx.tx).await?;
    if sso_is_on(sso_conn.as_ref()) {
        return Err(CommandError::Conflict(
            "disable per-company single sign-on before re-enabling shared sign-in".into(),
        ));
    }

    // If the caller has a known directory subject, verify the directory is
    // reachable and the caller is still a member with the app enabled.
    if let Some(sub) = caller_suite_sub(cx, &issuer).await? {
        match dir
            .check_membership(&sub, link.directory_organisation_id)
            .await
        {
            Ok(o) if o.app_enabled => {}
            Ok(_) | Err(DirectoryError::AppNotEnabled) => {
                return Err(CommandError::Forbidden(
                    "Payvy is not enabled for this directory organisation".into(),
                ));
            }
            Err(DirectoryError::NotMember | DirectoryError::NotFound) => {
                return Err(CommandError::Forbidden(
                    "you are not a current member of this directory organisation".into(),
                ));
            }
            Err(e) => return Err(CommandError::Directory(e.to_string())),
        }
    }

    if cx.preview {
        return Ok(json!({
            "action": "enable",
            "directory_organisation_id": link.directory_organisation_id,
            "will_stop_email_links": true,
        }));
    }

    let updated = db::set_enabled(&mut cx.tx, cx.org, &cx.actor.name, cx.now).await?;
    let ended_link_sessions = db::enforce_suite_sessions(&mut cx.tx, cx.org, cx.now).await?;

    cx.emit(
        "company.suite_enabled",
        cx.org,
        json!({
            "directory_organisation_id": updated.directory_organisation_id,
            "issuer": updated.issuer,
            "ended_link_sessions": ended_link_sessions,
        }),
    )
    .await?;

    Ok(json!({
        "link": link_view(&updated),
        "ended_link_sessions": ended_link_sessions,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResetPerson {
    actor: String,
}

/// Clears a person's per-company shared sign-in subject binding so their next
/// shared sign-in binds a new `sub`.
pub async fn reset_person(cx: &mut Cx<'_>, input: ResetPerson) -> Result<Value, CommandError> {
    let actor = input.actor.trim().to_lowercase();
    if actor.is_empty() {
        return Err(CommandError::Invalid("actor can't be empty".into()));
    }
    db::lock_suite(&mut cx.tx, cx.org).await?;
    let link = db::get_link_for_update(&mut cx.tx)
        .await?
        .ok_or(CommandError::NotFound("suite link"))?;
    let person = store::person_by_actor_in_org(&mut cx.tx, cx.org, &actor)
        .await?
        .ok_or(CommandError::NotFound("person"))?;
    if !db::reset_person_subject(&mut cx.tx, cx.org, &link.issuer, person.id).await? {
        return Err(CommandError::Conflict(format!(
            "{} has no recorded shared sign-in binding",
            person.actor
        )));
    }
    cx.emit(
        "suite.person_reset",
        person.id,
        json!({
            "person_id": person.id,
            "actor": person.actor,
            "issuer": link.issuer,
        }),
    )
    .await?;
    Ok(json!({
        "reset": true,
        "actor": person.actor,
        "person_id": person.id,
    }))
}
