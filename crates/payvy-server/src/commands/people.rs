//! Who can sign in to the web app. A person signs in with a link sent to
//! their email and acts as the actor of the same name.

use std::collections::HashMap;

use chrono::Duration;
use payvy_domain::directory::is_vendor_owner_only;
use payvy_store::{self as store, ActorKind, NewPerson, Person, Role, suite as suite_db};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use super::{CommandError, Cx, text};

pub async fn list(cx: &mut Cx<'_>) -> Result<Value, CommandError> {
    let mut people = Vec::new();
    let access = store::people_access(&mut cx.tx, cx.org).await?;
    let suspended: HashMap<Uuid, suite_db::DirectorySuspension> =
        suite_db::list_suspended_people(&mut cx.tx, cx.org)
            .await?
            .into_iter()
            .map(|s| (s.person_id, s))
            .collect();
    for p in store::people(&mut cx.tx, cx.org).await? {
        let roles = store::actor_roles(&mut cx.tx, cx.org, &p.actor).await?;
        let mut row = json!(p);
        row["roles"] = json!(roles);
        if let Some(a) = access.iter().find(|a| a.person_id == p.id) {
            row["invited_at"] = json!(a.invited_at);
            row["invited_by"] = json!(a.invited_by);
            row["last_signed_in_at"] = json!(a.last_signed_in_at);
        }
        if let Some(s) = suspended.get(&p.id) {
            row["directory_status"] = json!("not_in_organisation");
            row["directory_suspended_at"] = json!(s.suspended_at);
        }
        people.push(row);
    }
    Ok(json!({ "people": people }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Add {
    email: String,
    name: String,
    actor: Option<String>,
    roles: Option<Vec<Role>>,
    #[serde(default)]
    send_invitation: bool,
}

pub(crate) fn valid_actor(a: &str) -> bool {
    let mut chars = a.chars();
    a.len() <= 64
        && chars
            .next()
            .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "._-".contains(c))
}

pub async fn add(cx: &mut Cx<'_>, input: Add) -> Result<Value, CommandError> {
    let roles = validate_roles(input.roles.unwrap_or_else(|| vec![Role::ApClerk]))?;
    let email = input.email.trim().to_lowercase();
    let Some((local, domain)) = email.split_once('@') else {
        return Err(CommandError::Invalid("email needs an @".into()));
    };
    if local.is_empty() || domain.is_empty() || email.contains(char::is_whitespace) {
        return Err(CommandError::Invalid(format!(
            "{email} isn't an email address"
        )));
    }
    let name = text(Some(input.name))
        .ok_or_else(|| CommandError::Invalid("name can't be empty".into()))?;
    let actor = match text(input.actor) {
        Some(a) => a.to_lowercase(),
        None => local.split('+').next().unwrap_or(local).to_owned(),
    };
    if !valid_actor(&actor) {
        return Err(CommandError::Invalid(format!(
            "actor {actor:?} must be a-z 0-9 . _ - (up to 64), starting with a letter or digit; pass actor to choose one"
        )));
    }
    if store::has_live_agent_connection_actor(&mut cx.tx, cx.org, &actor, cx.now).await? {
        return Err(CommandError::Conflict(format!(
            "{actor} is already used by an active agent connection; revoke it in Settings > Agents or pass a different actor"
        )));
    }
    let person = store::insert_person(
        &mut cx.tx,
        &NewPerson {
            org_id: cx.org,
            actor: &actor,
            email: &email,
            name: &name,
            created_at: cx.now,
            created_by: &cx.actor.name,
        },
    )
    .await?
    .ok_or_else(|| {
        CommandError::Conflict(format!(
            "someone here already signs in as {actor} or with {email}; pass a different actor, or person.remove them first"
        ))
    })?;
    store::set_actor_roles(&mut cx.tx, cx.org, &actor, &roles).await?;
    if roles.contains(&Role::Admin) && store::sign_in_admins(&mut cx.tx, cx.org).await?.len() > 1 {
        suite_db::clear_directory_notices_of_kind(&mut cx.tx, cx.org, "last_admin_removal_blocked")
            .await?;
    }
    cx.emit(
        "person.added",
        person.id,
        json!({ "actor": person.actor, "email": person.email, "name": person.name, "roles": roles }),
    )
    .await?;
    let invitation = if input.send_invitation {
        Some(send_invitation(cx, &person, &roles).await?)
    } else {
        None
    };
    let mut person = json!(person);
    person["roles"] = json!(roles);
    Ok(json!({
        "person": person,
        "invitation": invitation,
        "next": match invitation {
            Some("sent") => "they were emailed how to sign in",
            _ => "they open the web app and ask for a sign-in link with this email",
        },
    }))
}

/// How long before the same person can be invited again.
const INVITE_AGAIN_MINUTES: i64 = 5;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Invite {
    actor: String,
}

/// Emails someone who can already sign in how to do it. It carries no
/// sign-in link: they ask for one with their address, as anyone does.
pub async fn invite(cx: &mut Cx<'_>, input: Invite) -> Result<Value, CommandError> {
    let actor = input.actor.trim().to_lowercase();
    let (person, invited_at) = store::person_for_invitation(&mut cx.tx, cx.org, &actor)
        .await?
        .ok_or(CommandError::NotFound("person"))?;
    if cx.auth.is_none() {
        return Err(CommandError::Conflict(
            "this server sends no email (PAYVY_PUBLIC_URL is not set); tell them to open the web app and enter their address".into(),
        ));
    }
    if let Some(at) = invited_at
        && cx.now - at < Duration::minutes(INVITE_AGAIN_MINUTES)
    {
        return Err(CommandError::Conflict(format!(
            "{} was invited less than {INVITE_AGAIN_MINUTES} minutes ago; give the email a moment to arrive",
            person.name
        )));
    }
    let roles = store::actor_roles(&mut cx.tx, cx.org, &person.actor).await?;
    let invitation = send_invitation(cx, &person, &roles).await?;
    Ok(json!({
        "invited": person.actor,
        "email": person.email,
        "invitation": invitation,
        "invited_at": cx.now,
    }))
}

/// Records the invitation and queues its mail for after the commit. Answers
/// `sent`, or `not_configured` when this server has no way to send mail (the
/// person is still added; nothing is recorded as an invitation).
async fn send_invitation(
    cx: &mut Cx<'_>,
    person: &Person,
    roles: &[Role],
) -> Result<&'static str, CommandError> {
    let Some(auth) = cx.auth else {
        return Ok("not_configured");
    };
    let company = store::organization(&mut cx.tx, cx.org)
        .await?
        .map(|o| o.name)
        .unwrap_or_default();
    // The inviter by the name people know them by, when they sign in here.
    let invited_by = store::people(&mut cx.tx, cx.org)
        .await?
        .into_iter()
        .find(|p| p.actor == cx.actor.name)
        .map(|p| p.name)
        .unwrap_or_else(|| cx.actor.name.clone());
    let role_words: Vec<&str> = roles.iter().map(|r| role_word(*r)).collect();
    store::mark_person_invited(&mut cx.tx, cx.org, person.id, cx.now, &cx.actor.name).await?;
    cx.emit(
        "person.invited",
        person.id,
        json!({ "actor": person.actor, "email": person.email }),
    )
    .await?;
    cx.mail_after_commit
        .push(crate::emails::invitation(&crate::emails::Invitation {
            to: &person.email,
            name: &person.name,
            company: &company,
            invited_by: &invited_by,
            roles: &role_words,
            public_url: &auth.public_url,
        }));
    Ok("sent")
}

fn role_word(role: Role) -> &'static str {
    match role {
        Role::Admin => "Admin",
        Role::ApClerk => "AP clerk",
        Role::Approver => "Approver",
        Role::PaymentReleaser => "Payment releaser",
        Role::VendorOwner => "Vendor owner",
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Remove {
    actor: String,
}

/// A bill whose open approval step would have no remaining eligible approver
/// if the person were removed or lost `Permission::Approve`.
#[derive(Debug, Clone)]
pub(crate) struct StrandedApproval {
    pub bill_id: uuid::Uuid,
    pub invoice_number: String,
    pub step_id: String,
}

/// Outcome of [`remove_person_in_cx`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RemoveOutcome {
    Removed { id: Uuid, events: Vec<String> },
    NotFound,
    SkippedLastAdmin { id: Uuid, recorded_event: bool },
    SkippedVendorOwner { id: Uuid },
}

/// Outcome of [`suspend_unbound_person_in_cx`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SuspendOutcome {
    Suspended {
        id: Uuid,
        newly_suspended: bool,
        revoked_connections: usize,
    },
    NotFound,
    SkippedLastAdmin {
        id: Uuid,
        recorded_event: bool,
    },
    SkippedVendorOwner {
        id: Uuid,
    },
}

/// Records an active `last_admin_removal_blocked` notice (for Waiting on you)
/// and emits `directory.reconcile_skipped_last_admin` ONLY on the state
/// transition (first time this Admin is blocked, not on subsequent hourly runs).
async fn record_last_admin_removal_blocked(
    tx: &mut store::Tx,
    org_id: Uuid,
    person: &Person,
    by: &str,
    trigger: &str,
    now: chrono::DateTime<chrono::Utc>,
) -> anyhow::Result<bool> {
    let details = json!({
        "actor": person.actor,
        "person_id": person.id,
        "name": person.name,
        "email": person.email,
        "reason": "last_admin",
        "trigger": trigger,
    });
    let state_changed = suite_db::upsert_directory_notice(
        tx,
        org_id,
        "last_admin_removal_blocked",
        &person.actor,
        Some(person.id),
        &details,
        now,
    )
    .await?;
    if state_changed {
        tracing::warn!(
            org = %org_id,
            actor = %person.actor,
            trigger = %trigger,
            "directory removal skipped for last admin"
        );
        store::append_event(
            tx,
            org_id,
            "directory.reconcile_skipped_last_admin",
            Some(person.id),
            by,
            &details,
            now,
        )
        .await?;
    }
    Ok(state_changed)
}

/// Single shared removal path used by `person.remove` and by organisation
/// directory revocations (membership webhook, sign-in membership re-check,
/// and hourly reconciliation).
///
/// For directory-driven removals (`reason.is_some()`):
/// - Takes role and people locks.
/// - Never removes Vendor owner-only people (outside parties).
/// - Never removes the last Admin: skips removal, upserts a Waiting-on-you
///   notice, and emits `directory.reconcile_skipped_last_admin` once per state
///   change.
/// - Warns and records `person.removal_stranded_approvals` in the same
///   transaction if removing that person strands an open approval step.
///
/// For a person caller (`reason.is_none()`), refuses if any bill would be
/// stranded.
///
/// Marks the person removed, deletes their roles, subject binding, suspension,
/// and notices, revokes their person API keys, ends their sessions (and logout
/// routing entries), revokes any OAuth agent connections they approved, and
/// appends `connection.revoked`, optional `person.removal_stranded_approvals`,
/// and `person.removed` events — all inside `cx.tx`.
pub(crate) async fn remove_person_in_cx(
    cx: &mut Cx<'_>,
    actor: &str,
    removed_by: &str,
    reason: Option<&str>,
) -> Result<RemoveOutcome, CommandError> {
    if let Some(trigger) = reason {
        store::lock_roles(&mut cx.tx, cx.org).await?;
        store::lock_people(&mut cx.tx, cx.org).await?;
        let Some(person) = store::person_by_actor_in_org(&mut cx.tx, cx.org, actor).await? else {
            return Ok(RemoveOutcome::NotFound);
        };
        let roles = store::actor_roles(&mut cx.tx, cx.org, actor).await?;
        if is_vendor_owner_only(&roles) {
            return Ok(RemoveOutcome::SkippedVendorOwner { id: person.id });
        }
        if is_last_admin(&mut cx.tx, cx.org, actor).await? {
            let recorded = record_last_admin_removal_blocked(
                &mut cx.tx, cx.org, &person, removed_by, trigger, cx.now,
            )
            .await?;
            return Ok(RemoveOutcome::SkippedLastAdmin {
                id: person.id,
                recorded_event: recorded,
            });
        }
    }
    let stranded = find_stranded_approvals(cx, actor).await?;
    if reason.is_none()
        && let Some(first) = stranded.first()
    {
        return Err(CommandError::Conflict(format!(
            "bill {} is waiting on {actor}'s approval (step {}) and nobody else can still approve that step; have them approve or reject it first — it keeps the workflow version it arrived under",
            first.invoice_number, first.step_id
        )));
    }
    let Some(id) = store::remove_person(&mut cx.tx, cx.org, actor, cx.now, removed_by).await?
    else {
        return Ok(RemoveOutcome::NotFound);
    };
    let conn_by = match reason {
        Some(r) => format!("system:{r}"),
        None => "system:approver_removed".to_owned(),
    };
    let conn_reason = reason.unwrap_or("approver_removed");
    let revoked_conns =
        store::revoke_connections_approved_by(&mut cx.tx, cx.org, actor, &conn_by, cx.now).await?;
    let mut emitted = Vec::with_capacity(revoked_conns.len() + 2);
    for conn_id in revoked_conns {
        store::append_event(
            &mut cx.tx,
            cx.org,
            "connection.revoked",
            Some(conn_id),
            removed_by,
            &json!({ "connection_id": conn_id, "reason": conn_reason, "approver": actor }),
            cx.now,
        )
        .await?;
        emitted.push("connection.revoked".to_owned());
    }
    if let Some(r) = reason
        && !stranded.is_empty()
    {
        let bills_json: Vec<Value> = stranded
            .iter()
            .map(|s| {
                json!({
                    "bill_id": s.bill_id,
                    "invoice_number": s.invoice_number,
                    "step_id": s.step_id,
                })
            })
            .collect();
        tracing::warn!(
            org = %cx.org,
            actor = %actor,
            reason = %r,
            stranded_bills = stranded.len(),
            "directory removal left open bills with no eligible approver"
        );
        store::append_event(
            &mut cx.tx,
            cx.org,
            "person.removal_stranded_approvals",
            Some(id),
            removed_by,
            &json!({
                "actor": actor,
                "reason": r,
                "bills": bills_json,
            }),
            cx.now,
        )
        .await?;
        emitted.push("person.removal_stranded_approvals".to_owned());
    }
    let payload = match reason {
        Some(r) => json!({ "actor": actor, "reason": r }),
        None => json!({ "actor": actor }),
    };
    store::append_event(
        &mut cx.tx,
        cx.org,
        "person.removed",
        Some(id),
        removed_by,
        &payload,
        cx.now,
    )
    .await?;
    emitted.push("person.removed".to_owned());
    Ok(RemoveOutcome::Removed {
        id,
        events: emitted,
    })
}

/// Suspends an active, unbound person in a linked company whose email does not
/// match any directory member (or who left via `member.left` webhook).
///
/// - Vendor owner-only people are outside parties and are left untouched.
/// - The last Admin is never suspended: skipped with a once-per-state-change
///   `directory.reconcile_skipped_last_admin` event and Waiting-on-you notice.
/// - Otherwise: revokes person API keys, ends sessions (and logout routes),
///   revokes approved MCP agent connections, preserves `people` and
///   `actor_roles`, records `directory_suspensions` ("Not in the organisation"),
///   and emits `person.directory_suspended` once per state change.
pub(crate) async fn suspend_unbound_person_in_cx(
    cx: &mut Cx<'_>,
    actor: &str,
    by: &str,
    reason: &str,
) -> Result<SuspendOutcome, CommandError> {
    store::lock_roles(&mut cx.tx, cx.org).await?;
    store::lock_people(&mut cx.tx, cx.org).await?;
    let Some(person) = store::person_by_actor_in_org(&mut cx.tx, cx.org, actor).await? else {
        return Ok(SuspendOutcome::NotFound);
    };
    let roles = store::actor_roles(&mut cx.tx, cx.org, actor).await?;
    if is_vendor_owner_only(&roles) {
        return Ok(SuspendOutcome::SkippedVendorOwner { id: person.id });
    }
    if is_last_admin(&mut cx.tx, cx.org, actor).await? {
        let recorded =
            record_last_admin_removal_blocked(&mut cx.tx, cx.org, &person, by, reason, cx.now)
                .await?;
        return Ok(SuspendOutcome::SkippedLastAdmin {
            id: person.id,
            recorded_event: recorded,
        });
    }

    store::revoke_person_credentials(&mut cx.tx, cx.org, person.id, &person.actor, cx.now).await?;
    let conn_by = format!("system:{reason}");
    let revoked_conns =
        store::revoke_connections_approved_by(&mut cx.tx, cx.org, &person.actor, &conn_by, cx.now)
            .await?;
    for conn_id in &revoked_conns {
        store::append_event(
            &mut cx.tx,
            cx.org,
            "connection.revoked",
            Some(*conn_id),
            by,
            &json!({ "connection_id": conn_id, "reason": reason, "approver": person.actor }),
            cx.now,
        )
        .await?;
    }

    let newly_suspended =
        suite_db::record_directory_suspension(&mut cx.tx, cx.org, person.id, reason, cx.now)
            .await?;
    if newly_suspended {
        store::append_event(
            &mut cx.tx,
            cx.org,
            "person.directory_suspended",
            Some(person.id),
            by,
            &json!({
                "actor": person.actor,
                "person_id": person.id,
                "email": person.email,
                "reason": reason,
            }),
            cx.now,
        )
        .await?;
    }

    Ok(SuspendOutcome::Suspended {
        id: person.id,
        newly_suspended,
        revoked_connections: revoked_conns.len(),
    })
}

/// Revokes sessions, person API keys, and approved OAuth agent connections for
/// every active company person (excluding Vendor owner-only outside parties)
/// in a linked company when the directory disables this application for the
/// organisation. Preserves `people` and `actor_roles` so re-enabling the app
/// does not lose company role configuration.
pub(crate) async fn revoke_company_access(
    tx: &mut store::Tx,
    org_id: uuid::Uuid,
    now: chrono::DateTime<chrono::Utc>,
    by: &str,
    reason: &str,
) -> anyhow::Result<usize> {
    let people = store::people(tx, org_id).await?;
    let mut revoked_people = 0usize;
    let conn_by = format!("system:{reason}");
    for p in &people {
        let roles = store::actor_roles(tx, org_id, &p.actor).await?;
        if is_vendor_owner_only(&roles) {
            continue;
        }
        store::revoke_person_credentials(tx, org_id, p.id, &p.actor, now).await?;
        let revoked_conns =
            store::revoke_connections_approved_by(tx, org_id, &p.actor, &conn_by, now).await?;
        for conn_id in revoked_conns {
            store::append_event(
                tx,
                org_id,
                "connection.revoked",
                Some(conn_id),
                by,
                &json!({ "connection_id": conn_id, "reason": reason, "approver": p.actor }),
                now,
            )
            .await?;
        }
        revoked_people += 1;
    }
    store::append_event(
        tx,
        org_id,
        "company.suite_app_disabled",
        Some(org_id),
        by,
        &json!({ "reason": reason, "affected_people": revoked_people }),
        now,
    )
    .await?;
    Ok(revoked_people)
}

pub async fn remove(cx: &mut Cx<'_>, input: Remove) -> Result<Value, CommandError> {
    let actor = input.actor.trim().to_lowercase();
    let people = store::lock_people(&mut cx.tx, cx.org).await?;
    if !people.contains(&actor) {
        return Err(CommandError::NotFound("person"));
    }
    if cx.actor.kind == ActorKind::Person && cx.actor.name == actor {
        return Err(CommandError::Forbidden(
            "you can't remove yourself; ask someone else who signs in here".into(),
        ));
    }
    if people.len() <= 1 {
        return Err(CommandError::Conflict(format!(
            "{actor} is the last person who can sign in; add someone else first"
        )));
    }
    protect_last_admin(cx, &actor).await?;
    let removed_by = cx.actor.name.clone();
    let RemoveOutcome::Removed {
        events: emitted, ..
    } = remove_person_in_cx(cx, &actor, &removed_by, None).await?
    else {
        return Err(CommandError::NotFound("person"));
    };
    cx.events.extend(emitted);
    Ok(
        json!({ "removed": actor, "note": "signed out everywhere; their past actions stay on the record" }),
    )
}

fn validate_roles(mut roles: Vec<Role>) -> Result<Vec<Role>, CommandError> {
    if roles.is_empty() || roles.len() > 5 {
        return Err(CommandError::Invalid(
            "choose at least one role (at most five)".into(),
        ));
    }
    roles.sort();
    let original = roles.len();
    roles.dedup();
    if roles.len() != original {
        return Err(CommandError::Invalid("a role is listed twice".into()));
    }
    Ok(roles)
}
/// Taking away the approval ability of the last person who could still
/// approve a waiting bill's step would strand that bill: it keeps the
/// workflow version it arrived under. So role loss (and removal) is
/// refused exactly when the actor is that last eligible approver —
/// an "all" step needs everyone who hasn't approved yet; an "any" step
/// (named or open to anyone) needs only one eligible approver left.
/// "Eligible" is whatever `duties::turn` — the same code that actually
/// approves bills — says for that bill, built the way bills.rs builds
/// it, so the two can never drift: whoever already approved a step on
/// the bill, and (when the company rule is on) whoever entered it or
/// uploaded its document, are out, having the role notwithstanding.
/// Role changes at other times stay possible, and queued notices
/// recheck eligibility before send.
async fn approver_strand_refusal(cx: &mut Cx<'_>, actor: &str) -> Result<(), CommandError> {
    if let Some(first) = find_stranded_approvals(cx, actor).await?.into_iter().next() {
        return Err(CommandError::Conflict(format!(
            "bill {} is waiting on {actor}'s approval (step {}) and nobody else can still approve that step; have them approve or reject it first — it keeps the workflow version it arrived under",
            first.invoice_number, first.step_id
        )));
    }
    Ok(())
}

async fn find_stranded_approvals(
    cx: &mut Cx<'_>,
    actor: &str,
) -> Result<Vec<StrandedApproval>, CommandError> {
    use payvy_domain::bills::State;
    use payvy_domain::permissions::Permission;
    use payvy_domain::workflow::{Require, Status, StepKind, Workflow};
    let roles = store::actor_roles(&mut cx.tx, cx.org, actor).await?;
    if !Permission::Approve.allows(&roles) {
        return Ok(Vec::new());
    }
    // Who in the company can approve, by actor.
    let mut can_approve: std::collections::HashMap<String, bool> = std::collections::HashMap::new();
    for p in store::people(&mut cx.tx, cx.org).await? {
        let r = store::actor_roles(&mut cx.tx, cx.org, &p.actor).await?;
        can_approve.insert(p.actor, Permission::Approve.allows(&r));
    }
    let rules = payvy_domain::duties::Rules {
        submitter_cannot_approve: store::approval_rules(&mut cx.tx)
            .await?
            .submitter_cannot_approve,
    };
    let approver_people: Vec<String> = can_approve
        .iter()
        .filter(|(_, ok)| **ok)
        .map(|(name, _)| name.clone())
        .collect();
    let bills = store::list_bills(&mut cx.tx, Some(State::Open), None, None, 5_000).await?;
    if bills.is_empty() {
        return Ok(Vec::new());
    }
    let wf_ids: Vec<uuid::Uuid> = bills.iter().filter_map(|b| b.workflow_id).collect();
    let workflows: std::collections::HashMap<uuid::Uuid, Workflow> =
        store::workflows_by_id(&mut cx.tx, &wf_ids)
            .await?
            .into_iter()
            .collect();
    let ids: Vec<uuid::Uuid> = bills.iter().map(|b| b.id).collect();
    let (approvals, signals) = store::facts(&mut cx.tx, &ids).await?;
    let uploaders = store::bill_uploaders(&mut cx.tx, &ids).await?;
    let limits = store::auto_pay_limits(&mut cx.tx).await?;
    let builtin = Workflow::builtin_default();
    let mut stranded = Vec::new();
    for bill in &bills {
        let wf = bill
            .workflow_id
            .and_then(|id| workflows.get(&id))
            .unwrap_or(&builtin);
        let a: Vec<_> = approvals
            .iter()
            .filter(|(b, _)| *b == bill.id)
            .map(|(_, a)| a.clone())
            .collect();
        let s: Vec<_> = signals
            .iter()
            .filter(|(b, _)| *b == bill.id)
            .map(|(_, s)| s.clone())
            .collect();
        let progress =
            super::bills::evaluate(cx, bill, wf, &a, &s, limits.for_vendor(bill.vendor_id)).await?;
        let Status::AwaitingApproval {
            step_id,
            waiting_on,
            ..
        } = &progress.status
        else {
            continue;
        };
        let Some(step) = wf.steps.iter().find(|s| &s.id == step_id) else {
            continue;
        };
        let StepKind::Approve { require, .. } = &step.kind else {
            continue;
        };
        // The same turn computation that approves bills decides who
        // could still approve this step; flag only when the actor can
        // approve and is the last such person: an "all" step still waits
        // on them, or an "any" step has nobody else left.
        let uploaded_by: Vec<String> = uploaders
            .iter()
            .filter(|(b, _)| *b == bill.id)
            .map(|(_, u)| u.clone())
            .collect();
        let Some(turn) = payvy_domain::duties::turn(
            &payvy_domain::duties::Context {
                workflow: wf,
                status: &progress.status,
                amount_cents: bill.amount_cents,
                currency: &bill.currency,
                approvals: &a,
                entered_by: &bill.created_by,
                uploaded_by: &uploaded_by,
                people: &approver_people,
                rules,
                rule_approvals: &progress.rule_approvals,
            },
            actor,
            true,
        ) else {
            continue;
        };
        if !turn.can_approve {
            continue;
        }
        let last_eligible = match require {
            Require::All => waiting_on.iter().any(|w| w == actor),
            // turn's others for a named step is the step's names, without
            // checking they still hold Approve (in bills.rs it only
            // feeds a "who else" message). Here it decides a refusal, so
            // count only others who can still approve.
            Require::Any => !turn
                .others
                .iter()
                .any(|o| can_approve.get(o).copied().unwrap_or(false)),
        };
        if last_eligible {
            stranded.push(StrandedApproval {
                bill_id: bill.id,
                invoice_number: bill.invoice_number.clone(),
                step_id: step_id.clone(),
            });
        }
    }
    Ok(stranded)
}

pub(crate) async fn is_last_admin(
    tx: &mut store::Tx,
    org_id: uuid::Uuid,
    actor: &str,
) -> anyhow::Result<bool> {
    let admins = store::sign_in_admins(tx, org_id).await?;
    Ok(admins.len() == 1 && admins[0] == actor)
}

async fn protect_last_admin(cx: &mut Cx<'_>, actor: &str) -> Result<(), CommandError> {
    if is_last_admin(&mut cx.tx, cx.org, actor).await? {
        return Err(CommandError::Conflict(
            "this is the last admin who can sign in; give another person the Admin role first"
                .into(),
        ));
    }
    Ok(())
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetRoles {
    actor: String,
    roles: Vec<Role>,
}
pub async fn set_roles(cx: &mut Cx<'_>, input: SetRoles) -> Result<Value, CommandError> {
    let actor = input.actor.trim().to_lowercase();
    let roles = validate_roles(input.roles)?;
    let person = store::people(&mut cx.tx, cx.org)
        .await?
        .into_iter()
        .find(|p| p.actor == actor)
        .ok_or(CommandError::NotFound("person"))?;
    let mut before = store::actor_roles(&mut cx.tx, cx.org, &actor).await?;
    before.sort();
    if before == roles {
        return Err(CommandError::Conflict(
            "these roles are already assigned".into(),
        ));
    }
    if !roles.contains(&Role::Admin) {
        protect_last_admin(cx, &actor).await?;
    }
    if !payvy_domain::permissions::Permission::Approve.allows(&roles) {
        approver_strand_refusal(cx, &actor).await?;
    }
    store::set_actor_roles(&mut cx.tx, cx.org, &actor, &roles).await?;
    if roles.contains(&Role::Admin) && store::sign_in_admins(&mut cx.tx, cx.org).await?.len() > 1 {
        suite_db::clear_directory_notices_of_kind(&mut cx.tx, cx.org, "last_admin_removal_blocked")
            .await?;
    }
    if before.contains(&Role::Admin) && !roles.contains(&Role::Admin) {
        let revoked_conns = store::revoke_connections_approved_by(
            &mut cx.tx,
            cx.org,
            &actor,
            "system:approver_lost_admin",
            cx.now,
        )
        .await?;
        for conn_id in revoked_conns {
            cx.emit(
                "connection.revoked",
                conn_id,
                json!({ "connection_id": conn_id, "reason": "approver_lost_admin", "approver": actor }),
            )
            .await?;
        }
    }
    cx.emit(
        "person.roles_changed",
        person.id,
        json!({ "actor": actor, "from": before, "to": roles }),
    )
    .await?;
    let mut person = json!(person);
    person["roles"] = json!(roles);
    Ok(json!({ "person": person }))
}

#[cfg(test)]
mod tests {
    use super::valid_actor;

    #[test]
    fn actor_names() {
        assert!(valid_actor("robert"));
        assert!(valid_actor("r.oneill-2"));
        assert!(!valid_actor(""));
        assert!(!valid_actor("-robert"));
        assert!(!valid_actor("Robert"));
        assert!(!valid_actor("rob ert"));
    }
}
