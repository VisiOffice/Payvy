//! Company-side vendor documents (W-9, W-8, COI, contracts, etc.),
//! document requests, expiry reporting in the company's time zone, and
//! sealed vendor taxpayer IDs (EIN / SSN).

use chrono::{Duration, NaiveDate};
use payvy_domain::requests::DocKind;
use payvy_domain::vendor_documents::{
    self as vd, DEFAULT_EXPIRING_WITHIN_DAYS, DocumentStatus, ExpiryState,
    MAX_EXPIRING_WITHIN_DAYS, MAX_NOTE_CHARS, MAX_REASON_CHARS, RequestStatus, SecretTin, TinType,
};
use payvy_store::requests::VendorDocument;
use payvy_store::vendor_documents::{
    self as st, NewFiledVendorDocument, VendorDocumentRequest, VendorTaxId,
};
use payvy_store::{self as store};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use super::{CommandError, Cx, requests, text};

fn tin_sealer<'a>(cx: &Cx<'a>) -> Result<&'a crate::secrets::Sealer, CommandError> {
    cx.bank
        .map(|b| &b.sealer)
        .ok_or(CommandError::NotConfigured(
            "storing taxpayer IDs isn't configured on this server (set PAYVY_SECRETS_KEY)",
        ))
}

fn tin_purpose(vendor_id: Uuid) -> String {
    format!("vendor_tin:{vendor_id}")
}

fn tax_id_view(t: &VendorTaxId) -> Value {
    json!({
        "type": t.tin_type,
        "last4": t.tin_last4,
        "source_document_id": t.source_document_id,
        "updated_by": t.updated_by,
        "updated_at": t.updated_at,
    })
}

/// W-9 and W-8 forms carry the vendor's full taxpayer ID, so only
/// company-wide callers see them; a vendor owner sees the vendor's other
/// paperwork but not its tax forms.
pub(crate) fn tax_form(kind: &str) -> bool {
    DocKind::parse(kind).is_some_and(DocKind::is_tax_form)
}

fn document_view(d: &VendorDocument, today: NaiveDate, within_days: i64) -> Value {
    let (expiry_state, days_until_expiry) = match (d.status.as_str(), d.expires_on) {
        ("accepted", Some(exp)) if d.removed_at.is_none() => {
            let (state, days) = vd::classify_expiry(exp, today, within_days);
            (Some(state.as_str()), Some(days))
        }
        _ => (None, None),
    };
    let mut v = json!(d);
    if let Some(obj) = v.as_object_mut() {
        obj.insert("expiry_state".into(), json!(expiry_state));
        obj.insert("days_until_expiry".into(), json!(days_until_expiry));
    }
    v
}

fn request_view(r: &VendorDocumentRequest, today: NaiveDate) -> Value {
    let status = RequestStatus::parse(&r.status).unwrap_or(RequestStatus::Open);
    let overdue = vd::is_request_overdue(r.due_on, status, today);
    let mut v = json!(r);
    if let Some(obj) = v.as_object_mut() {
        obj.insert("overdue".into(), json!(overdue));
    }
    v
}

/// Summary data attached to `vendor.get` (documents with expiry status,
/// document requests, expiry counts, and — for company-wide callers — tax
/// forms and the masked taxpayer ID).
pub(crate) async fn vendor_summary(
    cx: &mut Cx<'_>,
    vendor_id: Uuid,
    company_wide: bool,
) -> Result<Value, CommandError> {
    let today = cx.today();
    let within_days = DEFAULT_EXPIRING_WITHIN_DAYS;
    let mut docs = st::list_for_vendor(&mut cx.tx, vendor_id, None, None, false).await?;
    if !company_wide {
        docs.retain(|d| !tax_form(&d.kind));
    }
    let mut expired_count = 0usize;
    let mut expiring_soon_count = 0usize;
    let doc_views: Vec<Value> = docs
        .iter()
        .map(|d| {
            if d.status == "accepted"
                && d.removed_at.is_none()
                && let Some(exp) = d.expires_on
            {
                match vd::classify_expiry(exp, today, within_days).0 {
                    ExpiryState::Expired => expired_count += 1,
                    ExpiryState::ExpiringSoon => expiring_soon_count += 1,
                    ExpiryState::Valid => {}
                }
            }
            document_view(d, today, within_days)
        })
        .collect();
    let reqs = st::list_requests_for_vendor(&mut cx.tx, vendor_id).await?;
    let req_views: Vec<Value> = reqs.iter().map(|r| request_view(r, today)).collect();
    let tax_id = if company_wide {
        st::get_tax_id(&mut cx.tx, vendor_id)
            .await?
            .as_ref()
            .map(tax_id_view)
    } else {
        None
    };
    Ok(json!({
        "documents": doc_views,
        "document_requests": req_views,
        "document_expiry": {
            "today": today,
            "within_days": within_days,
            "expired_count": expired_count,
            "expiring_soon_count": expiring_soon_count,
        },
        "tax_id": tax_id,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileDocument {
    vendor_id: Uuid,
    document_id: Uuid,
    kind: DocKind,
    expires_on: Option<NaiveDate>,
    note: Option<String>,
}

/// File an uploaded document on a vendor. Starts in `submitted` status until a
/// person accepts it. Agents and people with Prepare permission may call this.
pub async fn file_document(cx: &mut Cx<'_>, input: FileDocument) -> Result<Value, CommandError> {
    let note = text(input.note);
    if note
        .as_ref()
        .is_some_and(|n| n.chars().count() > MAX_NOTE_CHARS)
    {
        return Err(CommandError::Invalid(format!(
            "note can contain up to {MAX_NOTE_CHARS} characters"
        )));
    }
    let vendor = store::lock_vendor(&mut cx.tx, input.vendor_id)
        .await?
        .ok_or(CommandError::NotFound("vendor"))?;
    let doc = store::get_document(&mut cx.tx, input.document_id)
        .await?
        .ok_or(CommandError::NotFound("document"))?;
    if !matches!(doc.status.as_str(), "vendor_document" | "inbox")
        || doc.bill_id.is_some()
        || doc.merged_into.is_some()
    {
        return Err(CommandError::Conflict(format!(
            "this document is {}, so it cannot be filed as a vendor document",
            doc.status
        )));
    }
    // Move out of inbox (if uploaded there) so it never enters the invoice
    // reader, inbox, or invoice stack.
    if doc.status == "inbox" {
        store::mark_vendor_document(&mut cx.tx, doc.id).await?;
    }
    let Some(filed) = st::file_document(
        &mut cx.tx,
        cx.org,
        NewFiledVendorDocument {
            vendor_id: vendor.id,
            document_id: doc.id,
            kind: input.kind.as_str(),
            filename: &doc.filename,
            content_type: &doc.content_type,
            size_bytes: doc.size_bytes,
            sha256: &doc.sha256,
            storage_key: &doc.storage_key,
            expires_on: input.expires_on,
            note: note.as_deref(),
            uploaded_by: &cx.actor.name,
            uploaded_at: cx.now,
        },
    )
    .await?
    else {
        return Err(CommandError::Conflict(
            "this document is already filed on a vendor".into(),
        ));
    };
    cx.emit(
        "vendor.document_filed",
        vendor.id,
        json!({
            "vendor_id": vendor.id,
            "vendor_document_id": filed.id,
            "document_id": doc.id,
            "kind": filed.kind,
            "filename": filed.filename,
            "expires_on": filed.expires_on,
            "note": filed.note,
        }),
    )
    .await?;
    cx.emit(
        "document.filed_on_vendor",
        doc.id,
        json!({
            "document_id": doc.id,
            "vendor_id": vendor.id,
            "vendor_document_id": filed.id,
            "kind": filed.kind,
        }),
    )
    .await?;
    let today = cx.today();
    Ok(json!({
        "document": document_view(&filed, today, DEFAULT_EXPIRING_WITHIN_DAYS),
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ListDocuments {
    vendor_id: Uuid,
    kind: Option<DocKind>,
    status: Option<DocumentStatus>,
    expiring_within_days: Option<i64>,
    #[serde(default)]
    include_removed: bool,
}

pub async fn list_documents(cx: &mut Cx<'_>, input: ListDocuments) -> Result<Value, CommandError> {
    let within_days = input
        .expiring_within_days
        .unwrap_or(DEFAULT_EXPIRING_WITHIN_DAYS);
    if !(0..=MAX_EXPIRING_WITHIN_DAYS).contains(&within_days) {
        return Err(CommandError::Invalid(format!(
            "expiring_within_days must be between 0 and {MAX_EXPIRING_WITHIN_DAYS}"
        )));
    }
    // Enforces VendorOwner scoping cleanly (returns NotFound for other vendors).
    let vendor = requests::visible_vendor(cx, input.vendor_id).await?;
    let company_wide = requests::company_wide(cx);
    let include_removed = input.include_removed && company_wide;
    let today = cx.today();
    let mut docs = st::list_for_vendor(
        &mut cx.tx,
        vendor.id,
        input.kind.map(DocKind::as_str),
        input.status.map(DocumentStatus::as_str),
        include_removed,
    )
    .await?;
    if !company_wide {
        docs.retain(|d| !tax_form(&d.kind));
    }
    let reqs = st::list_requests_for_vendor(&mut cx.tx, vendor.id).await?;
    let tax_id = if company_wide {
        st::get_tax_id(&mut cx.tx, vendor.id)
            .await?
            .as_ref()
            .map(tax_id_view)
    } else {
        None
    };
    Ok(json!({
        "vendor_id": vendor.id,
        "today": today,
        "expiring_within_days": within_days,
        "documents": docs.iter().map(|d| document_view(d, today, within_days)).collect::<Vec<_>>(),
        "document_requests": reqs.iter().map(|r| request_view(r, today)).collect::<Vec<_>>(),
        "tax_id": tax_id,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AcceptDocument {
    vendor_document_id: Uuid,
    expires_on: Option<NaiveDate>,
    tin_type: Option<TinType>,
    tin: Option<SecretTin>,
}

/// Accept a submitted vendor document (person-only via registry). Supersedes
/// any prior accepted document of the same kind, fulfils matching open
/// document requests, and optionally records/confirms the vendor's sealed TIN
/// when accepting a W-9.
pub async fn accept_document(
    cx: &mut Cx<'_>,
    input: AcceptDocument,
) -> Result<Value, CommandError> {
    let validated_tin = match (input.tin_type, input.tin) {
        (Some(tt), Some(raw)) => Some(
            vd::validate_tin(tt, raw.as_str()).map_err(|e| CommandError::Invalid(e.to_string()))?,
        ),
        (Some(_), None) | (None, Some(_)) => {
            return Err(CommandError::Invalid(
                "tin_type and tin must be provided together".into(),
            ));
        }
        (None, None) => None,
    };
    let initial = st::get_for_update(&mut cx.tx, input.vendor_document_id)
        .await?
        .ok_or(CommandError::NotFound("vendor document"))?;
    if initial.removed_at.is_some() {
        return Err(CommandError::Conflict(
            "this document was removed and cannot be accepted".into(),
        ));
    }
    let Some(vendor_id) = initial.vendor_id else {
        return Err(CommandError::Conflict(
            "this document belongs to an uncompleted request, not a vendor yet".into(),
        ));
    };
    // Lock the vendor to serialize superseding, request fulfilment, and TIN updates.
    store::lock_vendor(&mut cx.tx, vendor_id)
        .await?
        .ok_or(CommandError::NotFound("vendor"))?;
    let doc = st::get_for_update(&mut cx.tx, input.vendor_document_id)
        .await?
        .ok_or(CommandError::NotFound("vendor document"))?;
    if doc.removed_at.is_some() {
        return Err(CommandError::Conflict(
            "this document was removed and cannot be accepted".into(),
        ));
    }
    if doc.status != "submitted" {
        return Err(CommandError::Conflict(format!(
            "this document is already {}",
            doc.status
        )));
    }
    let doc_kind = DocKind::parse(&doc.kind)
        .ok_or_else(|| anyhow::anyhow!("unknown vendor document kind {}", doc.kind))?;
    if validated_tin.is_some() && doc_kind != DocKind::W9 {
        return Err(CommandError::Invalid(
            "a taxpayer ID can only be recorded when accepting a W-9".into(),
        ));
    }
    let sealed_tin = if let Some(ref tin) = validated_tin {
        let sealer = tin_sealer(cx)?;
        Some((
            tin.tin_type(),
            tin.last4().to_owned(),
            sealer.seal(cx.org, &tin_purpose(vendor_id), tin.digits())?,
        ))
    } else {
        None
    };

    // Supersede any existing accepted document of the same kind on this vendor.
    let superseded_id =
        if let Some(prev) = st::find_accepted_for_kind(&mut cx.tx, vendor_id, &doc.kind).await? {
            st::supersede(&mut cx.tx, prev.id, doc.id, cx.now).await?;
            cx.emit(
                "vendor.document_superseded",
                vendor_id,
                json!({
                    "vendor_id": vendor_id,
                    "vendor_document_id": prev.id,
                    "superseded_by": doc.id,
                    "kind": prev.kind,
                }),
            )
            .await?;
            Some(prev.id)
        } else {
            None
        };

    let expires_on = input.expires_on.or(doc.expires_on);
    let accepted = st::accept(&mut cx.tx, doc.id, &cx.actor.name, cx.now, expires_on).await?;
    cx.emit(
        "vendor.document_accepted",
        vendor_id,
        json!({
            "vendor_id": vendor_id,
            "vendor_document_id": accepted.id,
            "document_id": accepted.document_id,
            "kind": accepted.kind,
            "filename": accepted.filename,
            "expires_on": accepted.expires_on,
            "superseded_document_id": superseded_id,
        }),
    )
    .await?;

    // Record sealed TIN if provided with this W-9.
    let tax_id = if let Some((tin_type, last4, sealed)) = sealed_tin {
        let existed = st::get_tax_id(&mut cx.tx, vendor_id).await?.is_some();
        let saved = st::upsert_tax_id(
            &mut cx.tx,
            cx.org,
            vendor_id,
            tin_type.as_str(),
            &last4,
            &sealed,
            Some(accepted.id),
            &cx.actor.name,
            cx.now,
        )
        .await?;
        cx.emit(
            "vendor.tax_id_set",
            vendor_id,
            json!({
                "vendor_id": vendor_id,
                "tin_type": saved.tin_type,
                "source_document_id": accepted.id,
                "changed": existed,
            }),
        )
        .await?;
        Some(tax_id_view(&saved))
    } else {
        None
    };

    // Fulfil any open document requests matched by this accepted document's kind.
    let open_requests = st::list_open_requests_for_vendor(&mut cx.tx, vendor_id).await?;
    let mut fulfilled_requests = Vec::new();
    for req in open_requests {
        let Some(req_kind) = DocKind::parse(&req.kind) else {
            continue;
        };
        if vd::fulfils_request(doc_kind, req_kind) {
            let done = st::fulfil_request(&mut cx.tx, req.id, accepted.id, cx.now).await?;
            cx.emit(
                "vendor.document_request_fulfilled",
                vendor_id,
                json!({
                    "vendor_id": vendor_id,
                    "request_id": done.id,
                    "vendor_document_id": accepted.id,
                    "kind": done.kind,
                }),
            )
            .await?;
            fulfilled_requests.push(done.id);
        }
    }

    let today = cx.today();
    Ok(json!({
        "document": document_view(&accepted, today, DEFAULT_EXPIRING_WITHIN_DAYS),
        "superseded_document_id": superseded_id,
        "fulfilled_requests": fulfilled_requests,
        "tax_id": tax_id,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RejectDocument {
    vendor_document_id: Uuid,
    reason: String,
}

/// Reject a submitted vendor document with a required reason (person-only).
pub async fn reject_document(
    cx: &mut Cx<'_>,
    input: RejectDocument,
) -> Result<Value, CommandError> {
    let reason = text(Some(input.reason))
        .ok_or_else(|| CommandError::Invalid("reason is required".into()))?;
    if reason.chars().count() > MAX_REASON_CHARS {
        return Err(CommandError::Invalid(format!(
            "reason can contain up to {MAX_REASON_CHARS} characters"
        )));
    }
    let doc = st::get_for_update(&mut cx.tx, input.vendor_document_id)
        .await?
        .ok_or(CommandError::NotFound("vendor document"))?;
    if doc.removed_at.is_some() {
        return Err(CommandError::Conflict(
            "this document was removed and cannot be rejected".into(),
        ));
    }
    let Some(vendor_id) = doc.vendor_id else {
        return Err(CommandError::Conflict(
            "this document belongs to an uncompleted request, not a vendor yet".into(),
        ));
    };
    if doc.status != "submitted" {
        return Err(CommandError::Conflict(format!(
            "this document is already {}",
            doc.status
        )));
    }
    let rejected = st::reject(&mut cx.tx, doc.id, &cx.actor.name, cx.now, &reason).await?;
    cx.emit(
        "vendor.document_rejected",
        vendor_id,
        json!({
            "vendor_id": vendor_id,
            "vendor_document_id": rejected.id,
            "kind": rejected.kind,
            "filename": rejected.filename,
            "reason": reason,
        }),
    )
    .await?;
    let today = cx.today();
    Ok(json!({
        "document": document_view(&rejected, today, DEFAULT_EXPIRING_WITHIN_DAYS),
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoveDocument {
    vendor_document_id: Uuid,
    reason: Option<String>,
}

/// Soft-remove a vendor document (person-only). Keeps audit history and never
/// returns the underlying file to the invoice inbox.
pub async fn remove_document(
    cx: &mut Cx<'_>,
    input: RemoveDocument,
) -> Result<Value, CommandError> {
    let reason = text(input.reason);
    if reason
        .as_ref()
        .is_some_and(|r| r.chars().count() > MAX_REASON_CHARS)
    {
        return Err(CommandError::Invalid(format!(
            "reason can contain up to {MAX_REASON_CHARS} characters"
        )));
    }
    let doc = st::get_for_update(&mut cx.tx, input.vendor_document_id)
        .await?
        .ok_or(CommandError::NotFound("vendor document"))?;
    let Some(vendor_id) = doc.vendor_id else {
        return Err(CommandError::Conflict(
            "this document belongs to an uncompleted request, not a vendor yet".into(),
        ));
    };
    if doc.removed_at.is_some() {
        return Err(CommandError::Conflict(
            "this document was already removed".into(),
        ));
    }
    let removed = st::remove(&mut cx.tx, doc.id, &cx.actor.name, cx.now).await?;
    cx.emit(
        "vendor.document_removed",
        vendor_id,
        json!({
            "vendor_id": vendor_id,
            "vendor_document_id": removed.id,
            "kind": removed.kind,
            "filename": removed.filename,
            "previous_status": removed.status,
            "reason": reason,
        }),
    )
    .await?;
    let today = cx.today();
    Ok(json!({
        "document": document_view(&removed, today, DEFAULT_EXPIRING_WITHIN_DAYS),
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RequestDocument {
    vendor_id: Uuid,
    kind: DocKind,
    due_on: Option<NaiveDate>,
    note: Option<String>,
}

/// Record an open request for paperwork from a vendor (person-only). Email
/// delivery arrives with the vendor portal.
pub async fn request_document(
    cx: &mut Cx<'_>,
    input: RequestDocument,
) -> Result<Value, CommandError> {
    let note = text(input.note);
    if note
        .as_ref()
        .is_some_and(|n| n.chars().count() > MAX_NOTE_CHARS)
    {
        return Err(CommandError::Invalid(format!(
            "note can contain up to {MAX_NOTE_CHARS} characters"
        )));
    }
    let vendor = store::lock_vendor(&mut cx.tx, input.vendor_id)
        .await?
        .ok_or(CommandError::NotFound("vendor"))?;
    let Some(req) = st::insert_request(
        &mut cx.tx,
        cx.org,
        vendor.id,
        input.kind.as_str(),
        input.due_on,
        note.as_deref(),
        &cx.actor.name,
        cx.now,
    )
    .await?
    else {
        return Err(CommandError::Conflict(format!(
            "this vendor already has an open request for {}",
            input.kind.as_str()
        )));
    };
    cx.emit(
        "vendor.document_requested",
        vendor.id,
        json!({
            "vendor_id": vendor.id,
            "request_id": req.id,
            "kind": req.kind,
            "due_on": req.due_on,
            "note": req.note,
        }),
    )
    .await?;
    let today = cx.today();
    Ok(json!({
        "request": request_view(&req, today),
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CancelDocumentRequest {
    request_id: Uuid,
}

/// Cancel an open vendor document request (person-only).
pub async fn cancel_document_request(
    cx: &mut Cx<'_>,
    input: CancelDocumentRequest,
) -> Result<Value, CommandError> {
    let req = st::get_request_for_update(&mut cx.tx, input.request_id)
        .await?
        .ok_or(CommandError::NotFound("document request"))?;
    if req.status != "open" {
        return Err(CommandError::Conflict(format!(
            "this document request is already {}",
            req.status
        )));
    }
    let cancelled = st::cancel_request(&mut cx.tx, req.id, &cx.actor.name, cx.now).await?;
    cx.emit(
        "vendor.document_request_cancelled",
        cancelled.vendor_id,
        json!({
            "vendor_id": cancelled.vendor_id,
            "request_id": cancelled.id,
            "kind": cancelled.kind,
        }),
    )
    .await?;
    let today = cx.today();
    Ok(json!({
        "request": request_view(&cancelled, today),
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetTaxId {
    vendor_id: Uuid,
    tin_type: TinType,
    tin: SecretTin,
    source_document_id: Option<Uuid>,
}

/// Record or update a vendor's taxpayer ID (person-only). Sealed under
/// `PAYVY_SECRETS_KEY`; the raw value never enters results, events, errors or
/// logs.
pub async fn set_tax_id(cx: &mut Cx<'_>, input: SetTaxId) -> Result<Value, CommandError> {
    let validated = vd::validate_tin(input.tin_type, input.tin.as_str())
        .map_err(|e| CommandError::Invalid(e.to_string()))?;
    let sealer = tin_sealer(cx)?;
    let vendor = store::lock_vendor(&mut cx.tx, input.vendor_id)
        .await?
        .ok_or(CommandError::NotFound("vendor"))?;

    if let Some(src_id) = input.source_document_id {
        let src = st::get_for_update(&mut cx.tx, src_id)
            .await?
            .ok_or(CommandError::NotFound("vendor document"))?;
        if src.vendor_id != Some(vendor.id) || src.removed_at.is_some() {
            return Err(CommandError::NotFound("vendor document"));
        }
        if src.kind != "w9" {
            return Err(CommandError::Invalid(
                "source_document_id must refer to a W-9 document on this vendor".into(),
            ));
        }
    }

    let purpose = tin_purpose(vendor.id);
    let existing = st::get_tax_id(&mut cx.tx, vendor.id).await?;
    if let Some(ref prev) = existing {
        let prev_digits = sealer.open(cx.org, &purpose, &prev.tin_sealed)?;
        let same_value =
            prev.tin_type == validated.tin_type().as_str() && prev_digits == validated.digits();
        let same_source = input.source_document_id.is_none()
            || input.source_document_id == prev.source_document_id;
        if same_value && same_source {
            return Err(CommandError::Conflict(
                "that taxpayer ID is already on file for this vendor".into(),
            ));
        }
    }

    let source_document_id = input
        .source_document_id
        .or_else(|| existing.as_ref().and_then(|e| e.source_document_id));
    let sealed = sealer.seal(cx.org, &purpose, validated.digits())?;
    let saved = st::upsert_tax_id(
        &mut cx.tx,
        cx.org,
        vendor.id,
        validated.tin_type().as_str(),
        validated.last4(),
        &sealed,
        source_document_id,
        &cx.actor.name,
        cx.now,
    )
    .await?;
    cx.emit(
        "vendor.tax_id_set",
        vendor.id,
        json!({
            "vendor_id": vendor.id,
            "tin_type": saved.tin_type,
            "source_document_id": saved.source_document_id,
            "changed": existing.is_some(),
        }),
    )
    .await?;
    Ok(json!({
        "tax_id": tax_id_view(&saved),
    }))
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExpiringDocuments {
    within_days: Option<i64>,
    vendor_id: Option<Uuid>,
    kind: Option<DocKind>,
}

/// Report accepted vendor documents that have expired or expire within
/// `within_days` (default 30), evaluated in the company's time zone (`Cx::today`).
pub async fn expiring_documents(
    cx: &mut Cx<'_>,
    input: ExpiringDocuments,
) -> Result<Value, CommandError> {
    let within_days = input.within_days.unwrap_or(DEFAULT_EXPIRING_WITHIN_DAYS);
    if !(0..=MAX_EXPIRING_WITHIN_DAYS).contains(&within_days) {
        return Err(CommandError::Invalid(format!(
            "within_days must be between 0 and {MAX_EXPIRING_WITHIN_DAYS}"
        )));
    }
    if let Some(vid) = input.vendor_id {
        store::get_vendor(&mut cx.tx, vid)
            .await?
            .ok_or(CommandError::NotFound("vendor"))?;
    }
    let today = cx.today();
    let cutoff = today + Duration::days(within_days);
    let rows = st::list_expiring(
        &mut cx.tx,
        cutoff,
        input.vendor_id,
        input.kind.map(DocKind::as_str),
    )
    .await?;
    let mut expired = Vec::new();
    let mut expiring_soon = Vec::new();
    for item in rows {
        let Some(exp) = item.doc.expires_on else {
            continue;
        };
        let (state, _) = vd::classify_expiry(exp, today, within_days);
        let mut entry = document_view(&item.doc, today, within_days);
        if let Some(obj) = entry.as_object_mut() {
            obj.insert("vendor_name".into(), json!(item.vendor_name));
        }
        match state {
            ExpiryState::Expired => expired.push(entry),
            ExpiryState::ExpiringSoon => expiring_soon.push(entry),
            ExpiryState::Valid => {}
        }
    }
    Ok(json!({
        "today": today,
        "within_days": within_days,
        "expired": expired,
        "expiring_soon": expiring_soon,
    }))
}
