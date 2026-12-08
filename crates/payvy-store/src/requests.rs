//! Request workflows, requests, their approvals and attached vendor
//! documents (migration 0049). Where a request stands among its steps is
//! derived by `payvy_domain::requests::evaluate`, never stored here.

use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::Value;
use sqlx::Row;
use sqlx::postgres::PgRow;
use uuid::Uuid;

use crate::Tx;

// ── Workflows ───────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize)]
pub struct RequestWorkflow {
    pub id: Uuid,
    pub family_id: Uuid,
    pub version: i32,
    pub status: String,
    pub name: String,
    pub description: String,
    pub outcome: String,
    pub definition: Value,
    pub created_by: String,
    pub created_at: DateTime<Utc>,
}

macro_rules! workflow_cols {
    () => {
        "id, family_id, version, status, name, description, outcome, definition, created_by, created_at"
    };
}

fn workflow(r: &PgRow) -> RequestWorkflow {
    RequestWorkflow {
        id: r.get("id"),
        family_id: r.get("family_id"),
        version: r.get("version"),
        status: r.get("status"),
        name: r.get("name"),
        description: r.get("description"),
        outcome: r.get("outcome"),
        definition: r.get("definition"),
        created_by: r.get("created_by"),
        created_at: r.get("created_at"),
    }
}

pub struct NewWorkflow<'a> {
    pub family_id: Uuid,
    pub version: i32,
    pub name: &'a str,
    pub description: &'a str,
    pub outcome: &'a str,
    pub definition: &'a Value,
    pub created_by: &'a str,
    pub now: DateTime<Utc>,
}

/// Serializes saves of one workflow family, so two Admins saving at once
/// make v2 and v3, never two v2s.
pub async fn lock_family(tx: &mut Tx, family_id: Uuid) -> anyhow::Result<()> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 490049))")
        .bind(family_id.to_string())
        .execute(&mut **tx)
        .await?;
    Ok(())
}

pub async fn insert_workflow(
    tx: &mut Tx,
    org_id: Uuid,
    w: NewWorkflow<'_>,
) -> anyhow::Result<RequestWorkflow> {
    let row = sqlx::query(concat!(
        "INSERT INTO request_workflows (id, org_id, family_id, version, status, name, description, outcome, definition, created_by, created_at)
         VALUES ($1, $2, $3, $4, 'active', $5, $6, $7, $8, $9, $10) RETURNING ",
        workflow_cols!()
    ))
    .bind(Uuid::new_v4())
    .bind(org_id)
    .bind(w.family_id)
    .bind(w.version)
    .bind(w.name)
    .bind(w.description)
    .bind(w.outcome)
    .bind(w.definition)
    .bind(w.created_by)
    .bind(w.now)
    .fetch_one(&mut **tx)
    .await?;
    Ok(workflow(&row))
}

/// Moves a family's active version to `status` ('superseded' or 'archived').
/// The version moved, if there was one.
pub async fn retire_active_workflow(
    tx: &mut Tx,
    family_id: Uuid,
    status: &str,
) -> anyhow::Result<Option<RequestWorkflow>> {
    let row = sqlx::query(concat!(
        "UPDATE request_workflows SET status = $2 WHERE family_id = $1 AND status = 'active' RETURNING ",
        workflow_cols!()
    ))
    .bind(family_id)
    .bind(status)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.as_ref().map(workflow))
}

/// The newest version of a family, whatever its status.
pub async fn latest_workflow(
    tx: &mut Tx,
    family_id: Uuid,
) -> anyhow::Result<Option<RequestWorkflow>> {
    let row = sqlx::query(concat!(
        "SELECT ",
        workflow_cols!(),
        " FROM request_workflows WHERE family_id = $1 ORDER BY version DESC LIMIT 1"
    ))
    .bind(family_id)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.as_ref().map(workflow))
}

pub async fn get_workflow(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<RequestWorkflow>> {
    let row = sqlx::query(concat!(
        "SELECT ",
        workflow_cols!(),
        " FROM request_workflows WHERE id = $1"
    ))
    .bind(id)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.as_ref().map(workflow))
}

/// The active version of the family `id` belongs to (by version id or
/// family id).
pub async fn active_workflow(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<RequestWorkflow>> {
    let row = sqlx::query(concat!(
        "SELECT ",
        workflow_cols!(),
        " FROM request_workflows WHERE status = 'active' AND (family_id = $1 OR family_id = (SELECT family_id FROM request_workflows WHERE id = $1))"
    ))
    .bind(id)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.as_ref().map(workflow))
}

/// Each family's current version: the active one, or with `archived` also
/// the newest version of each archived family.
pub async fn list_workflows(
    tx: &mut Tx,
    include_archived: bool,
) -> anyhow::Result<Vec<RequestWorkflow>> {
    let rows = sqlx::query(concat!(
        "SELECT DISTINCT ON (family_id) ",
        workflow_cols!(),
        " FROM request_workflows
         WHERE status = 'active' OR ($1 AND status = 'archived')
         ORDER BY family_id, version DESC"
    ))
    .bind(include_archived)
    .fetch_all(&mut **tx)
    .await?;
    let mut out: Vec<RequestWorkflow> = rows.iter().map(workflow).collect();
    out.sort_by(|a, b| {
        (a.status != "active", a.name.to_lowercase())
            .cmp(&(b.status != "active", b.name.to_lowercase()))
    });
    Ok(out)
}

pub async fn workflow_versions(
    tx: &mut Tx,
    family_id: Uuid,
) -> anyhow::Result<Vec<RequestWorkflow>> {
    let rows = sqlx::query(concat!(
        "SELECT ",
        workflow_cols!(),
        " FROM request_workflows WHERE family_id = $1 ORDER BY version DESC"
    ))
    .bind(family_id)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.iter().map(workflow).collect())
}

// ── Requests ────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize)]
pub struct Request {
    pub id: Uuid,
    pub workflow_id: Uuid,
    pub outcome: String,
    pub lifecycle: String,
    pub revision: i32,
    pub requested_by: String,
    pub owner_actor: String,
    pub vendor_id: Option<Uuid>,
    pub core: Value,
    pub answers: Value,
    pub sent_back_note: Option<String>,
    pub sent_back_by: Option<String>,
    pub decline_reason: Option<String>,
    pub decided_by: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub submitted_at: Option<DateTime<Utc>>,
    pub closed_at: Option<DateTime<Utc>>,
}

macro_rules! request_cols {
    () => {
        "r.id, r.workflow_id, r.outcome, r.lifecycle, r.revision, r.requested_by, r.owner_actor, r.vendor_id, r.core, r.answers, r.sent_back_note, r.sent_back_by, r.decline_reason, r.decided_by, r.created_at, r.updated_at, r.submitted_at, r.closed_at"
    };
}

macro_rules! returning_request_cols {
    () => {
        "id, workflow_id, outcome, lifecycle, revision, requested_by, owner_actor, vendor_id, core, answers, sent_back_note, sent_back_by, decline_reason, decided_by, created_at, updated_at, submitted_at, closed_at"
    };
}

fn request(r: &PgRow) -> Request {
    Request {
        id: r.get("id"),
        workflow_id: r.get("workflow_id"),
        outcome: r.get("outcome"),
        lifecycle: r.get("lifecycle"),
        revision: r.get("revision"),
        requested_by: r.get("requested_by"),
        owner_actor: r.get("owner_actor"),
        vendor_id: r.get("vendor_id"),
        core: r.get("core"),
        answers: r.get("answers"),
        sent_back_note: r.get("sent_back_note"),
        sent_back_by: r.get("sent_back_by"),
        decline_reason: r.get("decline_reason"),
        decided_by: r.get("decided_by"),
        created_at: r.get("created_at"),
        updated_at: r.get("updated_at"),
        submitted_at: r.get("submitted_at"),
        closed_at: r.get("closed_at"),
    }
}

pub struct NewRequest<'a> {
    pub workflow_id: Uuid,
    pub outcome: &'a str,
    pub requested_by: &'a str,
    pub owner_actor: &'a str,
    pub vendor_id: Option<Uuid>,
    pub core: &'a Value,
    pub answers: &'a Value,
    pub now: DateTime<Utc>,
}

pub async fn insert_request(
    tx: &mut Tx,
    org_id: Uuid,
    n: NewRequest<'_>,
) -> anyhow::Result<Request> {
    let row = sqlx::query(concat!(
        "INSERT INTO requests (id, org_id, workflow_id, outcome, lifecycle, requested_by, owner_actor, vendor_id, core, answers, created_at, updated_at)
         VALUES ($1, $2, $3, $4, 'draft', $5, $6, $7, $8, $9, $10, $10) RETURNING ",
        returning_request_cols!()
    ))
    .bind(Uuid::new_v4())
    .bind(org_id)
    .bind(n.workflow_id)
    .bind(n.outcome)
    .bind(n.requested_by)
    .bind(n.owner_actor)
    .bind(n.vendor_id)
    .bind(n.core)
    .bind(n.answers)
    .bind(n.now)
    .fetch_one(&mut **tx)
    .await?;
    Ok(request(&row))
}

/// One request, locked for the rest of the transaction.
pub async fn lock_request(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<Request>> {
    let row = sqlx::query(concat!(
        "SELECT ",
        request_cols!(),
        " FROM requests r WHERE r.id = $1 FOR UPDATE"
    ))
    .bind(id)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.as_ref().map(request))
}

pub async fn get_request(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<Request>> {
    let row = sqlx::query(concat!(
        "SELECT ",
        request_cols!(),
        " FROM requests r WHERE r.id = $1"
    ))
    .bind(id)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.as_ref().map(request))
}

/// Requests one person may see without company-wide access: theirs (they
/// asked or own it), any whose pinned workflow names them on a step, and any
/// they have approved.
pub async fn requests_for(tx: &mut Tx, actor: &str, limit: i64) -> anyhow::Result<Vec<Request>> {
    let rows = sqlx::query(concat!(
        "SELECT ",
        request_cols!(),
        " FROM requests r JOIN request_workflows w ON w.id = r.workflow_id
         WHERE r.requested_by = $1 OR r.owner_actor = $1
            OR (r.lifecycle <> 'draft' AND EXISTS (
                SELECT 1 FROM jsonb_array_elements(w.definition->'steps') s
                WHERE COALESCE(s->'approvers', '[]'::jsonb) ? $1))
            OR EXISTS (SELECT 1 FROM request_approvals a WHERE a.request_id = r.id AND a.actor = $1)
         ORDER BY r.updated_at DESC LIMIT $2"
    ))
    .bind(actor)
    .bind(limit)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.iter().map(request).collect())
}

/// Every request in the company, except drafts `actor` neither started nor owns.
pub async fn all_requests(tx: &mut Tx, actor: &str, limit: i64) -> anyhow::Result<Vec<Request>> {
    let rows = sqlx::query(concat!(
        "SELECT ",
        request_cols!(),
        " FROM requests r WHERE r.lifecycle <> 'draft' OR r.requested_by = $1 OR r.owner_actor = $1
         ORDER BY r.updated_at DESC LIMIT $2"
    ))
    .bind(actor)
    .bind(limit)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.iter().map(request).collect())
}

/// Submitted requests: the candidates for someone's review.
pub async fn submitted_requests(tx: &mut Tx) -> anyhow::Result<Vec<Request>> {
    let rows = sqlx::query(concat!(
        "SELECT ",
        request_cols!(),
        " FROM requests r WHERE r.lifecycle = 'submitted' ORDER BY r.submitted_at"
    ))
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.iter().map(request).collect())
}

/// Requests sent back to `actor`, who asked for or owns them, for changes.
pub async fn sent_back_to(tx: &mut Tx, actor: &str) -> anyhow::Result<Vec<Request>> {
    let rows = sqlx::query(concat!(
        "SELECT ",
        request_cols!(),
        " FROM requests r WHERE r.lifecycle = 'sent_back' AND (r.requested_by = $1 OR r.owner_actor = $1)
         ORDER BY r.updated_at"
    ))
    .bind(actor)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.iter().map(request).collect())
}

pub async fn vendor_requests(tx: &mut Tx, vendor_id: Uuid) -> anyhow::Result<Vec<Request>> {
    let rows = sqlx::query(concat!(
        "SELECT ",
        request_cols!(),
        " FROM requests r WHERE r.vendor_id = $1 AND r.lifecycle <> 'draft' ORDER BY r.created_at DESC"
    ))
    .bind(vendor_id)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.iter().map(request).collect())
}

/// Replaces a draft's or sent-back request's answers.
pub async fn update_answers(
    tx: &mut Tx,
    id: Uuid,
    owner_actor: &str,
    vendor_id: Option<Uuid>,
    core: &Value,
    answers: &Value,
    now: DateTime<Utc>,
) -> anyhow::Result<Request> {
    let row = sqlx::query(concat!(
        "UPDATE requests SET owner_actor = $2, vendor_id = $3, core = $4, answers = $5, updated_at = $6
         WHERE id = $1 RETURNING ",
        returning_request_cols!()
    ))
    .bind(id)
    .bind(owner_actor)
    .bind(vendor_id)
    .bind(core)
    .bind(answers)
    .bind(now)
    .fetch_one(&mut **tx)
    .await?;
    Ok(request(&row))
}

/// Submits a draft (revision stays 1) or resubmits a sent-back request
/// (a new revision, so approvals start over).
pub async fn submit(tx: &mut Tx, id: Uuid, now: DateTime<Utc>) -> anyhow::Result<Request> {
    let row = sqlx::query(concat!(
        "UPDATE requests SET
            revision = CASE WHEN lifecycle = 'sent_back' THEN revision + 1 ELSE revision END,
            lifecycle = 'submitted', sent_back_note = NULL, sent_back_by = NULL,
            submitted_at = $2, updated_at = $2
         WHERE id = $1 RETURNING ",
        returning_request_cols!()
    ))
    .bind(id)
    .bind(now)
    .fetch_one(&mut **tx)
    .await?;
    Ok(request(&row))
}

pub async fn send_back(
    tx: &mut Tx,
    id: Uuid,
    by: &str,
    note: &str,
    now: DateTime<Utc>,
) -> anyhow::Result<Request> {
    let row = sqlx::query(concat!(
        "UPDATE requests SET lifecycle = 'sent_back', sent_back_note = $3, sent_back_by = $2, updated_at = $4
         WHERE id = $1 RETURNING ",
        returning_request_cols!()
    ))
    .bind(id)
    .bind(by)
    .bind(note)
    .bind(now)
    .fetch_one(&mut **tx)
    .await?;
    Ok(request(&row))
}

pub async fn decline(
    tx: &mut Tx,
    id: Uuid,
    by: &str,
    reason: &str,
    now: DateTime<Utc>,
) -> anyhow::Result<Request> {
    let row = sqlx::query(concat!(
        "UPDATE requests SET lifecycle = 'declined', decline_reason = $3, decided_by = $2, updated_at = $4, closed_at = $4
         WHERE id = $1 RETURNING ",
        returning_request_cols!()
    ))
    .bind(id)
    .bind(by)
    .bind(reason)
    .bind(now)
    .fetch_one(&mut **tx)
    .await?;
    Ok(request(&row))
}

pub async fn withdraw(tx: &mut Tx, id: Uuid, now: DateTime<Utc>) -> anyhow::Result<Request> {
    let row = sqlx::query(concat!(
        "UPDATE requests SET lifecycle = 'withdrawn', updated_at = $2, closed_at = $2
         WHERE id = $1 RETURNING ",
        returning_request_cols!()
    ))
    .bind(id)
    .bind(now)
    .fetch_one(&mut **tx)
    .await?;
    Ok(request(&row))
}

pub async fn complete(
    tx: &mut Tx,
    id: Uuid,
    vendor_id: Uuid,
    by: &str,
    now: DateTime<Utc>,
) -> anyhow::Result<Request> {
    let row = sqlx::query(concat!(
        "UPDATE requests SET lifecycle = 'completed', vendor_id = $2, decided_by = $3, updated_at = $4, closed_at = $4
         WHERE id = $1 RETURNING ",
        returning_request_cols!()
    ))
    .bind(id)
    .bind(vendor_id)
    .bind(by)
    .bind(now)
    .fetch_one(&mut **tx)
    .await?;
    Ok(request(&row))
}

// ── Approvals ───────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize)]
pub struct RequestApproval {
    pub id: Uuid,
    pub revision: i32,
    pub step_id: String,
    pub actor: String,
    pub note: Option<String>,
    pub approved_at: DateTime<Utc>,
}

/// False if this person already approved this step on this revision.
#[allow(clippy::too_many_arguments)]
pub async fn insert_approval(
    tx: &mut Tx,
    org_id: Uuid,
    request_id: Uuid,
    revision: i32,
    step_id: &str,
    actor: &str,
    note: Option<&str>,
    now: DateTime<Utc>,
) -> anyhow::Result<bool> {
    let done = sqlx::query(
        "INSERT INTO request_approvals (id, org_id, request_id, revision, step_id, actor, note, approved_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8) ON CONFLICT DO NOTHING",
    )
    .bind(Uuid::new_v4())
    .bind(org_id)
    .bind(request_id)
    .bind(revision)
    .bind(step_id)
    .bind(actor)
    .bind(note)
    .bind(now)
    .execute(&mut **tx)
    .await?;
    Ok(done.rows_affected() == 1)
}

/// Every approval a request has had, newest revision first.
pub async fn approvals(tx: &mut Tx, request_id: Uuid) -> anyhow::Result<Vec<RequestApproval>> {
    let rows = sqlx::query(
        "SELECT id, revision, step_id, actor, note, approved_at FROM request_approvals
         WHERE request_id = $1 ORDER BY revision DESC, approved_at",
    )
    .bind(request_id)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows
        .iter()
        .map(|r| RequestApproval {
            id: r.get("id"),
            revision: r.get("revision"),
            step_id: r.get("step_id"),
            actor: r.get("actor"),
            note: r.get("note"),
            approved_at: r.get("approved_at"),
        })
        .collect())
}

// ── Vendor documents ────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize)]
pub struct VendorDocument {
    pub id: Uuid,
    pub request_id: Option<Uuid>,
    pub vendor_id: Option<Uuid>,
    pub document_id: Option<Uuid>,
    pub field_id: Option<String>,
    pub kind: String,
    pub filename: String,
    pub content_type: String,
    pub size_bytes: i64,
    pub sha256: String,
    #[serde(skip)]
    pub storage_key: String,
    pub expires_on: Option<chrono::NaiveDate>,
    pub note: Option<String>,
    pub status: String,
    pub accepted_by: Option<String>,
    pub accepted_at: Option<DateTime<Utc>>,
    pub rejected_by: Option<String>,
    pub rejected_at: Option<DateTime<Utc>>,
    pub rejection_reason: Option<String>,
    pub superseded_by: Option<Uuid>,
    pub superseded_at: Option<DateTime<Utc>>,
    pub removed_by: Option<String>,
    pub removed_at: Option<DateTime<Utc>>,
    pub uploaded_by: String,
    pub uploaded_at: DateTime<Utc>,
}

macro_rules! doc_cols {
    () => {
        "id, request_id, vendor_id, document_id, field_id, kind, filename, content_type, size_bytes, sha256, storage_key, expires_on, note, status, accepted_by, accepted_at, rejected_by, rejected_at, rejection_reason, superseded_by, superseded_at, removed_by, removed_at, uploaded_by, uploaded_at"
    };
}

pub(crate) fn doc(r: &PgRow) -> VendorDocument {
    VendorDocument {
        id: r.get("id"),
        request_id: r.get("request_id"),
        vendor_id: r.get("vendor_id"),
        document_id: r.get("document_id"),
        field_id: r.get("field_id"),
        kind: r.get("kind"),
        filename: r.get("filename"),
        content_type: r.get("content_type"),
        size_bytes: r.get("size_bytes"),
        sha256: r.get("sha256"),
        storage_key: r.get("storage_key"),
        expires_on: r.get("expires_on"),
        note: r.get("note"),
        status: r.get("status"),
        accepted_by: r.get("accepted_by"),
        accepted_at: r.get("accepted_at"),
        rejected_by: r.get("rejected_by"),
        rejected_at: r.get("rejected_at"),
        rejection_reason: r.get("rejection_reason"),
        superseded_by: r.get("superseded_by"),
        superseded_at: r.get("superseded_at"),
        removed_by: r.get("removed_by"),
        removed_at: r.get("removed_at"),
        uploaded_by: r.get("uploaded_by"),
        uploaded_at: r.get("uploaded_at"),
    }
}

pub struct NewVendorDocument<'a> {
    pub request_id: Option<Uuid>,
    pub vendor_id: Option<Uuid>,
    pub field_id: Option<&'a str>,
    pub kind: &'a str,
    pub filename: &'a str,
    pub content_type: &'a str,
    pub size_bytes: i64,
    pub sha256: &'a str,
    pub storage_key: &'a str,
    pub uploaded_by: &'a str,
    pub now: DateTime<Utc>,
}

pub async fn insert_vendor_document(
    tx: &mut Tx,
    org_id: Uuid,
    d: NewVendorDocument<'_>,
) -> anyhow::Result<VendorDocument> {
    let row = sqlx::query(concat!(
        "INSERT INTO vendor_documents (id, org_id, request_id, vendor_id, field_id, kind, filename, content_type, size_bytes, sha256, storage_key, uploaded_by, uploaded_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13) RETURNING ",
        doc_cols!()
    ))
    .bind(Uuid::new_v4())
    .bind(org_id)
    .bind(d.request_id)
    .bind(d.vendor_id)
    .bind(d.field_id)
    .bind(d.kind)
    .bind(d.filename)
    .bind(d.content_type)
    .bind(d.size_bytes)
    .bind(d.sha256)
    .bind(d.storage_key)
    .bind(d.uploaded_by)
    .bind(d.now)
    .fetch_one(&mut **tx)
    .await?;
    Ok(doc(&row))
}

pub async fn request_documents(
    tx: &mut Tx,
    request_id: Uuid,
) -> anyhow::Result<Vec<VendorDocument>> {
    let rows = sqlx::query(concat!(
        "SELECT ",
        doc_cols!(),
        " FROM vendor_documents WHERE request_id = $1 ORDER BY uploaded_at"
    ))
    .bind(request_id)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.iter().map(doc).collect())
}

pub async fn get_vendor_document(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<VendorDocument>> {
    let row = sqlx::query(concat!(
        "SELECT ",
        doc_cols!(),
        " FROM vendor_documents WHERE id = $1"
    ))
    .bind(id)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.as_ref().map(doc))
}

/// Files a completed request's documents with its vendor.
pub async fn file_request_documents(
    tx: &mut Tx,
    request_id: Uuid,
    vendor_id: Uuid,
) -> anyhow::Result<u64> {
    Ok(
        sqlx::query("UPDATE vendor_documents SET vendor_id = $2 WHERE request_id = $1")
            .bind(request_id)
            .bind(vendor_id)
            .execute(&mut **tx)
            .await?
            .rows_affected(),
    )
}

// ── People and duplicates ───────────────────────────────────────────────────

/// This company's signed-in people, actor and name only, for owner and
/// person pickers. `people` has no row-level security (a person is looked up
/// before the company is known), so the company is named here.
pub async fn people_names(tx: &mut Tx, org: Uuid) -> anyhow::Result<Vec<(String, String)>> {
    let rows = sqlx::query(
        "SELECT actor, name FROM people WHERE org_id = $1 AND removed_at IS NULL ORDER BY lower(name), actor",
    )
    .bind(org)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows
        .iter()
        .map(|r| (r.get("actor"), r.get("name")))
        .collect())
}

/// People holding any of `roles`, still signed in.
pub async fn people_with_roles(
    tx: &mut Tx,
    org: Uuid,
    roles: &[&str],
) -> anyhow::Result<Vec<String>> {
    Ok(sqlx::query_scalar(
        "SELECT p.actor FROM people p JOIN actor_roles r ON r.org_id = p.org_id AND r.actor = p.actor
         WHERE p.org_id = $1 AND p.removed_at IS NULL AND r.roles && $2::text[] ORDER BY p.actor",
    )
    .bind(org)
    .bind(roles)
    .fetch_all(&mut **tx)
    .await?)
}

/// A vendor as duplicate checks see it.
#[derive(Debug, Clone)]
pub struct VendorKeys {
    pub id: Uuid,
    pub name: String,
    pub email: Option<String>,
    pub owner_actor: Option<String>,
    pub account_numbers: Vec<String>,
}

/// Every vendor (with `owner`, only that person's) with its account numbers,
/// for `payvy_domain::requests` duplicate checks.
pub async fn vendor_keys(tx: &mut Tx, owner: Option<&str>) -> anyhow::Result<Vec<VendorKeys>> {
    let rows = sqlx::query(
        "SELECT v.id, v.name, v.email, v.owner_actor,
                COALESCE(array_agg(a.account_number) FILTER (WHERE a.id IS NOT NULL), '{}') AS accounts
         FROM vendors v LEFT JOIN vendor_accounts a ON a.vendor_id = v.id
         WHERE ($1::text IS NULL OR v.owner_actor = $1)
         GROUP BY v.id ORDER BY lower(v.name)",
    )
    .bind(owner)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows
        .iter()
        .map(|r| VendorKeys {
            id: r.get("id"),
            name: r.get("name"),
            email: r.get("email"),
            owner_actor: r.get("owner_actor"),
            account_numbers: r.get("accounts"),
        })
        .collect())
}

// ── Workflow proposals ──────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize)]
pub struct RequestWorkflowProposal {
    pub id: Uuid,
    pub family_id: Option<Uuid>,
    pub status: String,
    pub name: String,
    pub description: String,
    pub outcome: String,
    pub definition: Value,
    pub reason: Option<String>,
    pub proposed_by: String,
    pub proposed_at: DateTime<Utc>,
    pub decided_by: Option<String>,
    pub decided_at: Option<DateTime<Utc>>,
    pub decline_reason: Option<String>,
    pub created_workflow_id: Option<Uuid>,
    /// The family's latest version when this was proposed.
    pub base_workflow_id: Option<Uuid>,
}

fn proposal(r: &PgRow) -> RequestWorkflowProposal {
    RequestWorkflowProposal {
        id: r.get("id"),
        family_id: r.get("family_id"),
        status: r.get("status"),
        name: r.get("name"),
        description: r.get("description"),
        outcome: r.get("outcome"),
        definition: r.get("definition"),
        reason: r.get("reason"),
        proposed_by: r.get("proposed_by"),
        proposed_at: r.get("proposed_at"),
        decided_by: r.get("decided_by"),
        decided_at: r.get("decided_at"),
        decline_reason: r.get("decline_reason"),
        created_workflow_id: r.get("created_workflow_id"),
        base_workflow_id: r.get("base_workflow_id"),
    }
}

pub struct NewProposal<'a> {
    pub family_id: Option<Uuid>,
    pub base_workflow_id: Option<Uuid>,
    pub name: &'a str,
    pub description: &'a str,
    pub outcome: &'a str,
    pub definition: &'a Value,
    pub reason: Option<&'a str>,
    pub proposed_by: &'a str,
    pub now: DateTime<Utc>,
}

pub async fn insert_proposal(
    tx: &mut Tx,
    org: Uuid,
    p: NewProposal<'_>,
) -> anyhow::Result<RequestWorkflowProposal> {
    let row = sqlx::query(concat!(
        "INSERT INTO request_workflow_proposals (id, org_id, family_id, status, name, description, outcome, definition, reason, proposed_by, proposed_at, base_workflow_id) ",
        "VALUES ($1,$2,$3,'proposed',$4,$5,$6,$7,$8,$9,$10,$11) RETURNING ",
        "id, family_id, status, name, description, outcome, definition, reason, proposed_by, proposed_at, decided_by, decided_at, decline_reason, created_workflow_id, base_workflow_id"
    ))
    .bind(Uuid::new_v4())
    .bind(org)
    .bind(p.family_id)
    .bind(p.name)
    .bind(p.description)
    .bind(p.outcome)
    .bind(p.definition)
    .bind(p.reason)
    .bind(p.proposed_by)
    .bind(p.now)
    .bind(p.base_workflow_id)
    .fetch_one(&mut **tx)
    .await?;
    Ok(proposal(&row))
}

pub async fn lock_proposal(
    tx: &mut Tx,
    id: Uuid,
) -> anyhow::Result<Option<RequestWorkflowProposal>> {
    let row = sqlx::query("SELECT id, family_id, status, name, description, outcome, definition, reason, proposed_by, proposed_at, decided_by, decided_at, decline_reason, created_workflow_id, base_workflow_id FROM request_workflow_proposals WHERE id=$1 FOR UPDATE")
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
    Ok(row.as_ref().map(proposal))
}

pub async fn get_proposal(
    tx: &mut Tx,
    id: Uuid,
) -> anyhow::Result<Option<RequestWorkflowProposal>> {
    let row = sqlx::query("SELECT id, family_id, status, name, description, outcome, definition, reason, proposed_by, proposed_at, decided_by, decided_at, decline_reason, created_workflow_id, base_workflow_id FROM request_workflow_proposals WHERE id=$1")
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
    Ok(row.as_ref().map(proposal))
}

/// Open proposals, newest first.
pub async fn open_proposals(tx: &mut Tx) -> anyhow::Result<Vec<RequestWorkflowProposal>> {
    let rows = sqlx::query("SELECT id, family_id, status, name, description, outcome, definition, reason, proposed_by, proposed_at, decided_by, decided_at, decline_reason, created_workflow_id, base_workflow_id FROM request_workflow_proposals WHERE status='proposed' ORDER BY proposed_at DESC, id DESC")
        .fetch_all(&mut **tx)
        .await?;
    Ok(rows.iter().map(proposal).collect())
}

/// Open proposals for one workflow family, newest first.
pub async fn proposals_for_family(
    tx: &mut Tx,
    family_id: Uuid,
) -> anyhow::Result<Vec<RequestWorkflowProposal>> {
    let rows = sqlx::query("SELECT id, family_id, status, name, description, outcome, definition, reason, proposed_by, proposed_at, decided_by, decided_at, decline_reason, created_workflow_id, base_workflow_id FROM request_workflow_proposals WHERE family_id=$1 AND status='proposed' ORDER BY proposed_at DESC, id DESC")
        .bind(family_id)
        .fetch_all(&mut **tx)
        .await?;
    Ok(rows.iter().map(proposal).collect())
}

pub async fn decide_proposal(
    tx: &mut Tx,
    id: Uuid,
    status: &str,
    decided_by: &str,
    now: DateTime<Utc>,
    decline_reason: Option<&str>,
    created_workflow_id: Option<Uuid>,
) -> anyhow::Result<Option<RequestWorkflowProposal>> {
    let row = sqlx::query(concat!(
        "UPDATE request_workflow_proposals SET status=$2, decided_by=$3, decided_at=$4, decline_reason=$5, created_workflow_id=$6 WHERE id=$1 RETURNING ",
        "id, family_id, status, name, description, outcome, definition, reason, proposed_by, proposed_at, decided_by, decided_at, decline_reason, created_workflow_id, base_workflow_id"
    ))
    .bind(id)
    .bind(status)
    .bind(decided_by)
    .bind(now)
    .bind(decline_reason)
    .bind(created_workflow_id)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.as_ref().map(proposal))
}
