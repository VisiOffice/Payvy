//! Shared sign-in and organisation directory administration commands (`suite.*`).
//!
//! All commands here are `person_only: true` (enforced by `commands::run`).
//! Linking an existing company requires a Payvy Admin who is also an owner of
//! the directory organisation, grants no role, refuses while per-company SSO
//! is on, and stops emailed links for this company.

use std::collections::{HashMap, HashSet};

use payvy_domain::calendar::Tz;
use payvy_domain::directory::{DirectoryError, is_vendor_owner_only};
use payvy_store::{self as store, sso as sso_db, suite as db};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::commands::people::{SuspendOutcome, suspend_unbound_person_in_cx};
use crate::directory::{FetchMembersOutcome, fetch_all_members};
use crate::{Actor, AppState, suite_auth};

use super::{CommandError, Cx, Empty};

/// Maps directory errors to fixed Payvy wording so upstream error codes or
/// messages never reach command results, events, or logs.
fn map_directory_error(err: DirectoryError) -> CommandError {
    match err {
        DirectoryError::NotMember => CommandError::Forbidden(
            "you are not a current member of this directory organisation".into(),
        ),
        DirectoryError::AppNotEnabled => {
            CommandError::Forbidden("Payvy is not enabled for that directory organisation".into())
        }
        DirectoryError::Unauthorized => CommandError::Directory(
            "the organisation directory rejected this server's credentials".into(),
        ),
        DirectoryError::SignInRequired => CommandError::Forbidden(
            "verify your identity through shared sign-in and try again".into(),
        ),
        DirectoryError::Forbidden => {
            CommandError::Directory("the organisation directory refused this request".into())
        }
        DirectoryError::SeatRefused(_) => CommandError::Directory(
            "the organisation directory could not update seats for this organisation".into(),
        ),
        DirectoryError::RateLimited => CommandError::RateLimited(
            "the organisation directory rate-limited this request; try again shortly".into(),
        ),
        DirectoryError::Unavailable => {
            CommandError::Directory("the organisation directory is currently unavailable".into())
        }
    }
}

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
    #[serde(default)]
    acknowledge_unmatched_emails: Vec<String>,
}

/// Links this existing Payvy company to an organisation in the directory.
///
/// Requires an existing Payvy Admin (`Permission::Admin`, `person_only: true`)
/// who is also an `Owner` of `directory_organisation_id`. Grants no roles,
/// refuses while per-company SSO is on, stops emailed sign-in links for this
/// company, lists every unbound company person who would lose access in
/// preview (excluding Vendor owner-only outside parties), and requires
/// explicit acknowledgement of those emails (bound into the confirm token)
/// before committing.
pub async fn link(cx: &mut Cx<'_>, input: Link) -> Result<Value, CommandError> {
    let (suite, dir) = require_suite_and_directory(cx)?;
    let issuer = suite.issuer.clone();

    let caller_sub = caller_suite_sub(cx, &issuer).await?.ok_or_else(|| {
        CommandError::Forbidden(
            "verify your identity through shared sign-in before linking this company".into(),
        )
    })?;

    // Check directory ownership and fetch the current member list before
    // taking DB locks.
    let dir_org = match dir
        .check_membership(&caller_sub, input.directory_organisation_id)
        .await
    {
        Ok(o) => o,
        Err(DirectoryError::NotMember) => {
            return Err(CommandError::Forbidden(
                "only an owner of the directory organisation can link an existing company".into(),
            ));
        }
        Err(e) => return Err(map_directory_error(e)),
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

    let dir_members = match fetch_all_members(dir, input.directory_organisation_id).await {
        FetchMembersOutcome::Members(m) => m,
        FetchMembersOutcome::AppNotEnabled => {
            return Err(CommandError::Forbidden(
                "Payvy is not enabled for that directory organisation".into(),
            ));
        }
        FetchMembersOutcome::PagingError(_) => {
            return Err(CommandError::Directory(
                "the organisation directory returned an incomplete member list; try again shortly"
                    .into(),
            ));
        }
        FetchMembersOutcome::DirectoryError(e) => return Err(map_directory_error(e)),
    };
    let live_subs: HashSet<String> = dir_members.iter().map(|m| m.sub.clone()).collect();
    let live_emails: HashSet<String> = dir_members
        .iter()
        .map(|m| m.email.trim().to_ascii_lowercase())
        .filter(|e| !e.is_empty())
        .collect();

    // Lock SSO first, then suite, then roles/people, to avoid deadlocks with
    // `sso.activate` and concurrent person/role changes.
    sso_db::lock_sso(&mut cx.tx, cx.org).await?;
    db::lock_suite(&mut cx.tx, cx.org).await?;
    store::lock_roles(&mut cx.tx, cx.org).await?;
    store::lock_people(&mut cx.tx, cx.org).await?;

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

    // Determine every active unbound company person who would lose access
    // (not Vendor owner-only, not bound to a live member, and email not
    // matching any directory member).
    let active_people = store::people(&mut cx.tx, cx.org).await?;
    let bound_map: HashMap<Uuid, String> =
        db::list_bound_active_people(&mut cx.tx, cx.org, &issuer)
            .await?
            .into_iter()
            .map(|b| (b.person_id, b.sub))
            .collect();
    let caller_person_id = caller_person.as_ref().map(|p| p.id);

    let mut losing_access: Vec<(store::Person, Vec<payvy_domain::permissions::Role>)> = Vec::new();
    for p in active_people {
        if caller_person_id == Some(p.id) {
            continue;
        }
        let roles = store::actor_roles(&mut cx.tx, cx.org, &p.actor).await?;
        if is_vendor_owner_only(&roles) {
            continue;
        }
        let matched = match bound_map.get(&p.id) {
            Some(sub) => live_subs.contains(sub),
            None => live_emails.contains(&p.email.trim().to_ascii_lowercase()),
        };
        if !matched {
            losing_access.push((p, roles));
        }
    }
    losing_access.sort_by(|(a, _), (b, _)| {
        a.name
            .to_lowercase()
            .cmp(&b.name.to_lowercase())
            .then_with(|| a.email.cmp(&b.email))
            .then_with(|| a.actor.cmp(&b.actor))
    });

    let acknowledged: HashSet<String> = input
        .acknowledge_unmatched_emails
        .iter()
        .map(|e| e.trim().to_ascii_lowercase())
        .filter(|e| !e.is_empty())
        .collect();
    let missing_ack: Vec<&store::Person> = losing_access
        .iter()
        .map(|(p, _)| p)
        .filter(|p| !acknowledged.contains(&p.email.trim().to_ascii_lowercase()))
        .collect();

    let people_losing_access_json: Vec<Value> = losing_access
        .iter()
        .map(|(p, roles)| {
            json!({
                "person_id": p.id,
                "actor": p.actor,
                "name": p.name,
                "email": p.email,
                "roles": roles,
            })
        })
        .collect();

    if cx.preview {
        return Ok(json!({
            "action": "link",
            "directory_organisation_id": input.directory_organisation_id,
            "organisation_name": dir_org.name,
            "issuer": issuer,
            "grants_roles": false,
            "will_stop_email_links": true,
            "people_losing_access": people_losing_access_json,
            "requires_acknowledgement": !missing_ack.is_empty(),
        }));
    }

    if !missing_ack.is_empty() {
        let names_and_emails: Vec<String> = missing_ack
            .iter()
            .map(|p| format!("{} ({})", p.name, p.email))
            .collect();
        return Err(CommandError::Conflict(format!(
            "linking would suspend {} {} not found in {}: {}. Preview again with acknowledge_unmatched_emails listing those addresses to confirm.",
            missing_ack.len(),
            if missing_ack.len() == 1 {
                "person"
            } else {
                "people"
            },
            dir_org.name,
            names_and_emails.join(", "),
        )));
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

    let linked_by = cx.actor.name.clone();
    let mut suspended_count = 0usize;
    for (p, _) in &losing_access {
        match suspend_unbound_person_in_cx(cx, &p.actor, &linked_by, "suite_linked").await? {
            SuspendOutcome::Suspended {
                newly_suspended,
                revoked_connections,
                ..
            } => {
                for _ in 0..revoked_connections {
                    cx.events.push("connection.revoked".to_owned());
                }
                if newly_suspended {
                    cx.events.push("person.directory_suspended".to_owned());
                    suspended_count += 1;
                }
            }
            SuspendOutcome::SkippedLastAdmin {
                recorded_event: true,
                ..
            } => {
                cx.events
                    .push("directory.reconcile_skipped_last_admin".to_owned());
            }
            SuspendOutcome::SkippedLastAdmin {
                recorded_event: false,
                ..
            }
            | SuspendOutcome::SkippedVendorOwner { .. }
            | SuspendOutcome::NotFound => {}
        }
    }

    cx.emit(
        "company.suite_linked",
        cx.org,
        json!({
            "directory_organisation_id": created_link.directory_organisation_id,
            "issuer": created_link.issuer,
            "linked_by": cx.actor.name,
            "new_company": false,
            "ended_link_sessions": ended_link_sessions,
            "acknowledged_unmatched_count": losing_access.len(),
            "suspended_count": suspended_count,
        }),
    )
    .await?;

    Ok(json!({
        "link": link_view(&created_link),
        "organisation_name": dir_org.name,
        "ended_link_sessions": ended_link_sessions,
        "people_losing_access": people_losing_access_json,
        "suspended_count": suspended_count,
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

/// Core `suite.create_company` implementation shared by `commands::run` (for
/// signed-in people) and `commands::run_suite_create_company` (for verified
/// shared sign-in people creating their first Payvy company after consuming a
/// choice ticket).
pub(crate) async fn execute_create_company(
    state: &AppState,
    actor: &Actor,
    owner_email: &str,
    owner_name: Option<&str>,
    input: CreateCompany,
    preview: bool,
) -> Result<(Value, Vec<String>), CommandError> {
    let suite = state.suite.as_deref().ok_or(CommandError::NotConfigured(
        "shared sign-in is not configured on this server (set PAYVY_SUITE_ISSUER, PAYVY_SUITE_CLIENT_ID, and PAYVY_SUITE_CLIENT_SECRET)",
    ))?;
    let dir = state
        .directory
        .as_deref()
        .ok_or(CommandError::NotConfigured(
            "organisation directory is not configured on this server (set PAYVY_DIRECTORY_URL)",
        ))?;

    let owner_sub = actor.suite_sub.as_deref().ok_or_else(|| {
        CommandError::Forbidden(
            "verify your identity through shared sign-in before creating a linked company".into(),
        )
    })?;

    let dir_org = match dir
        .check_membership(owner_sub, input.directory_organisation_id)
        .await
    {
        Ok(o) => o,
        Err(DirectoryError::NotMember) => {
            return Err(CommandError::Forbidden(
                "only an owner of the directory organisation can create a company for it".into(),
            ));
        }
        Err(e) => return Err(map_directory_error(e)),
    };
    if !dir_org.app_enabled {
        return Err(CommandError::Forbidden(
            "Payvy is not enabled for that directory organisation".into(),
        ));
    }
    if !dir_org.role.is_owner() {
        return Err(CommandError::Forbidden(
            "only an owner of the directory organisation can create a company for it".into(),
        ));
    }

    let raw_name = input.name.as_deref().unwrap_or(&dir_org.name);
    let org_name = super::valid_org_name(raw_name)?;
    let email = owner_email.trim().to_ascii_lowercase();
    if email.is_empty() || !email.contains('@') || email.len() > 320 {
        return Err(CommandError::Invalid("owner email is invalid".to_owned()));
    }
    let owner_actor = suite_auth::derive_owner_actor(&email);
    let display_name = owner_name
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.chars().count() <= 200 && !s.chars().any(char::is_control))
        .unwrap_or(&owner_actor)
        .to_owned();

    let now = (state.clock)();
    let outcome = state
        .store
        .create_linked_organization(
            &db::CreateLinkedOrgInput {
                directory_organisation_id: input.directory_organisation_id,
                issuer: &suite.issuer,
                org_name: &org_name,
                time_zone: input.time_zone.name(),
                owner_sub,
                owner_actor: &owner_actor,
                owner_email: &email,
                owner_name: &display_name,
                now,
            },
            preview,
        )
        .await?;

    let created = match outcome {
        db::CreateLinkedOrgOutcome::Created(c) => {
            if !preview {
                state
                    .membership_cache
                    .put(c.organization.id, owner_sub, dir_org, now);
            }
            *c
        }
        db::CreateLinkedOrgOutcome::AlreadyLinked => {
            return Err(CommandError::Conflict(
                "that directory organisation is already linked to a Payvy company".into(),
            ));
        }
    };

    let events = vec![
        "org.created".to_owned(),
        "person.added".to_owned(),
        "company.suite_linked".to_owned(),
    ];

    let mut admin_json = json!(created.admin);
    admin_json["roles"] = json!([payvy_domain::permissions::Role::Admin]);

    Ok((
        json!({
            "organization": created.organization,
            "admin": admin_json,
            "link": link_view(&created.link),
        }),
        events,
    ))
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
    let actor = cx.actor.clone().with_suite_sub(caller_sub);

    let (result, events) = execute_create_company(
        cx.app_state,
        &actor,
        &caller_person.email,
        Some(&caller_person.name),
        input,
        cx.preview,
    )
    .await?;
    cx.events.extend(events);
    Ok(result)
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
            Err(e) => return Err(map_directory_error(e)),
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

/// Active directory alerts surfaced to Admins in Waiting on you (`inbox.get`).
pub(crate) async fn directory_notices_for_inbox(
    cx: &mut Cx<'_>,
) -> Result<Vec<Value>, CommandError> {
    let notices = db::list_directory_notices(&mut cx.tx, cx.org).await?;
    let mut out = Vec::with_capacity(notices.len());
    for n in notices {
        let message = match n.kind.as_str() {
            "last_admin_removal_blocked" => {
                let name = n.details["name"]
                    .as_str()
                    .or_else(|| n.details["actor"].as_str())
                    .unwrap_or(&n.subject_key);
                let email = n.details["email"].as_str().unwrap_or("");
                if email.is_empty() {
                    format!(
                        "{name} left the directory organisation, but couldn't be removed because they are the last Admin. Assign another Admin so Payvy can remove them."
                    )
                } else {
                    format!(
                        "{name} ({email}) left the directory organisation, but couldn't be removed because they are the last Admin. Assign another Admin so Payvy can remove them."
                    )
                }
            }
            "reconcile_guard_triggered" => match n.details["reason"].as_str() {
                Some("empty_member_list") => {
                    "The organisation directory returned an empty member list while this company has active people, so reconciliation removed no one. Check the directory link in Settings → Shared sign-in.".to_owned()
                }
                _ => {
                    let would_remove = n.details["would_remove"].as_u64().unwrap_or(0);
                    let bound_people = n.details["bound_people"].as_u64().unwrap_or(0);
                    let threshold = n.details["threshold"].as_u64().unwrap_or(2);
                    format!(
                        "Directory reconciliation paused without removing anyone: the returned member list would have removed {would_remove} of {bound_people} bound people (above the safety limit of {threshold}). Check the directory before removing people."
                    )
                }
            },
            "seat_refused" => {
                let name = n.details["name"]
                    .as_str()
                    .or_else(|| n.details["actor"].as_str())
                    .unwrap_or(&n.subject_key);
                match n.details["reason"]
                    .as_str()
                    .and_then(payvy_domain::directory::SeatRefusal::parse)
                {
                    Some(refusal) => {
                        payvy_domain::directory::seat_refused_notice_message(name, refusal)
                    }
                    None => format!(
                        "{name} has a role but no paid seat. An organisation owner can add a seat in the organisation's billing."
                    ),
                }
            }
            "seat_pending" => {
                // Hidden while retrying transiently; surface after 24 hours of
                // transient failures so an Admin isn't left unaware.
                let failed_since = n.details["first_failed_at"]
                    .as_str()
                    .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                    .map(|dt| dt.with_timezone(&chrono::Utc))
                    .or_else(|| {
                        n.details["sub"]
                            .as_str()
                            .filter(|s| !s.is_empty())
                            .map(|_| n.first_seen_at)
                    });
                let Some(since) = failed_since else {
                    continue;
                };
                if cx.now - since < chrono::Duration::hours(24) {
                    continue;
                }
                let name = n.details["name"]
                    .as_str()
                    .or_else(|| n.details["actor"].as_str())
                    .unwrap_or(&n.subject_key);
                payvy_domain::directory::seat_pending_notice_message(name)
            }
            _ => "A directory check needs an Admin's attention.".to_owned(),
        };
        out.push(json!({
            "kind": n.kind,
            "subject_key": n.subject_key,
            "person_id": n.person_id,
            "details": n.details,
            "message": message,
            "first_seen_at": n.first_seen_at,
            "last_seen_at": n.last_seen_at,
        }));
    }
    Ok(out)
}
