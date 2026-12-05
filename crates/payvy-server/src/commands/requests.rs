//! Request workflows and requests (docs/requests.md).
//!
//! Who sees what: callers with company-wide access (any role but Vendor
//! owner, and agents) see every request except other people's drafts. A
//! Vendor owner alone sees only requests they asked for or own, those whose
//! workflow names them on a step, and those they approved. Anything else is
//! "not found", so ids can't be probed.
//!
//! Where a request stands among its steps is derived every time by
//! `requests::evaluate` over its answers and the approvals on its current
//! revision; nothing here stores it.

use base64::Engine;
use payvy_domain::documents as rules;
use payvy_domain::permissions::{Permission, Role};
use payvy_domain::requests::{
    self as rq, Answers, Attached, CompleteMode, Core, DocKind, Lifecycle, Outcome,
    RequestWorkflowDef,
};
use payvy_store::requests::{self as st, NewRequest, NewVendorDocument, NewWorkflow};
use payvy_store::{self as store, ActorKind};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::{CommandError, Cx, parse, text, workflows};

// ── Who is asking ───────────────────────────────────────────────────────────

/// Agents and every role but Vendor owner read the whole company.
pub(crate) fn company_wide(cx: &Cx<'_>) -> bool {
    cx.actor.kind == ActorKind::Agent || Permission::Read.allows(&cx.roles)
}

fn is_admin(cx: &Cx<'_>) -> bool {
    cx.actor.kind == ActorKind::Person && cx.roles.contains(&Role::Admin)
}

fn is_person(cx: &Cx<'_>) -> bool {
    cx.actor.kind == ActorKind::Person
}

fn me<'c>(cx: &'c Cx<'_>) -> &'c str {
    &cx.actor.name
}

// ── Loading ─────────────────────────────────────────────────────────────────

struct Loaded {
    req: st::Request,
    workflow: st::RequestWorkflow,
    def: RequestWorkflowDef,
    outcome: Outcome,
    lifecycle: Lifecycle,
    core: Core,
    answers: Answers,
}

impl Loaded {
    fn requesters(&self) -> Vec<String> {
        let mut out = vec![self.req.requested_by.clone()];
        if self.req.owner_actor != self.req.requested_by {
            out.push(self.req.owner_actor.clone());
        }
        out
    }
    fn is_party(&self, who: &str) -> bool {
        self.req.requested_by == who || self.req.owner_actor == who
    }
}

fn definition(w: &st::RequestWorkflow) -> Result<RequestWorkflowDef, CommandError> {
    serde_json::from_value(w.definition.clone()).map_err(|e| {
        anyhow::anyhow!(
            "request workflow {} has an unreadable definition: {e}",
            w.id
        )
        .into()
    })
}

fn outcome_of(s: &str) -> Result<Outcome, CommandError> {
    Outcome::parse(s).ok_or_else(|| anyhow::anyhow!("unknown request outcome {s}").into())
}

async fn load(cx: &mut Cx<'_>, id: Uuid, lock: bool) -> Result<Loaded, CommandError> {
    let req = if lock {
        st::lock_request(&mut cx.tx, id).await?
    } else {
        st::get_request(&mut cx.tx, id).await?
    }
    .ok_or(CommandError::NotFound("request"))?;
    let workflow = st::get_workflow(&mut cx.tx, req.workflow_id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("request {id} has no workflow"))?;
    let def = definition(&workflow)?;
    let loaded = Loaded {
        outcome: outcome_of(&req.outcome)?,
        lifecycle: Lifecycle::parse(&req.lifecycle)
            .ok_or_else(|| anyhow::anyhow!("unknown lifecycle {}", req.lifecycle))?,
        core: serde_json::from_value(req.core.clone())
            .map_err(|e| anyhow::anyhow!("request {id} core: {e}"))?,
        answers: req.answers.as_object().cloned().unwrap_or_default(),
        def,
        workflow,
        req,
    };
    if !can_see(cx, &loaded).await? {
        return Err(CommandError::NotFound("request"));
    }
    Ok(loaded)
}

async fn can_see(cx: &mut Cx<'_>, l: &Loaded) -> Result<bool, CommandError> {
    let who = me(cx).to_owned();
    if l.is_party(&who) {
        return Ok(true);
    }
    if l.lifecycle == Lifecycle::Draft {
        // A draft is its author's and owner's until submitted, Admins
        // included. Agents prepare drafts for people, so an agent sees the
        // drafts it started.
        return Ok(cx.actor.kind == ActorKind::Agent && l.req.requested_by == who);
    }
    if company_wide(cx) {
        return Ok(true);
    }
    // Named on a step that applies to this request. A step skipped by its
    // amount or condition doesn't open the request to whoever it names.
    if l.def
        .steps
        .iter()
        .any(|s| s.approvers.contains(&who) && s.skip_reason(&l.core, &l.answers).is_none())
    {
        return Ok(true);
    }
    Ok(st::approvals(&mut cx.tx, l.req.id)
        .await?
        .iter()
        .any(|a| a.actor == who))
}

fn current_approvals(all: &[st::RequestApproval], revision: i32) -> Vec<rq::RequestApproval> {
    all.iter()
        .filter(|a| a.revision == revision)
        .map(|a| rq::RequestApproval {
            step_id: a.step_id.clone(),
            actor: a.actor.clone(),
            at: a.approved_at,
        })
        .collect()
}

fn attached(docs: &[st::VendorDocument]) -> Vec<Attached> {
    docs.iter()
        .filter_map(|d| {
            Some(Attached {
                field_id: d.field_id.clone(),
                kind: DocKind::parse(&d.kind)?,
            })
        })
        .collect()
}

/// Who may act on a step that names nobody: Admins and Payment releasers.
async fn open_pool(cx: &mut Cx<'_>) -> Result<Vec<String>, CommandError> {
    Ok(st::people_with_roles(&mut cx.tx, cx.org, &["admin", "payment_releaser"]).await?)
}

/// Why `cx` may not complete this request now, or None if they may: a
/// person who can pay, on a submitted request with every step approved and
/// what completion needs. Whoever asked for or owns it completes it only
/// when nobody else in the company can (an Admin alone with Vendor owners).
async fn completion_refusal(
    cx: &mut Cx<'_>,
    l: &Loaded,
    progress: &rq::Progress,
    docs: &[st::VendorDocument],
) -> Result<Option<String>, CommandError> {
    if l.lifecycle != Lifecycle::Submitted {
        return Ok(Some(format!(
            "this request is {}, not waiting to be completed",
            l.lifecycle.as_str()
        )));
    }
    if !progress.approved {
        let label = progress
            .active_step
            .as_ref()
            .and_then(|id| l.def.step(id))
            .map_or("a step", |s| s.label.as_str());
        return Ok(Some(format!("this request is still waiting on {label}")));
    }
    if let Some(why) = not_a_completer(cx, l).await? {
        return Ok(Some(why));
    }
    Ok(rq::completion_problem(&l.def, l.outcome, &attached(docs)).map(str::to_owned))
}

/// Why `cx` isn't someone who completes this request, whatever its state:
/// a person who can pay, and not whoever asked for or owns it unless
/// nobody else in the company can (an Admin alone with Vendor owners).
async fn not_a_completer(cx: &mut Cx<'_>, l: &Loaded) -> Result<Option<String>, CommandError> {
    if !is_person(cx) || !Permission::Pay.allows(&cx.roles) {
        return Ok(Some(
            "an Admin or Payment releaser completes a request".into(),
        ));
    }
    if l.is_party(me(cx)) {
        let requesters = l.requesters();
        if open_pool(cx).await?.iter().any(|p| !requesters.contains(p)) {
            return Ok(Some(
                "you asked for or own this request, so someone else completes it".into(),
            ));
        }
    }
    Ok(None)
}

async fn turn_for(
    cx: &mut Cx<'_>,
    l: &Loaded,
    approvals: &[rq::RequestApproval],
) -> Result<Option<rq::Turn>, CommandError> {
    if l.lifecycle != Lifecycle::Submitted {
        return Ok(None);
    }
    let pool = open_pool(cx).await?;
    let requesters = l.requesters();
    let who = me(cx).to_owned();
    let person = is_person(cx);
    Ok(rq::turn(
        &rq::Context {
            def: &l.def,
            core: &l.core,
            answers: &l.answers,
            approvals,
            requesters: &requesters,
            open_pool: &pool,
        },
        &who,
        person,
    ))
}

// ── Inputs ──────────────────────────────────────────────────────────────────

/// Applies a partial object: keys present replace, null removes.
fn merge(
    into: &mut serde_json::Map<String, Value>,
    patch: Option<Value>,
) -> Result<(), CommandError> {
    let Some(patch) = patch else {
        return Ok(());
    };
    let Value::Object(patch) = patch else {
        return Err(CommandError::Invalid("expected an object".into()));
    };
    for (k, v) in patch {
        if v.is_null() {
            into.remove(&k);
        } else {
            into.insert(k, v);
        }
    }
    Ok(())
}

fn core_from(map: serde_json::Map<String, Value>) -> Result<Core, CommandError> {
    serde_json::from_value(Value::Object(map)).map_err(|e| {
        CommandError::Invalid(format!(
            "core: {e}. A request never takes bank routing or account details; the vendor gives those through the payee invite."
        ))
    })
}

fn problems_error(problems: &[rq::Problem]) -> CommandError {
    CommandError::Invalid(
        problems
            .iter()
            .map(|p| format!("{}: {}", p.field, p.message))
            .collect::<Vec<_>>()
            .join("; "),
    )
}

/// Checks who the owner is, which vendor an existing-vendor request is
/// about (one the caller may see), and every answer's shape.
async fn settle(
    cx: &mut Cx<'_>,
    def: &RequestWorkflowDef,
    outcome: Outcome,
    core: &mut Core,
    answers: &Answers,
) -> Result<(String, Option<Uuid>), CommandError> {
    let people = st::people_names(&mut cx.tx, cx.org).await?;
    let owner = match text(core.owner_actor.clone()) {
        Some(o) => o,
        None if is_person(cx) => me(cx).to_owned(),
        None => {
            return Err(CommandError::Invalid(
                "core.owner_actor: name the person who owns this request".into(),
            ));
        }
    };
    if !people.iter().any(|(a, _)| *a == owner) {
        return Err(CommandError::Invalid(format!(
            "core.owner_actor: {owner} isn't a person in this company"
        )));
    }
    core.owner_actor = Some(owner.clone());
    for f in def.fields() {
        if let rq::FieldKind::Person = f.kind
            && let Some(p) = answers.get(&f.id).and_then(Value::as_str)
            && !p.is_empty()
            && !people.iter().any(|(a, _)| a == p)
        {
            return Err(CommandError::Invalid(format!(
                "{}: {p} isn't a person in this company",
                f.id
            )));
        }
    }
    let vendor_id = match (outcome, core.vendor_id) {
        (Outcome::ExistingVendor, Some(id)) => {
            visible_vendor(cx, id).await?;
            Some(id)
        }
        (Outcome::ExistingVendor, None) => None,
        (Outcome::NewVendor, Some(_)) => {
            return Err(CommandError::Invalid(
                "core.vendor_id: a new-vendor request doesn't pick a vendor".into(),
            ));
        }
        (Outcome::NewVendor, None) => None,
    };
    let problems = rq::check_answers(def, core, answers);
    if !problems.is_empty() {
        return Err(problems_error(&problems));
    }
    Ok((owner, vendor_id))
}

/// A vendor the caller may see: any, with company-wide access; else only
/// the vendors they own. Others are "not found".
pub(crate) async fn visible_vendor(
    cx: &mut Cx<'_>,
    id: Uuid,
) -> Result<store::Vendor, CommandError> {
    let v = store::get_vendor(&mut cx.tx, id)
        .await?
        .ok_or(CommandError::NotFound("vendor"))?;
    if company_wide(cx) || v.owner_actor.as_deref() == Some(me(cx)) {
        Ok(v)
    } else {
        Err(CommandError::NotFound("vendor"))
    }
}

// ── Views ───────────────────────────────────────────────────────────────────

pub(crate) fn workflow_view(w: &st::RequestWorkflow) -> Value {
    json!({
        "id": w.id, "family_id": w.family_id, "version": w.version, "status": w.status,
        "name": w.name, "description": w.description, "outcome": w.outcome,
        "definition": w.definition, "created_by": w.created_by, "created_at": w.created_at,
    })
}

async fn view(cx: &mut Cx<'_>, l: &Loaded) -> Result<Value, CommandError> {
    let all = st::approvals(&mut cx.tx, l.req.id).await?;
    let approvals = current_approvals(&all, l.req.revision);
    let progress = rq::evaluate(&l.def, &l.core, &l.answers, &approvals);
    let docs = st::request_documents(&mut cx.tx, l.req.id).await?;
    let turn = turn_for(cx, l, &approvals).await?;
    let shown: Vec<&str> = {
        let mut v: Vec<&str> = rq::visible_fields(&l.def, &l.core, &l.answers)
            .into_iter()
            .collect();
        v.sort();
        v
    };
    let problems = if l.lifecycle.editable() {
        rq::check_submission(&l.def, l.outcome, &l.core, &l.answers, &attached(&docs))
    } else {
        vec![]
    };
    let completion = (l.lifecycle == Lifecycle::Submitted && progress.approved)
        .then(|| rq::completion_problem(&l.def, l.outcome, &attached(&docs)));
    let vendor = match l.req.vendor_id {
        Some(id) => store::get_vendor(&mut cx.tx, id)
            .await?
            .map(|v| json!({ "id": v.id, "name": v.name, "owner_actor": v.owner_actor })),
        None => None,
    };
    let duplicates = if l.outcome == Outcome::NewVendor && !l.lifecycle.closed() {
        duplicates(cx, &l.core).await?
    } else {
        vec![]
    };
    let who = me(cx).to_owned();
    let can_edit = l.lifecycle.editable() && l.is_party(&who);
    let can_complete =
        completion == Some(None) && completion_refusal(cx, l, &progress, &docs).await?.is_none();
    // Whether "have the owner approve its bills" can work: only for
    // someone who completes it, about an owner who can approve bills.
    let owner_can_approve_bills = can_complete
        && Permission::Approve
            .allows(&store::actor_roles(&mut cx.tx, cx.org, &l.req.owner_actor).await?);
    let can_send_back = review_refusal(cx, l, turn.as_ref(), false).await?.is_none();
    let can_decline = review_refusal(cx, l, turn.as_ref(), true).await?.is_none();
    Ok(json!({
        "request": l.req,
        "workflow": workflow_view(&l.workflow),
        "progress": progress,
        "turn": turn,
        "approvals": all,
        "documents": docs,
        "visible_fields": shown,
        "problems": problems,
        "vendor": vendor,
        "duplicates": duplicates,
        "can_edit": can_edit,
        "can_withdraw": !l.lifecycle.closed() && l.is_party(&who),
        "can_complete": can_complete,
        "can_send_back": can_send_back,
        "owner_can_approve_bills": owner_can_approve_bills,
        "can_decline": can_decline,
        "completion_blocked": completion.flatten(),
    }))
}

/// Vendors a new-vendor request may duplicate. A Vendor owner is checked
/// only against their own vendors; company-wide callers against all.
async fn duplicates(cx: &mut Cx<'_>, core: &Core) -> Result<Vec<Value>, CommandError> {
    let owner = (!company_wide(cx)).then(|| me(cx).to_owned());
    let keys = st::vendor_keys(&mut cx.tx, owner.as_deref()).await?;
    Ok(keys
        .iter()
        .filter_map(|k| {
            let reasons = rq::duplicate_reasons(
                core,
                &rq::KnownVendor {
                    name: &k.name,
                    email: k.email.as_deref(),
                    account_numbers: &k.account_numbers,
                },
            );
            (!reasons.is_empty()).then(|| {
                json!({ "vendor_id": k.id, "name": k.name, "email": k.email,
                        "owner_actor": k.owner_actor, "matched": reasons })
            })
        })
        .collect())
}

// ── Request workflows ───────────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ListWorkflows {
    #[serde(default)]
    include_archived: bool,
}

pub async fn list_workflows(cx: &mut Cx<'_>, input: ListWorkflows) -> Result<Value, CommandError> {
    let archived = input.include_archived && is_admin(cx);
    let rows = st::list_workflows(&mut cx.tx, archived).await?;
    // Open proposals go only to callers who could propose or accept
    // them (Admin people and company-wide agents), never to a
    // VendorOwner-only caller.
    let mut proposals = Vec::new();
    if cx.can("request_workflow.accept") || cx.can("request_workflow.propose") {
        for p in st::open_proposals(&mut cx.tx).await? {
            let current = match p.family_id {
                Some(family) => st::active_workflow(&mut cx.tx, family).await?,
                None => None,
            };
            proposals.push(json!({
                "proposal": proposal_view(&p),
                "current": current.map(|w| workflow_view(&w)),
            }));
        }
    }
    Ok(
        json!({ "workflows": rows.iter().map(workflow_view).collect::<Vec<_>>(),
               "proposals": proposals }),
    )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GetWorkflow {
    workflow_id: Option<Uuid>,
    template: Option<String>,
}

pub async fn get_workflow(cx: &mut Cx<'_>, input: GetWorkflow) -> Result<Value, CommandError> {
    match (input.workflow_id, input.template.as_deref()) {
        (None, Some("new_vendor")) => {
            return Ok(json!({
                "template": {
                    "name": "New vendor", "outcome": "new_vendor",
                    "description": "Ask for a new vendor: who they are, what you'll spend, and their W-9.",
                    "definition": rq::new_vendor_template(),
                }
            }));
        }
        (Some(_), None) => {}
        _ => {
            return Err(CommandError::Invalid(
                "give workflow_id, or template: \"new_vendor\"".into(),
            ));
        }
    }
    let id = input.workflow_id.expect("checked above");
    let admin = is_admin(cx);
    let w = match st::active_workflow(&mut cx.tx, id).await? {
        Some(w) => w,
        None if admin => {
            let family = st::get_workflow(&mut cx.tx, id)
                .await?
                .map_or(id, |w| w.family_id);
            st::latest_workflow(&mut cx.tx, family)
                .await?
                .ok_or(CommandError::NotFound("request workflow"))?
        }
        None => return Err(CommandError::NotFound("request workflow")),
    };
    let versions = if admin {
        st::workflow_versions(&mut cx.tx, w.family_id)
            .await?
            .iter()
            .map(|v| json!({ "id": v.id, "version": v.version, "status": v.status, "name": v.name, "created_by": v.created_by, "created_at": v.created_at }))
            .collect()
    } else {
        vec![]
    };
    let proposals = if is_admin(cx) || cx.actor.kind == ActorKind::Agent {
        st::proposals_for_family(&mut cx.tx, w.family_id)
            .await?
            .iter()
            .map(proposal_view)
            .collect::<Vec<_>>()
    } else {
        vec![]
    };
    Ok(json!({ "workflow": workflow_view(&w), "versions": versions, "proposals": proposals }))
}

/// The checks every way of making a workflow live (or proposing one)
/// shares: the definition validates for its outcome, and every named
/// step approver is a person in this company.
async fn validate_workflow(
    cx: &mut Cx<'_>,
    raw_name: &str,
    raw_description: &str,
    outcome: Outcome,
    definition: &Value,
) -> Result<(String, String, RequestWorkflowDef, Value), CommandError> {
    let name = text(Some(raw_name.to_owned()))
        .filter(|n| n.chars().count() <= 120)
        .ok_or_else(|| CommandError::Invalid("name is 1-120 characters".into()))?;
    let description = raw_description.trim().to_owned();
    if description.chars().count() > 2000 {
        return Err(CommandError::Invalid(
            "description is at most 2,000 characters".into(),
        ));
    }
    let def: RequestWorkflowDef = serde_json::from_value(definition.clone())
        .map_err(|e| CommandError::Invalid(format!("definition: {e}")))?;
    def.validate(outcome)
        .map_err(|e| CommandError::Invalid(e.to_string()))?;
    let people = st::people_names(&mut cx.tx, cx.org).await?;
    let missing: Vec<&str> = def
        .named_people()
        .into_iter()
        .filter(|n| !people.iter().any(|(a, _)| a == n))
        .collect();
    if !missing.is_empty() {
        return Err(CommandError::Invalid(format!(
            "{} isn't a person in this company; add them first",
            missing.join(", ")
        )));
    }
    let stored = serde_json::to_value(&def).map_err(anyhow::Error::from)?;
    Ok((name, description, def, stored))
}

/// Creates the next version of a family (or v1 of a new one), retiring
/// the active version. The save transaction shared by
/// `request_workflow.save` and accepting a proposal.
#[allow(clippy::too_many_arguments)]
async fn create_workflow_version(
    cx: &mut Cx<'_>,
    family_id: Option<Uuid>,
    name: &str,
    description: &str,
    outcome: Outcome,
    stored: &Value,
) -> Result<st::RequestWorkflow, CommandError> {
    let (family_id, version, before) = match family_id {
        None => (Uuid::new_v4(), 1, None),
        Some(family) => {
            st::lock_family(&mut cx.tx, family).await?;
            let latest = st::latest_workflow(&mut cx.tx, family)
                .await?
                .ok_or(CommandError::NotFound("request workflow"))?;
            if latest.family_id != family {
                return Err(CommandError::NotFound("request workflow"));
            }
            if latest.outcome != outcome.as_str() {
                return Err(CommandError::Conflict(format!(
                    "this workflow's outcome is {}; start a new workflow for a different outcome",
                    latest.outcome
                )));
            }
            if latest.status == "active"
                && latest.name == name
                && latest.description == description
                && latest.definition == *stored
            {
                return Err(CommandError::Conflict(
                    "nothing changed: that is already the active version".into(),
                ));
            }
            st::retire_active_workflow(&mut cx.tx, family, "superseded").await?;
            (family, latest.version + 1, Some(latest.version))
        }
    };
    let w = st::insert_workflow(
        &mut cx.tx,
        cx.org,
        NewWorkflow {
            family_id,
            version,
            name,
            description,
            outcome: outcome.as_str(),
            definition: stored,
            created_by: &cx.actor.name,
            now: cx.now,
        },
    )
    .await?;
    cx.emit(
        "request_workflow.saved",
        w.id,
        json!({ "workflow_id": w.id, "family_id": w.family_id, "version": w.version,
                "previous_version": before, "name": w.name, "outcome": w.outcome }),
    )
    .await?;
    Ok(w)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SaveWorkflow {
    family_id: Option<Uuid>,
    name: String,
    #[serde(default)]
    description: String,
    outcome: Outcome,
    definition: Value,
}

pub async fn save_workflow(cx: &mut Cx<'_>, input: SaveWorkflow) -> Result<Value, CommandError> {
    let (name, description, _def, stored) = validate_workflow(
        cx,
        &input.name,
        &input.description,
        input.outcome,
        &input.definition,
    )
    .await?;
    let w = create_workflow_version(
        cx,
        input.family_id,
        &name,
        &description,
        input.outcome,
        &stored,
    )
    .await?;
    Ok(json!({ "workflow": workflow_view(&w) }))
}

pub(crate) fn proposal_view(p: &st::RequestWorkflowProposal) -> Value {
    json!({
        "id": p.id, "family_id": p.family_id, "status": p.status, "name": p.name,
        "description": p.description, "outcome": p.outcome, "definition": p.definition,
        "reason": p.reason, "proposed_by": p.proposed_by, "proposed_at": p.proposed_at,
        "decided_by": p.decided_by, "decided_at": p.decided_at,
        "decline_reason": p.decline_reason, "created_workflow_id": p.created_workflow_id,
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProposeWorkflow {
    family_id: Option<Uuid>,
    name: String,
    #[serde(default)]
    description: String,
    outcome: Outcome,
    definition: Value,
    reason: Option<String>,
}

/// Draft a request workflow for an Admin to accept or decline. Agents
/// with prepare scope and Admin people may propose; nothing becomes
/// active until an Admin accepts with `request_workflow.accept`.
pub async fn propose_workflow(
    cx: &mut Cx<'_>,
    input: ProposeWorkflow,
) -> Result<Value, CommandError> {
    let (name, description, _def, stored) = validate_workflow(
        cx,
        &input.name,
        &input.description,
        input.outcome,
        &input.definition,
    )
    .await?;
    let mut base_workflow_id = None;
    if let Some(family) = input.family_id {
        let latest = st::latest_workflow(&mut cx.tx, family)
            .await?
            .ok_or(CommandError::NotFound("request workflow"))?;
        if latest.family_id != family {
            return Err(CommandError::NotFound("request workflow"));
        }
        if latest.outcome != input.outcome.as_str() {
            return Err(CommandError::Conflict(format!(
                "this workflow's outcome is {}; start a new workflow for a different outcome",
                latest.outcome
            )));
        }
        if latest.status == "active"
            && latest.name == name
            && latest.description == description
            && latest.definition == stored
        {
            return Err(CommandError::Conflict(
                "nothing changed: that is already the active version".into(),
            ));
        }
        base_workflow_id = Some(latest.id);
    }
    let reason = text(input.reason);
    let proposal = st::insert_proposal(
        &mut cx.tx,
        cx.org,
        st::NewProposal {
            family_id: input.family_id,
            base_workflow_id,
            name: &name,
            description: &description,
            outcome: input.outcome.as_str(),
            definition: &stored,
            reason: reason.as_deref(),
            proposed_by: &cx.actor.name,
            now: cx.now,
        },
    )
    .await?;
    cx.emit(
        "request_workflow.proposed",
        proposal.id,
        json!({ "proposal_id": proposal.id, "family_id": proposal.family_id,
                "name": proposal.name, "outcome": proposal.outcome,
                "proposed_by": proposal.proposed_by, "reason": proposal.reason }),
    )
    .await?;
    Ok(json!({ "proposal": proposal_view(&proposal),
        "next": "An Admin accepts it with request_workflow.accept, or declines it with request_workflow.decline." }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AcceptWorkflow {
    proposal_id: Uuid,
}

/// Accept a proposal: re-validate it (people may have been removed
/// since it was proposed), then create the workflow version exactly as
/// proposed and mark the proposal accepted. Admin, person-only.
pub async fn accept_workflow(
    cx: &mut Cx<'_>,
    input: AcceptWorkflow,
) -> Result<Value, CommandError> {
    let proposal = st::lock_proposal(&mut cx.tx, input.proposal_id)
        .await?
        .ok_or(CommandError::NotFound("request workflow proposal"))?;
    if proposal.status != "proposed" {
        return Err(CommandError::Conflict(format!(
            "this proposal has already been {}",
            proposal.status
        )));
    }
    // A proposal replaces the whole definition. If the workflow was
    // saved, archived or replaced after it was drafted, accepting it
    // would silently undo that change, so it is refused.
    if let Some(family) = proposal.family_id {
        st::lock_family(&mut cx.tx, family).await?;
        let latest = st::latest_workflow(&mut cx.tx, family)
            .await?
            .ok_or(CommandError::NotFound("request workflow"))?;
        if proposal.base_workflow_id != Some(latest.id) {
            return Err(CommandError::Conflict(
                "this workflow has changed since the proposal was made; decline it and ask for a new one".into(),
            ));
        }
    }
    let outcome = outcome_of(&proposal.outcome)?;
    let (name, description, _def, stored) = validate_workflow(
        cx,
        &proposal.name,
        &proposal.description,
        outcome,
        &proposal.definition,
    )
    .await?;
    let w = create_workflow_version(
        cx,
        proposal.family_id,
        &name,
        &description,
        outcome,
        &stored,
    )
    .await?;
    let decided = st::decide_proposal(
        &mut cx.tx,
        proposal.id,
        "accepted",
        &cx.actor.name,
        cx.now,
        None,
        Some(w.id),
    )
    .await?
    .ok_or(CommandError::NotFound("request workflow proposal"))?;
    cx.emit(
        "request_workflow.accepted",
        proposal.id,
        json!({ "proposal_id": proposal.id, "workflow_id": w.id,
                "family_id": w.family_id, "version": w.version,
                "decided_by": cx.actor.name }),
    )
    .await?;
    Ok(json!({ "proposal": proposal_view(&decided), "workflow": workflow_view(&w) }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeclineWorkflow {
    proposal_id: Uuid,
    reason: Option<String>,
}

/// Decline a proposal. Admin, person-only.
pub async fn decline_workflow(
    cx: &mut Cx<'_>,
    input: DeclineWorkflow,
) -> Result<Value, CommandError> {
    let proposal = st::lock_proposal(&mut cx.tx, input.proposal_id)
        .await?
        .ok_or(CommandError::NotFound("request workflow proposal"))?;
    if proposal.status != "proposed" {
        return Err(CommandError::Conflict(format!(
            "this proposal has already been {}",
            proposal.status
        )));
    }
    let reason = text(input.reason);
    let decided = st::decide_proposal(
        &mut cx.tx,
        proposal.id,
        "declined",
        &cx.actor.name,
        cx.now,
        reason.as_deref(),
        None,
    )
    .await?
    .ok_or(CommandError::NotFound("request workflow proposal"))?;
    cx.emit(
        "request_workflow.declined",
        proposal.id,
        json!({ "proposal_id": proposal.id, "family_id": proposal.family_id,
                "decided_by": cx.actor.name, "reason": reason }),
    )
    .await?;
    Ok(json!({ "proposal": proposal_view(&decided) }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArchiveWorkflow {
    workflow_id: Uuid,
}

pub async fn archive_workflow(
    cx: &mut Cx<'_>,
    input: ArchiveWorkflow,
) -> Result<Value, CommandError> {
    let family = st::get_workflow(&mut cx.tx, input.workflow_id)
        .await?
        .map_or(input.workflow_id, |w| w.family_id);
    st::lock_family(&mut cx.tx, family).await?;
    let Some(w) = st::retire_active_workflow(&mut cx.tx, family, "archived").await? else {
        return match st::latest_workflow(&mut cx.tx, family).await? {
            Some(_) => Err(CommandError::Conflict(
                "this workflow is already archived".into(),
            )),
            None => Err(CommandError::NotFound("request workflow")),
        };
    };
    cx.emit(
        "request_workflow.archived",
        w.id,
        json!({ "workflow_id": w.id, "family_id": w.family_id, "version": w.version, "name": w.name }),
    )
    .await?;
    let mut archived = w;
    archived.status = "archived".into();
    Ok(json!({ "workflow": workflow_view(&archived) }))
}

// ── People ──────────────────────────────────────────────────────────────────

pub async fn people(cx: &mut Cx<'_>) -> Result<Value, CommandError> {
    let people: Vec<Value> = st::people_names(&mut cx.tx, cx.org)
        .await?
        .into_iter()
        .map(|(actor, name)| json!({ "actor": actor, "name": name }))
        .collect();
    Ok(json!({ "people": people }))
}

// ── Requests ────────────────────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Create {
    workflow_id: Uuid,
    core: Option<Value>,
    answers: Option<Value>,
    #[serde(default)]
    submit: bool,
}

pub async fn create(cx: &mut Cx<'_>, input: Create) -> Result<Value, CommandError> {
    if input.submit && !is_person(cx) {
        return Err(CommandError::PersonOnly("request.submit"));
    }
    let w = st::active_workflow(&mut cx.tx, input.workflow_id)
        .await?
        .ok_or_else(|| {
            CommandError::Conflict(
                "that request workflow isn't active (it was archived, or doesn't exist)".into(),
            )
        })?;
    let def = definition(&w)?;
    let outcome = outcome_of(&w.outcome)?;
    let mut core_map = serde_json::Map::new();
    merge(&mut core_map, input.core)?;
    let mut core = core_from(core_map)?;
    let mut answers = Answers::new();
    merge(&mut answers, input.answers)?;
    let (owner, vendor_id) = settle(cx, &def, outcome, &mut core, &answers).await?;
    let core_json = serde_json::to_value(&core).map_err(anyhow::Error::from)?;
    let answers_json = Value::Object(answers);
    let req = st::insert_request(
        &mut cx.tx,
        cx.org,
        NewRequest {
            workflow_id: w.id,
            outcome: outcome.as_str(),
            requested_by: &cx.actor.name,
            owner_actor: &owner,
            vendor_id,
            core: &core_json,
            answers: &answers_json,
            now: cx.now,
        },
    )
    .await?;
    cx.emit(
        "request.created",
        req.id,
        json!({ "request_id": req.id, "workflow_id": w.id, "workflow": w.name,
                "version": w.version, "outcome": req.outcome, "owner_actor": owner }),
    )
    .await?;
    if input.submit {
        return submit(cx, RequestOnly { request_id: req.id }).await;
    }
    let l = load(cx, req.id, true).await?;
    view(cx, &l).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Update {
    request_id: Uuid,
    core: Option<Value>,
    answers: Option<Value>,
}

fn editable(cx: &Cx<'_>, l: &Loaded) -> Result<(), CommandError> {
    if !l.is_party(me(cx)) {
        return Err(CommandError::Forbidden(
            "only whoever asked for or owns a request changes it".into(),
        ));
    }
    if !l.lifecycle.editable() {
        return Err(CommandError::Conflict(format!(
            "this request is {}; only a draft or a request sent back can change",
            l.lifecycle.as_str()
        )));
    }
    Ok(())
}

pub async fn update(cx: &mut Cx<'_>, input: Update) -> Result<Value, CommandError> {
    let l = load(cx, input.request_id, true).await?;
    editable(cx, &l)?;
    if input.core.is_none() && input.answers.is_none() {
        return Err(CommandError::Invalid("nothing to change".into()));
    }
    let mut core_map = l.req.core.as_object().cloned().unwrap_or_default();
    merge(&mut core_map, input.core)?;
    let mut core = core_from(core_map)?;
    let mut answers = l.answers.clone();
    merge(&mut answers, input.answers)?;
    let (owner, vendor_id) = settle(cx, &l.def, l.outcome, &mut core, &answers).await?;
    let core_json = serde_json::to_value(&core).map_err(anyhow::Error::from)?;
    let answers_json = Value::Object(answers);
    if core_json == l.req.core && answers_json == l.req.answers {
        return Err(CommandError::Conflict("nothing changed".into()));
    }
    st::update_answers(
        &mut cx.tx,
        l.req.id,
        &owner,
        vendor_id,
        &core_json,
        &answers_json,
        cx.now,
    )
    .await?;
    let changed: Vec<String> = changed_keys(&l.req.core, &core_json)
        .into_iter()
        .chain(changed_keys(&l.req.answers, &answers_json))
        .collect();
    cx.emit(
        "request.updated",
        l.req.id,
        json!({ "request_id": l.req.id, "changed": changed }),
    )
    .await?;
    let l = load(cx, l.req.id, false).await?;
    view(cx, &l).await
}

fn changed_keys(before: &Value, after: &Value) -> Vec<String> {
    let empty = serde_json::Map::new();
    let b = before.as_object().unwrap_or(&empty);
    let a = after.as_object().unwrap_or(&empty);
    let mut keys: Vec<String> = b
        .keys()
        .chain(a.keys())
        .filter(|k| b.get(*k) != a.get(*k))
        .cloned()
        .collect();
    keys.sort();
    keys.dedup();
    keys
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Upload {
    request_id: Uuid,
    filename: String,
    content_base64: String,
    kind: DocKind,
    field_id: Option<String>,
}

pub async fn upload_document(cx: &mut Cx<'_>, input: Upload) -> Result<Value, CommandError> {
    // Checked without a lock, then again under it after the object is
    // stored: no row lock is held across object storage.
    let l = load(cx, input.request_id, false).await?;
    editable(cx, &l)?;
    let field_id = text(input.field_id);
    if let Some(id) = &field_id {
        match l.def.field(id).map(|f| &f.kind) {
            Some(rq::FieldKind::File { doc_kind }) => {
                if !input.kind.fits(*doc_kind) {
                    return Err(CommandError::Invalid(format!(
                        "{id} takes a {} document",
                        doc_kind.as_str()
                    )));
                }
            }
            Some(_) => {
                return Err(CommandError::Invalid(format!("{id} isn't a file field")));
            }
            None => {
                return Err(CommandError::Invalid(format!(
                    "{id} isn't a field of this form"
                )));
            }
        }
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(input.content_base64.trim())
        .map_err(|e| CommandError::Invalid(format!("content_base64 isn't valid base64: {e}")))?;
    let kind = rules::check(&bytes).map_err(|e| CommandError::Invalid(e.to_string()))?;
    let filename = rules::clean_filename(&input.filename);
    let storage = cx.storage()?;
    let sha = hex::encode(Sha256::digest(&bytes));
    let key = rules::storage_key(&cx.org.to_string(), &sha, kind);
    let size_bytes = bytes.len() as i64;
    // The object is written before the row: a failed transaction leaves an
    // object nothing points at, and a retry writes the same key again.
    if !cx.preview {
        storage.put(&key, bytes, kind.content_type()).await?;
    }
    let l = load(cx, l.req.id, true).await?;
    editable(cx, &l)?;
    let doc = st::insert_vendor_document(
        &mut cx.tx,
        cx.org,
        NewVendorDocument {
            request_id: Some(l.req.id),
            vendor_id: None,
            field_id: field_id.as_deref(),
            kind: input.kind.as_str(),
            filename: &filename,
            content_type: kind.content_type(),
            size_bytes,
            sha256: &sha,
            storage_key: &key,
            uploaded_by: &cx.actor.name,
            now: cx.now,
        },
    )
    .await?;
    cx.emit(
        "request.document_attached",
        l.req.id,
        json!({ "request_id": l.req.id, "document_id": doc.id, "kind": doc.kind,
                "field_id": doc.field_id, "filename": doc.filename, "size_bytes": doc.size_bytes }),
    )
    .await?;
    let l = load(cx, l.req.id, false).await?;
    let mut out = view(cx, &l).await?;
    out["document"] = json!(doc);
    Ok(out)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RequestOnly {
    request_id: Uuid,
}

pub async fn submit(cx: &mut Cx<'_>, input: RequestOnly) -> Result<Value, CommandError> {
    let l = load(cx, input.request_id, true).await?;
    editable(cx, &l)?;
    if let Some(id) = l.core.vendor_id {
        visible_vendor(cx, id).await?;
    }
    if st::active_workflow(&mut cx.tx, l.workflow.id)
        .await?
        .is_none()
        && l.lifecycle == Lifecycle::Draft
    {
        return Err(CommandError::Conflict(
            "this request's workflow was archived; start a new request".into(),
        ));
    }
    let docs = st::request_documents(&mut cx.tx, l.req.id).await?;
    let problems = rq::check_submission(&l.def, l.outcome, &l.core, &l.answers, &attached(&docs));
    if !problems.is_empty() {
        return Err(problems_error(&problems));
    }
    let resubmit = l.lifecycle == Lifecycle::SentBack;
    let req = st::submit(&mut cx.tx, l.req.id, cx.now).await?;
    cx.emit(
        if resubmit {
            "request.resubmitted"
        } else {
            "request.submitted"
        },
        req.id,
        json!({ "request_id": req.id, "revision": req.revision }),
    )
    .await?;
    let l = load(cx, req.id, false).await?;
    view(cx, &l).await
}

pub async fn withdraw(cx: &mut Cx<'_>, input: RequestOnly) -> Result<Value, CommandError> {
    let l = load(cx, input.request_id, true).await?;
    if !l.is_party(me(cx)) {
        return Err(CommandError::Forbidden(
            "only whoever asked for or owns a request withdraws it".into(),
        ));
    }
    if l.lifecycle.closed() {
        return Err(CommandError::Conflict(format!(
            "this request is already {}",
            l.lifecycle.as_str()
        )));
    }
    let req = st::withdraw(&mut cx.tx, l.req.id, cx.now).await?;
    cx.emit(
        "request.withdrawn",
        req.id,
        json!({ "request_id": req.id, "was": l.lifecycle.as_str() }),
    )
    .await?;
    let l = load(cx, req.id, false).await?;
    view(cx, &l).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct List {
    lifecycle: Option<Lifecycle>,
    #[serde(default)]
    mine: bool,
    limit: Option<i64>,
}

pub async fn list(cx: &mut Cx<'_>, input: List) -> Result<Value, CommandError> {
    let limit = input.limit.unwrap_or(200).clamp(1, 500);
    let who = me(cx).to_owned();
    let rows = if company_wide(cx) && !input.mine {
        st::all_requests(&mut cx.tx, &who, limit).await?
    } else {
        st::requests_for(&mut cx.tx, &who, limit).await?
    };
    let mut out = Vec::new();
    for r in rows {
        if input.mine && r.requested_by != who && r.owner_actor != who {
            continue;
        }
        if input.lifecycle.is_some_and(|l| l.as_str() != r.lifecycle) {
            continue;
        }
        let l = match load(cx, r.id, false).await {
            Ok(l) => l,
            Err(CommandError::NotFound(_)) => continue,
            Err(e) => return Err(e),
        };
        out.push(summary(cx, &l).await?);
    }
    Ok(json!({ "requests": out }))
}

async fn summary(cx: &mut Cx<'_>, l: &Loaded) -> Result<Value, CommandError> {
    let all = st::approvals(&mut cx.tx, l.req.id).await?;
    let approvals = current_approvals(&all, l.req.revision);
    let progress = rq::evaluate(&l.def, &l.core, &l.answers, &approvals);
    let turn = turn_for(cx, l, &approvals).await?;
    let vendor_name = match (&l.core.vendor_name, l.req.vendor_id) {
        (_, Some(id)) => store::get_vendor(&mut cx.tx, id).await?.map(|v| v.name),
        (Some(n), None) => Some(n.clone()),
        (None, None) => None,
    };
    let active_label = progress
        .active_step
        .as_ref()
        .and_then(|id| l.def.step(id))
        .map(|s| s.label.clone());
    Ok(json!({
        "id": l.req.id,
        "workflow": { "id": l.workflow.id, "name": l.workflow.name, "version": l.workflow.version },
        "outcome": l.req.outcome,
        "lifecycle": l.req.lifecycle,
        "revision": l.req.revision,
        "requested_by": l.req.requested_by,
        "owner_actor": l.req.owner_actor,
        "vendor_id": l.req.vendor_id,
        "vendor_name": vendor_name,
        "purpose": l.core.purpose,
        "expected_amount_cents": l.core.expected_amount_cents,
        "active_step": progress.active_step,
        "active_step_label": active_label,
        "waiting_on": progress.waiting_on,
        "approved": progress.approved,
        "can_act": turn.as_ref().is_some_and(|t| t.can_act),
        "may_review": turn.as_ref().is_some_and(rq::Turn::may_review),
        "sent_back_note": l.req.sent_back_note,
        "created_at": l.req.created_at,
        "updated_at": l.req.updated_at,
        "submitted_at": l.req.submitted_at,
    }))
}

pub async fn get(cx: &mut Cx<'_>, input: RequestOnly) -> Result<Value, CommandError> {
    let l = load(cx, input.request_id, false).await?;
    view(cx, &l).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Approve {
    request_id: Uuid,
    step_id: String,
    note: Option<String>,
}

pub async fn approve(cx: &mut Cx<'_>, input: Approve) -> Result<Value, CommandError> {
    let l = load(cx, input.request_id, true).await?;
    if l.lifecycle != Lifecycle::Submitted {
        return Err(CommandError::Conflict(format!(
            "this request is {}, not waiting for approval",
            l.lifecycle.as_str()
        )));
    }
    let all = st::approvals(&mut cx.tx, l.req.id).await?;
    let approvals = current_approvals(&all, l.req.revision);
    let Some(turn) = turn_for(cx, &l, &approvals).await? else {
        return Err(CommandError::Conflict(
            "every step is approved; it is waiting to be completed".into(),
        ));
    };
    if turn.step_id != input.step_id {
        return Err(CommandError::Conflict(format!(
            "this request is on step {}, not {}",
            turn.step_id, input.step_id
        )));
    }
    if !turn.can_act {
        return Err(CommandError::Forbidden(
            turn.message
                .unwrap_or_else(|| "you can't approve this step".into()),
        ));
    }
    let note = text(input.note);
    if !st::insert_approval(
        &mut cx.tx,
        cx.org,
        l.req.id,
        l.req.revision,
        &turn.step_id,
        &cx.actor.name,
        note.as_deref(),
        cx.now,
    )
    .await?
    {
        return Err(CommandError::Conflict(
            "you already approved this step".into(),
        ));
    }
    cx.emit(
        "request.approved",
        l.req.id,
        json!({ "request_id": l.req.id, "step_id": turn.step_id, "revision": l.req.revision, "note": note }),
    )
    .await?;
    let all = st::approvals(&mut cx.tx, l.req.id).await?;
    let progress = rq::evaluate(
        &l.def,
        &l.core,
        &l.answers,
        &current_approvals(&all, l.req.revision),
    );
    if progress.approved && l.def.complete.mode == CompleteMode::Auto {
        let docs = st::request_documents(&mut cx.tx, l.req.id).await?;
        if rq::completion_problem(&l.def, l.outcome, &attached(&docs)).is_none() {
            run_outcome(cx, &l, Adjust::default()).await?;
        }
    }
    let l = load(cx, l.req.id, false).await?;
    view(cx, &l).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SendBack {
    request_id: Uuid,
    note: String,
}

/// Why `cx` may not send back (or, with `admin_too`, decline) this
/// submitted request now, or None if they may. On a step, its reviewers
/// may; an Admin may also decline at any step. With every step approved,
/// whoever may complete it may still send it back or decline it.
async fn review_refusal(
    cx: &mut Cx<'_>,
    l: &Loaded,
    turn: Option<&rq::Turn>,
    admin_too: bool,
) -> Result<Option<String>, CommandError> {
    if l.lifecycle != Lifecycle::Submitted {
        return Ok(Some(format!(
            "this request is {}, not waiting for review",
            l.lifecycle.as_str()
        )));
    }
    if admin_too && is_admin(cx) && !l.is_party(me(cx)) {
        return Ok(None);
    }
    Ok(match turn {
        Some(t) if t.may_review() => None,
        Some(t) => Some(
            t.message
                .clone()
                .unwrap_or_else(|| "you aren't reviewing this request".into()),
        ),
        // Every step approved: whoever completes it may still send it back
        // (to get a missing W-9, say) or decline it.
        None => not_a_completer(cx, l).await?,
    })
}

/// Refuses unless `cx` may send back (or decline) this request now.
async fn reviewing(cx: &mut Cx<'_>, l: &Loaded, admin_too: bool) -> Result<(), CommandError> {
    if l.lifecycle != Lifecycle::Submitted {
        return Err(CommandError::Conflict(format!(
            "this request is {}, not waiting for review",
            l.lifecycle.as_str()
        )));
    }
    let all = st::approvals(&mut cx.tx, l.req.id).await?;
    let approvals = current_approvals(&all, l.req.revision);
    let turn = turn_for(cx, l, &approvals).await?;
    match review_refusal(cx, l, turn.as_ref(), admin_too).await? {
        None => Ok(()),
        Some(why) => Err(CommandError::Forbidden(why)),
    }
}

pub async fn send_back(cx: &mut Cx<'_>, input: SendBack) -> Result<Value, CommandError> {
    let note = text(Some(input.note))
        .ok_or_else(|| CommandError::Invalid("say what needs to change".into()))?;
    let l = load(cx, input.request_id, true).await?;
    reviewing(cx, &l, false).await?;
    let req = st::send_back(&mut cx.tx, l.req.id, &cx.actor.name, &note, cx.now).await?;
    cx.emit(
        "request.sent_back",
        req.id,
        json!({ "request_id": req.id, "revision": req.revision, "note": note }),
    )
    .await?;
    let l = load(cx, req.id, false).await?;
    view(cx, &l).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Decline {
    request_id: Uuid,
    reason: String,
}

pub async fn decline(cx: &mut Cx<'_>, input: Decline) -> Result<Value, CommandError> {
    let reason =
        text(Some(input.reason)).ok_or_else(|| CommandError::Invalid("give a reason".into()))?;
    let l = load(cx, input.request_id, true).await?;
    reviewing(cx, &l, true).await?;
    let req = st::decline(&mut cx.tx, l.req.id, &cx.actor.name, &reason, cx.now).await?;
    cx.emit(
        "request.declined",
        req.id,
        json!({ "request_id": req.id, "revision": req.revision, "reason": reason }),
    )
    .await?;
    super::request_notifications::queue_closing(cx, req.id).await?;
    let l = load(cx, req.id, false).await?;
    view(cx, &l).await
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct Adjust {
    vendor_name: Option<String>,
    email: Option<String>,
    terms_days: Option<i32>,
    #[serde(default)]
    owner_approves_bills: bool,
}

pub async fn complete(cx: &mut Cx<'_>, input: Value) -> Result<Value, CommandError> {
    let request_id: Uuid = parse(&input["request_id"])?;
    let mut rest = input.clone();
    if let Some(o) = rest.as_object_mut() {
        o.remove("request_id");
    }
    let adjust: Adjust = parse(&rest)?;
    let l = load(cx, request_id, true).await?;
    let all = st::approvals(&mut cx.tx, l.req.id).await?;
    let progress = rq::evaluate(
        &l.def,
        &l.core,
        &l.answers,
        &current_approvals(&all, l.req.revision),
    );
    let docs = st::request_documents(&mut cx.tx, l.req.id).await?;
    if let Some(why) = not_a_completer(cx, &l).await? {
        return Err(CommandError::Forbidden(why));
    }
    if let Some(why) = completion_refusal(cx, &l, &progress, &docs).await? {
        return Err(CommandError::Conflict(why));
    }
    let vendor_id = run_outcome(cx, &l, adjust).await?;
    let l = load(cx, l.req.id, false).await?;
    let mut out = view(cx, &l).await?;
    if l.outcome == Outcome::NewVendor {
        out["next"] = json!({
            "vendor_id": vendor_id,
            "invite_payee": {
                "email": l.core.email,
                "method": l.core.preferred_method,
                "say": "Send the vendor a bank details invite (vendor.invite_payee), or link an existing bank recipient, on the vendor's Payment tab.",
            }
        });
    }
    Ok(out)
}

/// Runs a fully approved request's outcome in this transaction: creates the
/// vendor (new_vendor) or files the documents with it (existing_vendor), and
/// closes the request. The vendor's id.
async fn run_outcome(cx: &mut Cx<'_>, l: &Loaded, adjust: Adjust) -> Result<Uuid, CommandError> {
    let vendor_id = match l.outcome {
        Outcome::ExistingVendor => {
            let id = l.req.vendor_id.ok_or_else(|| {
                anyhow::anyhow!("submitted existing-vendor request without a vendor")
            })?;
            store::get_vendor(&mut cx.tx, id)
                .await?
                .ok_or(CommandError::NotFound("vendor"))?;
            id
        }
        Outcome::NewVendor => {
            let name = text(adjust.vendor_name.clone())
                .or_else(|| text(l.core.vendor_name.clone()))
                .ok_or_else(|| CommandError::Invalid("vendor_name can't be empty".into()))?;
            let email = text(adjust.email.clone()).or_else(|| text(l.core.email.clone()));
            if let Some(e) = &email
                && (!e.contains('@') || e.contains(char::is_whitespace))
            {
                return Err(CommandError::Invalid(format!("{e} isn't an email address")));
            }
            let terms = adjust.terms_days.or(l.core.terms_days);
            if terms.is_some_and(|d| !(0..=365).contains(&d)) {
                return Err(CommandError::Invalid("terms_days is 0 to 365".into()));
            }
            let v =
                store::insert_vendor(&mut cx.tx, cx.org, &name, email.as_deref(), terms).await?;
            store::set_vendor_owner(&mut cx.tx, v.id, Some(&l.req.owner_actor)).await?;
            cx.emit(
                "vendor.created",
                v.id,
                json!({ "vendor_id": v.id, "name": v.name, "owner_actor": l.req.owner_actor, "request_id": l.req.id }),
            )
            .await?;
            if let Some(acct) = text(l.core.account_number.clone()) {
                store::insert_vendor_account(&mut cx.tx, cx.org, v.id, &acct, None).await?;
                cx.emit(
                    "vendor.account_added",
                    v.id,
                    json!({ "vendor_id": v.id, "account_number": acct, "location": null }),
                )
                .await?;
            }
            if adjust.owner_approves_bills {
                owner_approves_bills(cx, v.id, &l.req.owner_actor).await?;
            }
            v.id
        }
    };
    let filed = st::file_request_documents(&mut cx.tx, l.req.id, vendor_id).await?;
    let req = st::complete(&mut cx.tx, l.req.id, vendor_id, &cx.actor.name, cx.now).await?;
    cx.emit(
        "request.completed",
        req.id,
        json!({ "request_id": req.id, "vendor_id": vendor_id, "outcome": req.outcome, "documents_filed": filed }),
    )
    .await?;
    super::request_notifications::queue_closing(cx, req.id).await?;
    Ok(vendor_id)
}

/// Gives a new vendor a bill workflow whose first step is its owner's
/// approval, followed by the company default's steps. Proposed and accepted
/// through the same path as any workflow, so it is on the record.
async fn owner_approves_bills(
    cx: &mut Cx<'_>,
    vendor_id: Uuid,
    owner: &str,
) -> Result<(), CommandError> {
    if !cx.can("workflow.accept") {
        return Err(CommandError::Forbidden(
            "giving the vendor its own bill workflow requires the Admin role".into(),
        ));
    }
    let owner_roles = store::actor_roles(&mut cx.tx, cx.org, owner).await?;
    if !Permission::Approve.allows(&owner_roles) {
        return Err(CommandError::Invalid(format!(
            "{owner} can't approve bills (they need the Approver or Admin role)"
        )));
    }
    let base = store::active_workflow(&mut cx.tx, None)
        .await?
        .map(|w| w.workflow)
        .unwrap_or_else(payvy_domain::workflow::Workflow::builtin_default);
    let mut id = "owner".to_owned();
    while base.steps.iter().any(|s| s.id == id) {
        id.push('_');
    }
    let mut steps = vec![json!({ "id": id, "type": "approve", "approvers": [owner] })];
    steps.extend(base.steps.iter().map(|s| json!(s)));
    let proposal = workflows::propose(
        cx,
        parse(&json!({
            "vendor_id": vendor_id,
            "workflow": { "steps": steps },
            "reason": format!("{owner} owns this vendor and approves its bills"),
        }))?,
    )
    .await?;
    let proposal_id = proposal["id"]
        .as_str()
        .or_else(|| proposal["proposal_id"].as_str())
        .ok_or_else(|| anyhow::anyhow!("workflow proposal returned no id"))?
        .to_owned();
    workflows::decide(cx, parse(&json!({ "proposal_id": proposal_id }))?, true).await?;
    Ok(())
}

// ── For other commands ──────────────────────────────────────────────────────

// ── Who workflow emails go to ───────────────────────────────────────────────

/// What a request's workflow email says, and who it goes to now.
pub(super) struct NoticeTargets {
    pub request: st::Request,
    pub workflow_name: String,
    pub outcome: Outcome,
    /// `approve`, `complete` or `sent_back` while open, `completed` or
    /// `declined` once closed that way; None when no notice applies.
    pub kind: Option<&'static str>,
    /// The active step for `approve`, otherwise empty.
    pub step_id: String,
    pub step_label: String,
    pub vendor: Option<String>,
    pub amount_cents: Option<i64>,
    pub recipients: Vec<store::Person>,
}

/// Who should hear about this request now, worked out from its current
/// revision, approvals and everyone's current roles: the same rules the
/// commands they'd use apply. Queueing and delivery both call it, so a
/// notice is sent only while it still holds. Only people still in the
/// company with a role, never agents.
pub(super) async fn notice_targets(
    cx: &mut Cx<'_>,
    request_id: Uuid,
    lock: bool,
) -> Result<NoticeTargets, CommandError> {
    let l = load(cx, request_id, lock).await?;
    let all = st::approvals(&mut cx.tx, l.req.id).await?;
    let approvals = current_approvals(&all, l.req.revision);
    let progress = rq::evaluate(&l.def, &l.core, &l.answers, &approvals);
    let docs = st::request_documents(&mut cx.tx, l.req.id).await?;
    let pool = open_pool(cx).await?;
    let requesters = l.requesters();
    let others_complete = pool.iter().any(|p| !requesters.contains(p));
    let kind = match l.lifecycle {
        Lifecycle::Submitted if !progress.approved => Some("approve"),
        Lifecycle::Submitted
            if rq::completion_problem(&l.def, l.outcome, &attached(&docs)).is_none() =>
        {
            Some("complete")
        }
        Lifecycle::SentBack => Some("sent_back"),
        Lifecycle::Completed => Some("completed"),
        Lifecycle::Declined => Some("declined"),
        _ => None,
    };
    let step = match kind {
        Some("approve") => progress
            .active_step
            .as_deref()
            .and_then(|id| l.def.step(id)),
        _ => None,
    };
    let mut recipients = vec![];
    if let Some(kind) = kind {
        let ctx = rq::Context {
            def: &l.def,
            core: &l.core,
            answers: &l.answers,
            approvals: &approvals,
            requesters: &requesters,
            open_pool: &pool,
        };
        for person in store::people(&mut cx.tx, cx.org).await? {
            let roles = store::actor_roles(&mut cx.tx, cx.org, &person.actor).await?;
            if !Permission::Request.allows(&roles) {
                continue;
            }
            let who = person.actor.as_str();
            let eligible = match kind {
                "approve" => rq::turn(&ctx, who, true).is_some_and(|t| t.can_act),
                "complete" => {
                    Permission::Pay.allows(&roles) && (!l.is_party(who) || !others_complete)
                }
                "sent_back" => l.is_party(who) && l.req.sent_back_by.as_deref() != Some(who),
                _ => l.is_party(who) && l.req.decided_by.as_deref() != Some(who),
            };
            if eligible {
                recipients.push(person);
            }
        }
    }
    let vendor = match (l.outcome, l.req.vendor_id) {
        (Outcome::ExistingVendor, Some(id)) | (Outcome::NewVendor, Some(id)) => {
            store::get_vendor(&mut cx.tx, id).await?.map(|v| v.name)
        }
        _ => text(l.core.vendor_name.clone()),
    };
    Ok(NoticeTargets {
        workflow_name: l.workflow.name.clone(),
        outcome: l.outcome,
        kind,
        step_id: step.map(|s| s.id.clone()).unwrap_or_default(),
        step_label: step.map(|s| s.label.clone()).unwrap_or_default(),
        vendor,
        amount_cents: l.core.expected_amount_cents,
        recipients,
        request: l.req,
    })
}

/// Requests waiting on `cx`'s actor: steps they can act on now, and their
/// own requests sent back for changes. For the inbox.
pub(crate) async fn waiting_on_me(
    cx: &mut Cx<'_>,
) -> Result<(Vec<Value>, Vec<Value>), CommandError> {
    let who = me(cx).to_owned();
    let mut review = Vec::new();
    for r in st::submitted_requests(&mut cx.tx).await? {
        let l = match load(cx, r.id, false).await {
            Ok(l) => l,
            Err(CommandError::NotFound(_)) => continue,
            Err(e) => return Err(e),
        };
        let s = summary(cx, &l).await?;
        let waiting_to_complete = s["approved"] == true && {
            let all = st::approvals(&mut cx.tx, l.req.id).await?;
            let progress = rq::evaluate(
                &l.def,
                &l.core,
                &l.answers,
                &current_approvals(&all, l.req.revision),
            );
            let docs = st::request_documents(&mut cx.tx, l.req.id).await?;
            completion_refusal(cx, &l, &progress, &docs)
                .await?
                .is_none()
        };
        if s["can_act"] == true || waiting_to_complete {
            let mut s = s;
            s["action"] = json!(if waiting_to_complete {
                "complete"
            } else {
                "approve"
            });
            review.push(s);
        }
    }
    let mut sent_back = Vec::new();
    for r in st::sent_back_to(&mut cx.tx, &who).await? {
        let l = load(cx, r.id, false).await?;
        let mut s = summary(cx, &l).await?;
        s["action"] = json!("revise");
        sent_back.push(s);
    }
    Ok((review, sent_back))
}

/// A vendor's documents and requests, for `vendor.get`.
pub(crate) async fn vendor_extras(cx: &mut Cx<'_>, vendor_id: Uuid) -> Result<Value, CommandError> {
    let docs = st::vendor_documents(&mut cx.tx, vendor_id).await?;
    let mut requests = Vec::new();
    for r in st::vendor_requests(&mut cx.tx, vendor_id).await? {
        match load(cx, r.id, false).await {
            Ok(l) => requests.push(summary(cx, &l).await?),
            Err(CommandError::NotFound(_)) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(json!({ "documents": docs, "requests": requests }))
}
