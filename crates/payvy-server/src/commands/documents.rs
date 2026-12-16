//! The inbox: original files waiting to become bills.

use base64::Engine;
use payvy_domain::bills::State;
use payvy_domain::documents::{self as rules};
use payvy_domain::extraction::PageClassification;
use payvy_domain::pages::{self, PageRef};
use payvy_store::{self as store, Arrangement, NewDocument};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::{CommandError, Cx, text};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Upload {
    #[serde(default)]
    supporting: bool,
    #[serde(default)]
    vendor_document: bool,
    filename: String,
    content_base64: String,
}

pub async fn upload(cx: &mut Cx<'_>, input: Upload) -> Result<Value, CommandError> {
    if input.supporting && input.vendor_document {
        return Err(CommandError::Invalid(
            "a file cannot be uploaded as both supporting and vendor_document".into(),
        ));
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(input.content_base64.trim())
        .map_err(|e| CommandError::Invalid(format!("content_base64 isn't valid base64: {e}")))?;
    let filename = rules::clean_filename(&input.filename);
    match receive(cx, bytes, &filename, None).await? {
        Received::New(doc) => {
            if input.vendor_document {
                let doc = store::mark_vendor_document(&mut cx.tx, doc.id).await?;
                return Ok(json!(doc));
            }
            if input.supporting {
                store::mark_supporting_upload(&mut cx.tx, doc.id).await?;
            }
            Ok(json!(doc))
        }
        Received::AlreadyHere(existing) => Err(already_here(&existing)),
    }
}

pub(super) enum Received {
    New(store::Document),
    AlreadyHere(store::Document),
}

/// Where a file came from.
#[derive(Debug, Clone, Copy)]
pub(super) enum Origin {
    Upload,
    Email(Uuid),
    /// Uploaded through the vendor portal by `contact`, a contact of `vendor`.
    Portal {
        vendor: Uuid,
        contact: Uuid,
    },
}

impl Origin {
    fn source(self) -> &'static str {
        match self {
            Origin::Upload => "upload",
            Origin::Email(_) => "email",
            Origin::Portal { .. } => "portal",
        }
    }
}

/// The original of a converted document, kept beside its PDF.
struct Original {
    kind: rules::OfficeKind,
    sha256: String,
    filename: String,
    size_bytes: i64,
    bytes: Vec<u8>,
}

/// A file as it will be filed: PDF and image files as they arrived, a Word
/// or Excel file as the PDF it became (with its original kept).
pub(super) struct Prepared {
    bytes: Vec<u8>,
    kind: rules::Kind,
    filename: String,
    original: Option<Original>,
}

/// Why preparing a file did not produce a file to store.
pub(super) enum PrepareError {
    /// This organization already has this file.
    AlreadyHere(Box<store::Document>),
    /// The converter refused: failed, timed out, over a limit, or busy.
    Conversion(crate::convert::ConvertError),
    /// The file itself is refused, with the reason.
    Invalid(String),
    /// A store failure while checking for a duplicate.
    Internal(anyhow::Error),
}

impl From<anyhow::Error> for PrepareError {
    fn from(e: anyhow::Error) -> Self {
        PrepareError::Internal(e)
    }
}

impl From<PrepareError> for CommandError {
    fn from(e: PrepareError) -> Self {
        match e {
            PrepareError::Conversion(c) => CommandError::Invalid(c.to_string()),
            PrepareError::Invalid(m) => CommandError::Invalid(m),
            PrepareError::AlreadyHere(existing) => already_here(&existing),
            PrepareError::Internal(e) => CommandError::Internal(e),
        }
    }
}

/// Checks a file from its bytes and converts a Word or Excel file to PDF.
/// This does no locking: callers that hold locks convert first by calling
/// this before they lock, then store with [`receive_prepared`]. Duplicate
/// detection for a converted file is by the original's hash (a plain
/// read), so the same file sent twice is not converted again. The
/// converter must be configured even in preview, so a preview never
/// succeeds where the commit must fail; the conversion itself is an
/// effect outside the database, so a preview skips it and files a
/// placeholder PDF in the rolled-back transaction.
pub(super) async fn prepare_file(
    cx: &mut Cx<'_>,
    bytes: Vec<u8>,
    filename: &str,
) -> Result<Box<Prepared>, PrepareError> {
    if bytes.is_empty() {
        return Err(PrepareError::Invalid(
            rules::DocumentError::Empty.to_string(),
        ));
    }
    if bytes.len() > rules::MAX_BYTES {
        return Err(PrepareError::Invalid(
            rules::DocumentError::TooLarge(bytes.len()).to_string(),
        ));
    }
    match rules::sniff_office(&bytes) {
        Some(rules::Office::Refused(refusal)) => {
            Err(PrepareError::Invalid(refusal.message().into()))
        }
        Some(rules::Office::Convertible(office)) => {
            // Checked before the preview branch: no converter, no preview.
            if cx.office_converter.is_none() {
                return Err(PrepareError::Invalid(
                    crate::convert::ConvertError::NotConfigured.to_string(),
                ));
            }
            let sha256 = hex::encode(Sha256::digest(&bytes));
            if let Some(existing) = store::document_by_original_hash(&mut cx.tx, &sha256).await? {
                return Err(PrepareError::AlreadyHere(Box::new(existing)));
            }
            let pdf = if cx.preview {
                b"%PDF-1.4\n%%EOF\n".to_vec()
            } else {
                // This call is made inside the command's transaction,
                // which is why it is bounded so tightly: the remote
                // backend allows at most two calls at once with a
                // 30-second wait, and the whole exchange (store,
                // convert, read back, delete) gives up well under
                // two minutes, so an open transaction cannot hold a
                // pool connection (of ten) for longer than that.
                // Callers convert before taking their row locks, and
                // the duplicate check above is a plain read.
                let ctx = crate::convert::ConvertContext {
                    org_id: cx.org,
                    storage: cx.storage().ok(),
                };
                match cx
                    .converter()
                    .map_err(|e| PrepareError::Invalid(e.to_string()))?
                    .convert_with_context(&ctx, &bytes, office)
                    .await
                {
                    Ok(pdf) => pdf,
                    Err(error) => return Err(PrepareError::Conversion(error)),
                }
            };
            Ok(Box::new(Prepared {
                bytes: pdf,
                kind: rules::Kind::Pdf,
                filename: rules::pdf_filename(filename),
                original: Some(Original {
                    kind: office,
                    sha256,
                    filename: filename.to_owned(),
                    size_bytes: bytes.len() as i64,
                    bytes,
                }),
            }))
        }
        None => {
            let kind = rules::check(&bytes).map_err(|e| PrepareError::Invalid(e.to_string()))?;
            Ok(Box::new(Prepared {
                bytes,
                kind,
                filename: filename.to_owned(),
                original: None,
            }))
        }
    }
}

/// Stores a checked file and puts it in the inbox, unless this organization
/// already has it. `email_id` is set for an email attachment.
pub(super) async fn receive(
    cx: &mut Cx<'_>,
    bytes: Vec<u8>,
    filename: &str,
    email_id: Option<Uuid>,
) -> Result<Received, CommandError> {
    let origin = email_id.map_or(Origin::Upload, Origin::Email);
    receive_from(cx, bytes, filename, origin).await
}

/// [`receive`], for any origin.
pub(super) async fn receive_from(
    cx: &mut Cx<'_>,
    bytes: Vec<u8>,
    filename: &str,
    origin: Origin,
) -> Result<Received, CommandError> {
    let prepared = match prepare_file(cx, bytes, filename).await {
        Ok(p) => p,
        Err(PrepareError::AlreadyHere(existing)) => {
            return Ok(Received::AlreadyHere(*existing));
        }
        Err(e) => return Err(e.into()),
    };
    receive_prepared(cx, prepared, origin).await
}

/// Stores a prepared file and puts it in the inbox, unless this
/// organization already has it. A simultaneous upload of the same
/// original loses on the original hash's unique index and is answered
/// as already here, not an error.
pub(super) async fn receive_prepared(
    cx: &mut Cx<'_>,
    prepared: Box<Prepared>,
    origin: Origin,
) -> Result<Received, CommandError> {
    let storage = cx.storage()?;
    let Prepared {
        bytes,
        kind,
        filename,
        original,
    } = *prepared;
    let filename = filename.as_str();
    let sha = hex::encode(Sha256::digest(&bytes));
    if let Some(existing) = store::document_by_hash(&mut cx.tx, &sha).await? {
        return Ok(Received::AlreadyHere(existing));
    }
    let key = rules::storage_key(&cx.org.to_string(), &sha, kind);
    // The object is written before the row: a failed transaction leaves an
    // object nothing points at, and a retry writes the same key again.
    let size_bytes = bytes.len() as i64;
    let page_count = crate::page_count::count(bytes.clone(), kind)
        .await
        .map_or(0, |n| n as i32);
    if !cx.preview {
        storage.put(&key, bytes, kind.content_type()).await?;
        if let Some(original) = &original {
            let original_key =
                rules::original_storage_key(&cx.org.to_string(), &original.sha256, original.kind);
            storage
                .put(
                    &original_key,
                    original.bytes.clone(),
                    original.kind.content_type(),
                )
                .await?;
        }
    }
    let email_id = match origin {
        Origin::Email(id) => Some(id),
        _ => None,
    };
    let new = NewDocument {
        sha256: &sha,
        content_type: kind.content_type(),
        size_bytes,
        filename,
        storage_key: &key,
        // A portal file is inserted as an upload and marked in the same
        // transaction, with its vendor and contact.
        source: if email_id.is_some() {
            "email"
        } else {
            "upload"
        },
        email_id,
        received_at: cx.now,
        created_by: &cx.actor.name,
        page_count: Some(page_count),
    };
    // The original is recorded in the same insert, so two simultaneous
    // uploads of one original cannot both land: the loser is already here.
    let inserted = match &original {
        Some(original) => {
            store::insert_document_with_original(
                &mut cx.tx,
                cx.org,
                &new,
                &store::NewOriginal {
                    kind: original.kind.as_str(),
                    sha256: &original.sha256,
                    filename: &original.filename,
                    size_bytes: original.size_bytes,
                },
            )
            .await?
        }
        None => store::insert_document(&mut cx.tx, cx.org, &new).await?,
    };
    let Some(mut doc) = inserted else {
        if let Some(existing) = store::document_by_hash(&mut cx.tx, &sha).await? {
            return Ok(Received::AlreadyHere(existing));
        }
        if let Some(original) = &original
            && let Some(existing) =
                store::document_by_original_hash(&mut cx.tx, &original.sha256).await?
        {
            return Ok(Received::AlreadyHere(existing));
        }
        return Err(anyhow::anyhow!("document {sha} conflicted but can't be read").into());
    };
    if let Origin::Portal { vendor, contact } = origin {
        doc = store::mark_portal_document(&mut cx.tx, doc.id, vendor, contact).await?;
    }
    let source = origin.source();
    let mut payload = json!({ "document_id": doc.id, "filename": doc.filename, "source": source, "email_id": email_id, "size_bytes": doc.size_bytes });
    if let Some(original) = &original {
        payload["converted_from"] = json!(original.kind.as_str());
        payload["original_filename"] = json!(original.filename);
        payload["original_sha256"] = json!(original.sha256);
        payload["original_size_bytes"] = json!(original.size_bytes);
    }
    if let Origin::Portal { vendor, contact } = origin {
        payload["vendor_id"] = json!(vendor);
        payload["contact_id"] = json!(contact);
    }
    cx.emit("document.received", doc.id, payload).await?;
    Ok(Received::New(doc))
}

fn already_here(existing: &store::Document) -> CommandError {
    CommandError::Conflict(format!(
        "this exact file is already here: {}",
        where_is(existing)
    ))
}

/// "document X (name.pdf), filed with bill Y"
pub(super) fn where_is(existing: &store::Document) -> String {
    let place = match (
        existing.status.as_str(),
        existing.bill_id,
        existing.credit_id,
        existing.receipt_charge_id,
    ) {
        ("filed", Some(bill), _, _) => format!("filed with bill {bill}"),
        ("filed", _, Some(credit), _) => format!("filed with credit {credit}"),
        ("filed", _, _, Some(charge)) => format!("filed as receipt for charge {charge}"),
        ("split", _, _, _) => "split into other documents".to_owned(),
        ("supporting", _, _, _) => "filed as a supporting document".to_owned(),
        ("vendor_document", _, _, _) => "filed as a vendor document".to_owned(),
        ("merged", _, _, _) => format!(
            "merged into document {}",
            existing.merged_into.expect("merged document has a target")
        ),
        (status, _, _, _) => format!("in {status}"),
    };
    format!("document {} ({}), {place}", existing.id, existing.filename)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct List {
    status: Option<String>,
    #[serde(default)]
    source: Option<String>,
    limit: Option<i64>,
}

pub async fn list(cx: &mut Cx<'_>, input: List) -> Result<Value, CommandError> {
    let status = input.status.unwrap_or_else(|| "inbox".into());
    if !["inbox", "filed", "trashed", "split", "supporting", "merged"].contains(&status.as_str()) {
        return Err(CommandError::Invalid(
            "status is inbox, filed, trashed, supporting, merged or split".into(),
        ));
    }
    if let Some(source) = input.source.as_deref()
        && !["upload", "email", "portal"].contains(&source)
    {
        return Err(CommandError::Invalid(
            "source is upload, email or portal".into(),
        ));
    }
    let limit = input.limit.unwrap_or(100).clamp(1, 500);
    let docs = store::list_documents(&mut cx.tx, &status, input.source.as_deref(), limit).await?;
    let sources: Vec<Uuid> = docs.iter().filter_map(|d| d.derived_from).collect();
    let names = store::document_filenames(&mut cx.tx, &sources).await?;
    let ids: Vec<Uuid> = docs.iter().map(|d| d.id).collect();
    let credits = store::credits::for_documents(&mut cx.tx, &ids).await?;
    let readings = store::latest_extractions(&mut cx.tx, &ids).await?;
    let arrangements = store::latest_arrangements(&mut cx.tx, &ids).await?;
    let documents: Vec<Value> = docs
        .iter()
        .map(|d| {
            let mut v = json!(d);
            v["recorded_credits"] = json!(credits.iter().filter(|c| c.document_id == d.id).collect::<Vec<_>>());
            let arrangement = arrangements.iter().find(|a| a.document_id == d.id);
            v["version"] = json!(arrangement.map_or(0, |a| a.version));
            v["split_from"] = split_from(d, &names);
            v["reading"] = readings
                .iter()
                .find(|r| r.document_id == d.id)
                .map_or(Value::Null, super::extract::glance);
            let cover = arrangement
                .and_then(|a| a.pages.iter().find(|p| !p.hidden).copied())
                .unwrap_or(PageRef {
                    source: None,
                    page: 1,
                    rotation: 0,
                    hidden: false,
                });
            // The first page a person would see, for a thumbnail
            // (GET /api/documents/{id}/cover?page=).
            v["cover"] = json!({ "page": cover.source.map_or(cover.page, |s|s.page), "document_id":cover.source.map(|s|s.document_id).unwrap_or(d.id), "rotation": cover.rotation });
            v
        })
        .collect();
    Ok(json!({ "documents": documents }))
}

/// `{id, filename}` of the document this one was split from, or null.
fn split_from(doc: &store::Document, names: &[(Uuid, String)]) -> Value {
    match doc.derived_from {
        Some(id) => json!({
            "id": id,
            "filename": names.iter().find(|(n, _)| *n == id).map(|(_, f)| f),
        }),
        None => Value::Null,
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Get {
    document_id: Uuid,
}

pub async fn get(cx: &mut Cx<'_>, input: Get) -> Result<Value, CommandError> {
    let doc = store::get_document(&mut cx.tx, input.document_id)
        .await?
        .ok_or(CommandError::NotFound("document"))?;
    detail(cx, doc).await
}

/// The document, its pages, every reading and its history.
pub(super) async fn detail(cx: &mut Cx<'_>, doc: store::Document) -> Result<Value, CommandError> {
    let url = cx.storage()?.download_url(&doc.storage_key);
    let count = page_count(cx, &doc).await?;
    let versions = store::document_arrangements(&mut cx.tx, doc.id).await?;
    let version = versions.first().map_or(0, |a| a.version);
    let locked = lock(cx, &doc).await?;
    let extraction_rows = store::document_extractions(&mut cx.tx, doc.id).await?;
    // Ownership and suggestions are current at review time, including for a
    // saved review pinned to an older reading. Fetch the company directory once.
    let mut candidates = None;
    let mut org_name: Option<String> = None;
    let mut extractions = Vec::with_capacity(extraction_rows.len());
    for row in &extraction_rows {
        let mut summary = super::extract::summary(row);
        let account = row
            .draft
            .as_ref()
            .and_then(|d| d["account_number"].as_str());
        let printed_name = row
            .draft
            .as_ref()
            .and_then(|d| d["vendor_name"].as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let vendor_unmatched =
            row.vendor_match.as_ref().and_then(|m| m["result"].as_str()) != Some("matched");
        let new_name = summary["new_vendor"]["name"].as_str();
        if doc.status == "inbox"
            && (account.is_some()
                || new_name.is_some()
                || (vendor_unmatched && printed_name.is_some()))
        {
            let vendors = match &candidates {
                Some(vendors) => vendors,
                None => candidates.insert(store::vendor_candidates(&mut cx.tx).await?),
            };
            if let Some(name) = new_name {
                let mut suggestions: Vec<_> = vendors
                    .iter()
                    .filter(|v| payvy_domain::extraction::suggests_existing_vendor(name, &v.name))
                    .collect();
                suggestions.sort_by_key(|v| {
                    (
                        std::cmp::Reverse(payvy_domain::extraction::name_key(&v.name).len()),
                        &v.name,
                        v.id,
                    )
                });
                summary["suggested_vendors"] = json!(
                    suggestions
                        .iter()
                        .map(|v| json!({"id": v.id, "name": v.name}))
                        .collect::<Vec<_>>()
                );
            }
            if let Some(number) = account {
                let key = payvy_domain::bills::invoice_key(number);
                if !key.is_empty() {
                    summary["account_owners"] = json!(
                        vendors
                            .iter()
                            .filter(|v| v.has_account_key(&key))
                            .map(|v| json!({"id": v.id, "name": v.name}))
                            .collect::<Vec<_>>()
                    );
                }
            }
            if vendor_unmatched && let Some(printed) = printed_name {
                let company = match &org_name {
                    Some(n) => n.as_str(),
                    None => org_name
                        .insert(
                            store::organization(&mut cx.tx, cx.org)
                                .await?
                                .map(|o| o.name)
                                .unwrap_or_default(),
                        )
                        .as_str(),
                };
                match payvy_domain::vendor_markers::validate_marker(printed, company) {
                    Ok(key) => {
                        let owner = match store::live_vendor_marker_by_key(&mut cx.tx, &key).await?
                        {
                            Some(m) => {
                                let name = vendors
                                    .iter()
                                    .find(|v| v.id == m.vendor_id)
                                    .map(|v| v.name.clone())
                                    .unwrap_or_else(|| m.vendor_id.to_string());
                                Some(json!({ "id": m.vendor_id, "name": name }))
                            }
                            None => None,
                        };
                        summary["printed_name_marker"] = json!({
                            "quote": printed,
                            "valid": true,
                            "owner": owner,
                        });
                    }
                    Err(reason) => {
                        summary["printed_name_marker"] = json!({
                            "quote": printed,
                            "valid": false,
                            "invalid_reason": reason,
                            "owner": null,
                        });
                    }
                }
            }
        }
        summary["out_of_date"] = json!(row.arrangement_version < version);
        summary["carried_balance"] =
            json!(super::extract::extraction_carried_balance(cx, row, doc.bill_id).await?);
        extractions.push(summary);
    }
    let history = store::list_events(&mut cx.tx, Some(doc.id), 200).await?;
    let sources: Vec<Uuid> = doc.derived_from.into_iter().collect();
    let names = store::document_filenames(&mut cx.tx, &sources).await?;
    let mut split_into = Vec::new();
    for part in store::derived_documents(&mut cx.tx, doc.id).await? {
        let pages: Vec<u32> = current_arrangement(cx, part.id)
            .await?
            .map(|a| a.pages.iter().map(|p| p.page).collect())
            .unwrap_or_default();
        split_into.push((pages, part));
    }
    // In page order; a part given back (no pages) last.
    split_into.sort_by_key(|(pages, _)| pages.first().copied().unwrap_or(u32::MAX));
    let split_into: Vec<Value> = split_into
        .into_iter()
        .map(|(pages, part)| {
            json!({ "id": part.id, "filename": part.filename, "status": part.status,
                    "bill_id": part.bill_id, "pages": pages })
        })
        .collect();
    let current_arrangement = arranged(versions.first(), count);
    let sources = source_files(cx, &doc, current_arrangement.as_deref(), true).await?;
    let can_unmerge = super::document_merge::can_undo(cx, &doc, &versions, count).await?;
    let effective_page_kinds = latest_page_kinds(current_arrangement.as_deref(), &extraction_rows);
    let rule_hidden = rule_hidden_pages(current_arrangement.as_deref(), &history);
    let pages = json!({
        "sources":sources,
        "count": count,
        "version": version,
        "arrangement_id": versions.first().map(|a| a.id),
        "arrangement": current_arrangement,
        "locked": locked.is_some(),
        "locked_reason": locked,
        "versions": versions,
        "page_kinds": effective_page_kinds,
        "rule_hidden": rule_hidden,
    });
    let bill_batch = super::bill_batches::latest(cx, doc.id).await?;
    let mut document = json!(&doc);
    document["recorded_credits"] =
        json!(store::credits::for_documents(&mut cx.tx, &[doc.id]).await?);
    // Uploaded through the vendor portal: who sent it, and the PO number
    // they typed (a matching hint only).
    if doc.source == "portal" {
        document["portal"] = json!(store::portal_uploads::origin(&mut cx.tx, doc.id).await?);
    }
    // Converted from Word or Excel: the kept original, downloaded through
    // the document file route (same authorization as the PDF).
    if let Some(kind) = doc
        .original_kind
        .as_deref()
        .and_then(rules::OfficeKind::from_stored)
    {
        document["converted_from"] = json!(kind.label());
        document["original_download_url"] =
            json!(format!("/api/documents/{}/file?original=1", doc.id));
    }
    Ok(
        json!({ "document": document, "supports_bill_id": store::supporting_documents::bill_for(&mut cx.tx,doc.id).await?, "receipt_for_charge_id": doc.receipt_charge_id, "download_url": url, "download_url_expires_in_seconds": 900,
               "pages": pages, "extractions": extractions, "history": history,
               "split_from": split_from(&doc, &names), "split_into": split_into,
               "can_unmerge":can_unmerge,"bill_batch": bill_batch }),
    )
}

/// Original files named by a multi-file view. Reads use the same tenant scope as the document.
async fn source_files(
    cx: &mut Cx<'_>,
    doc: &store::Document,
    pages: Option<&[PageRef]>,
    downloads: bool,
) -> Result<Value, CommandError> {
    let mut ids: Vec<_> = pages
        .iter()
        .flat_map(|ps| ps.iter())
        .filter_map(|p| p.source.map(|s| s.document_id))
        .collect();
    let mut files = serde_json::Map::new();
    if !ids.is_empty() {
        ids.push(doc.id);
        for d in store::page_sources(&mut cx.tx, &ids).await? {
            let mut file = json!({"filename":d.filename,"content_type":d.content_type});
            if downloads {
                file["download_url"] = json!(cx.storage()?.download_url(&d.storage_key));
            }
            files.insert(d.id.to_string(), file);
        }
    }
    Ok(Value::Object(files))
}

/// The pages as an arrangement shows them; the original's when there is
/// none. None when the page count isn't known.
/// A document split from another always has an arrangement (its first
/// version is its pages), so the fallback applies to originals only.
pub(super) fn arranged(current: Option<&Arrangement>, count: Option<u32>) -> Option<Vec<PageRef>> {
    match current {
        Some(a) => Some(a.pages.clone()),
        None => count.map(pages::original),
    }
}

/// How many pages the original has: counted at upload, or now for a
/// document from before page counts (then kept). None when the file can't
/// be read as a PDF, or can't be fetched right now.
pub(super) async fn page_count(
    cx: &mut Cx<'_>,
    doc: &store::Document,
) -> Result<Option<u32>, CommandError> {
    if let Some(n) = doc.page_count {
        return Ok(u32::try_from(n).ok().filter(|n| *n > 0));
    }
    let Ok(storage) = cx.storage() else {
        return Ok(None);
    };
    let bytes = match storage.get(&doc.storage_key).await {
        Ok(bytes) => bytes,
        Err(e) => {
            tracing::warn!(document = %doc.id, "couldn't fetch the file to count its pages: {e:#}");
            return Ok(None);
        }
    };
    let Ok(kind) = rules::check(&bytes) else {
        return Ok(None);
    };
    let count = crate::page_count::count(bytes, kind).await;
    store::set_page_count(&mut cx.tx, doc.id, count.map_or(0, |n| n as i32)).await?;
    Ok(count)
}

/// For each page in the document's current arrangement, returns its kind from
/// the most recent `read` extraction of this document that classified that
/// page. Survives Hide -> Read again where the latest reading only saw the
/// remaining visible pages.
fn latest_page_kinds(
    arrangement: Option<&[PageRef]>,
    extractions: &[store::Extraction],
) -> Vec<PageClassification> {
    let Some(arrangement) = arrangement else {
        return Vec::new();
    };
    let parsed: Vec<Vec<PageClassification>> = extractions
        .iter()
        .filter(|e| e.status == "read")
        .filter_map(|e| {
            e.page_kinds
                .as_ref()
                .and_then(|v| serde_json::from_value::<Vec<PageClassification>>(v.clone()).ok())
        })
        .collect();
    let mut out = Vec::new();
    for p in arrangement {
        for kinds in &parsed {
            if let Some(found) = kinds.iter().find(|k| k.page == p.page) {
                out.push(*found);
                break;
            }
        }
    }
    out
}

/// Currently hidden pages whose most recent hide came from a vendor page rule.
pub(super) fn rule_hidden_pages(
    arrangement: Option<&[PageRef]>,
    history: &[store::Event],
) -> Vec<Value> {
    let Some(arrangement) = arrangement else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for p in arrangement.iter().filter(|p| p.hidden) {
        // History is newest first; the most recent `hidden` change for this
        // page determines whether it is currently hidden by a rule or by hand.
        for ev in history {
            if ev.kind == "document.merged"
                && let Some(entry) = ev.payload["rule_hidden"].as_array().and_then(|entries| {
                    entries
                        .iter()
                        .find(|entry| entry["page"].as_u64() == Some(u64::from(p.page)))
                })
            {
                out.push(entry.clone());
                break;
            }
            if ev.kind != "document.arranged" {
                continue;
            }
            let hid_this = ev.payload["changes"].as_array().is_some_and(|changes| {
                changes.iter().any(|c| {
                    c["change"].as_str() == Some("hidden")
                        && c["page"].as_u64() == Some(u64::from(p.page))
                })
            });
            if !hid_this {
                continue;
            }
            if let Some(rules) = ev.payload["page_rules"].as_array() {
                for r in rules {
                    let matched = r["pages"]
                        .as_array()
                        .is_some_and(|ps| ps.iter().any(|n| n.as_u64() == Some(u64::from(p.page))));
                    if matched {
                        out.push(json!({
                            "page": p.page,
                            "page_kind": r["page_kind"],
                            "rule_id": r["rule_id"],
                        }));
                        break;
                    }
                }
            }
            break;
        }
    }
    out
}

/// Why this document's pages can't change, if they can't. A filed
/// document's pages lock once its bill has any approval or is no longer
/// open: approvers approved what they saw.
pub(super) async fn lock(
    cx: &mut Cx<'_>,
    doc: &store::Document,
) -> Result<Option<String>, CommandError> {
    if let Some(credit) = doc.credit_id {
        return Ok(Some(format!("This document is filed with credit {credit}")));
    }
    if let Some(charge) = doc.receipt_charge_id {
        return Ok(Some(format!(
            "This document is filed as a receipt for charge {charge}"
        )));
    }
    if let Some(target) = doc.merged_into {
        return Ok(Some(format!(
            "Its pages were merged into document {target}"
        )));
    }
    if doc.status == "trashed" {
        return Ok(Some(
            "This document was set aside as not a bill, so its pages can't change".into(),
        ));
    }
    if doc.status == "split" {
        return Ok(Some(
            "This document has no pages left: they were moved to other documents".into(),
        ));
    }
    if doc.status == "vendor_document" {
        return Ok(Some(
            "This file is a vendor document, not an invoice".into(),
        ));
    }
    let Some(bill_id) = doc.bill_id else {
        return Ok(None);
    };
    let bill = store::get_bill(&mut cx.tx, bill_id).await?.ok_or_else(|| {
        anyhow::anyhow!("document {} is filed with missing bill {bill_id}", doc.id)
    })?;
    let (approvals, _) = store::facts(&mut cx.tx, &[bill.id]).await?;
    let approved = !approvals.is_empty() || bill.released_at.is_some() || bill.state == State::Paid;
    Ok(if approved {
        Some("Pages are locked after approval".into())
    } else if bill.state != State::Open {
        Some(format!(
            "Pages are locked: the bill is {}",
            bill.state.as_str()
        ))
    } else {
        None
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Arrange {
    document_id: Uuid,
    expected_version: i32,
    pages: Vec<PageRef>,
}

/// Sets the order, rotation and hidden pages of a document in one change,
/// as a new version of its arrangement. The file itself never changes.
pub async fn arrange(cx: &mut Cx<'_>, mut input: Arrange) -> Result<Value, CommandError> {
    let doc = store::get_document(&mut cx.tx, input.document_id)
        .await?
        .ok_or(CommandError::NotFound("document"))?;
    if let Some(reason) = lock(cx, &doc).await? {
        return Err(CommandError::Conflict(reason));
    }
    let count = page_count(cx, &doc).await?.ok_or_else(|| {
        CommandError::Conflict(
            "this file can't be read as a PDF, so its pages can't be arranged".into(),
        )
    })?;
    let versions = store::document_arrangements(&mut cx.tx, doc.id).await?;
    let current = versions.first();
    let version = current.map_or(0, |a| a.version);
    if input.expected_version != version {
        let by = current.map_or("", |a| a.created_by.as_str());
        return Err(CommandError::Conflict(format!(
            "the pages changed since version {}: {by} made version {version}. \
             Get the document again and make your change to that.",
            input.expected_version
        )));
    }
    let old = arranged(current, Some(count)).unwrap_or_default();
    pages::validate_within(&input.pages, &old, count)
        .map_err(|e| CommandError::Invalid(e.to_string()))?;
    for p in &mut input.pages {
        let source = old.iter().find(|c| c.page == p.page).and_then(|c| c.source);
        if p.source.is_some() && p.source != source {
            return Err(CommandError::Invalid(
                "A page’s original file and page number cannot change".into(),
            ));
        }
        p.source = source;
    }
    let changes = pages::changes(&old, &input.pages);
    if changes.is_empty() {
        return Err(CommandError::Conflict(
            "the pages are already arranged this way".into(),
        ));
    }
    let summary = pages::describe(&changes);
    let row = store::insert_arrangement(
        &mut cx.tx,
        cx.org,
        doc.id,
        version + 1,
        &input.pages,
        cx.now,
        &cx.actor.name,
    )
    .await?;
    let actor_kind = cx.actor.kind.as_str();
    cx.emit(
        "document.arranged",
        doc.id,
        json!({ "document_id": doc.id, "arrangement_id": row.id, "version": row.version,
                "previous_version": version, "changes": changes, "summary": summary,
                "actor_kind": actor_kind }),
    )
    .await?;
    // Not locked, so a bill it is filed with is open and unapproved: it
    // moves to the new version, on its own record.
    if let Some(bill_id) = doc.bill_id {
        store::pin_arrangement(&mut cx.tx, bill_id, row.id).await?;
        cx.emit(
            "bill.pages_arranged",
            bill_id,
            json!({ "bill_id": bill_id, "document_id": doc.id, "arrangement_id": row.id,
                    "version": row.version, "changes": changes, "summary": summary }),
        )
        .await?;
    }
    let doc = store::get_document(&mut cx.tx, doc.id)
        .await?
        .ok_or(CommandError::NotFound("document"))?;
    detail(cx, doc).await
}

/// The current arrangement of a document, for a bill to pin. None while it
/// is the original.
pub(super) async fn current_arrangement(
    cx: &mut Cx<'_>,
    document_id: Uuid,
) -> Result<Option<Arrangement>, CommandError> {
    Ok(store::document_arrangements(&mut cx.tx, document_id)
        .await?
        .into_iter()
        .next())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Trash {
    document_id: Uuid,
    reason: String,
}

pub async fn trash(cx: &mut Cx<'_>, input: Trash) -> Result<Value, CommandError> {
    let reason = text(Some(input.reason))
        .ok_or_else(|| CommandError::Invalid("reason can't be empty".into()))?;
    let doc = store::get_document(&mut cx.tx, input.document_id)
        .await?
        .ok_or(CommandError::NotFound("document"))?;
    if doc.status != "inbox" {
        return Err(CommandError::Conflict(format!(
            "this document is {}, not in the inbox",
            doc.status
        )));
    }
    store::trash_document(&mut cx.tx, doc.id, &reason).await?;
    cx.emit(
        "document.trashed",
        doc.id,
        json!({ "document_id": doc.id, "reason": reason }),
    )
    .await?;
    let doc = store::get_document(&mut cx.tx, doc.id)
        .await?
        .ok_or(CommandError::NotFound("document"))?;
    Ok(json!(doc))
}

/// The document a new bill is filed with: `document_id` itself, or, when
/// `pages` leaves out some of its visible pages, a new document of just
/// those, split from it. Pages naming every visible page file the whole
/// document. Returns the document and, after a split, where it came from.
pub(super) async fn for_bill(
    cx: &mut Cx<'_>,
    document_id: Uuid,
    pages: Option<&[u32]>,
    expected_version: Option<i32>,
    account_reading_version: Option<i32>,
) -> Result<(Uuid, Option<Uuid>), CommandError> {
    let doc = store::get_document(&mut cx.tx, document_id)
        .await?
        .ok_or(CommandError::NotFound("document"))?;
    if expected_version.is_some() || account_reading_version.is_some() {
        let version = current_arrangement(cx, doc.id)
            .await?
            .map_or(0, |a| a.version);
        if account_reading_version.is_some_and(|v| v != version) {
            return Err(CommandError::Invalid(
                "Read the current pages before remembering the account".into(),
            ));
        }
        if let Some(expected) = expected_version
            && version != expected
        {
            return Err(CommandError::Conflict(format!(
                "the pages changed since version {expected}: they are at version {version}. \
                 Get the document again."
            )));
        }
    }
    let Some(pages) = pages else {
        return Ok((doc.id, None));
    };
    if doc.status != "inbox" {
        // file_with_bill says why, as it does for a whole document.
        return Ok((doc.id, None));
    }
    let count = page_count(cx, &doc).await?;
    let current = current_arrangement(cx, doc.id).await?;
    let visible: Vec<u32> = arranged(current.as_ref(), count)
        .unwrap_or_default()
        .iter()
        .filter(|p| !p.hidden)
        .map(|p| p.page)
        .collect();
    if !visible.is_empty()
        && visible.iter().all(|v| pages.contains(v))
        && pages.len() == visible.len()
    {
        return Ok((doc.id, None));
    }
    if account_reading_version.is_some() {
        return Err(CommandError::Invalid(
            "A bill must include every visible page to remember the account".into(),
        ));
    }
    let parts = split_pages(cx, &doc, expected_version, &[pages.to_vec()]).await?;
    let part = parts
        .into_iter()
        .next()
        .ok_or_else(|| anyhow::anyhow!("a split of one group made no document"))?;
    Ok((part.id, Some(doc.id)))
}

/// Files an inbox document with a new bill. Called by `bill.create`.
pub(super) async fn file_with_bill(
    cx: &mut Cx<'_>,
    document_id: Uuid,
    bill_id: Uuid,
) -> Result<(), CommandError> {
    let doc = store::get_document(&mut cx.tx, document_id)
        .await?
        .ok_or(CommandError::NotFound("document"))?;
    if doc.status != "inbox" {
        return Err(CommandError::Conflict(match doc.bill_id {
            Some(b) => format!("document {} is already filed with bill {b}", doc.id),
            None => format!("document {} is {}, not in the inbox", doc.id, doc.status),
        }));
    }
    store::file_document(&mut cx.tx, doc.id, bill_id).await?;
    cx.emit(
        "document.filed",
        doc.id,
        json!({ "document_id": doc.id, "bill_id": bill_id }),
    )
    .await?;
    Ok(())
}

/// The arrangement a bill pinned, as `bill.get` shows it: its version and
/// pages (None while the page count isn't known).
pub(super) async fn pinned(
    cx: &mut Cx<'_>,
    doc: &store::Document,
    arrangement_id: Option<Uuid>,
) -> Result<Value, CommandError> {
    let count = page_count(cx, doc).await?;
    let row = match arrangement_id {
        Some(id) => Some(
            store::get_arrangement(&mut cx.tx, id)
                .await?
                .ok_or_else(|| anyhow::anyhow!("bill points at missing arrangement {id}"))?,
        ),
        None => None,
    };
    let pages = arranged(row.as_ref(), count);
    Ok(json!({
        "sources":source_files(cx,doc,pages.as_deref(),false).await?,
        "document_id": doc.id,
        "arrangement_id": arrangement_id,
        "version": row.as_ref().map_or(0, |a| a.version),
        "count": count,
        "pages": pages,
    }))
}

// ── Splitting ───────────────────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SplitInput {
    document_id: Uuid,
    expected_version: i32,
    groups: Vec<Vec<u32>>,
}

/// Moves groups of pages into new documents of their own, each a view of
/// the same original file. The rest stays with this document.
pub async fn split(cx: &mut Cx<'_>, input: SplitInput) -> Result<Value, CommandError> {
    let doc = store::get_document(&mut cx.tx, input.document_id)
        .await?
        .ok_or(CommandError::NotFound("document"))?;
    let parts = split_pages(cx, &doc, Some(input.expected_version), &input.groups).await?;
    let doc = store::get_document(&mut cx.tx, doc.id)
        .await?
        .ok_or(CommandError::NotFound("document"))?;
    let mut out = detail(cx, doc).await?;
    out["documents"] = json!(parts);
    Ok(out)
}

/// The split itself, shared by `document.split`, `bill.create` with pages
/// and the reader's split on the invoices it found. `doc` is locked by the
/// caller. Returns the new documents, in the order of `groups`.
pub(super) async fn split_pages(
    cx: &mut Cx<'_>,
    doc: &store::Document,
    expected_version: Option<i32>,
    groups: &[Vec<u32>],
) -> Result<Vec<store::Document>, CommandError> {
    if let Some(reason) = lock(cx, doc).await? {
        return Err(CommandError::Conflict(reason));
    }
    if doc.status == "supporting" {
        return Err(CommandError::Conflict(
            "Detach this supporting document before splitting its pages".into(),
        ));
    }
    let count = page_count(cx, doc).await?.ok_or_else(|| {
        CommandError::Conflict(
            "this file can't be read as a PDF, so its pages can't be split".into(),
        )
    })?;
    let versions = store::document_arrangements(&mut cx.tx, doc.id).await?;
    let current = versions.first();
    let version = current.map_or(0, |a| a.version);
    if let Some(expected) = expected_version
        && expected != version
    {
        let by = current.map_or("", |a| a.created_by.as_str());
        return Err(CommandError::Conflict(format!(
            "the pages changed since version {expected}: {by} made version {version}. \
             Get the document again and split that."
        )));
    }
    let old = arranged(current, Some(count)).unwrap_or_default();
    let split = pages::split(&old, groups).map_err(|e| CommandError::Invalid(e.to_string()))?;
    let left_visible = split.remaining.iter().any(|p| !p.hidden);
    if doc.bill_id.is_some() && !left_visible {
        return Err(CommandError::Conflict(
            "this document is filed with a bill, so it must keep a page to show".into(),
        ));
    }

    let moved: Vec<Vec<u32>> = split
        .parts
        .iter()
        .map(|part| part.iter().map(|p| p.page).collect())
        .collect();
    let summary = match moved.as_slice() {
        [one] => format!("split {} into a new document", pages::describe_pages(one)),
        many => {
            let each: Vec<String> = many.iter().map(|m| pages::describe_pages(m)).collect();
            format!(
                "split {} into {} new documents",
                join_words(&each),
                many.len()
            )
        }
    };
    let row = store::insert_arrangement(
        &mut cx.tx,
        cx.org,
        doc.id,
        version + 1,
        &split.remaining,
        cx.now,
        &cx.actor.name,
    )
    .await?;

    let restored = super::extract::pages_restored_by_person(cx, doc.id).await?;
    let mut created = Vec::with_capacity(split.parts.len());
    for (part, numbers) in split.parts.iter().zip(&moved) {
        let filename = pages::part_filename(&doc.filename, numbers);
        let new = store::insert_derived_document(
            &mut cx.tx,
            cx.org,
            doc,
            &filename,
            &cx.actor.name,
            Some(count as i32),
        )
        .await?;
        let first =
            store::insert_arrangement(&mut cx.tx, cx.org, new.id, 1, part, cx.now, &cx.actor.name)
                .await?;
        cx.emit(
            "document.split_from",
            new.id,
            json!({ "document_id": new.id, "source_id": doc.id, "source_filename": doc.filename,
                    "pages": numbers, "restored_pages": numbers.iter().filter(|p| restored.contains(p)).collect::<Vec<_>>(), "arrangement_id": first.id,
                    "summary": format!("split this from {} ({})", doc.filename, pages::describe_pages(numbers)) }),
        )
        .await?;
        created.push(new);
    }
    let parts: Vec<Value> = created
        .iter()
        .zip(&moved)
        .map(|(d, m)| json!({ "document_id": d.id, "filename": d.filename, "pages": m }))
        .collect();
    cx.emit(
        "document.split",
        doc.id,
        json!({ "document_id": doc.id, "arrangement_id": row.id, "version": row.version,
                "previous_version": version, "parts": parts, "summary": summary }),
    )
    .await?;
    if !left_visible {
        store::set_split(&mut cx.tx, doc.id, true).await?;
    }
    // Not locked, so a bill this is filed with is open and unapproved: it
    // moves to the pages that stay, on its own record.
    if let Some(bill_id) = doc.bill_id {
        store::pin_arrangement(&mut cx.tx, bill_id, row.id).await?;
        cx.emit(
            "bill.pages_arranged",
            bill_id,
            json!({ "bill_id": bill_id, "document_id": doc.id, "arrangement_id": row.id,
                    "version": row.version, "summary": summary }),
        )
        .await?;
    }
    Ok(created)
}

/// "a, b and c"
fn join_words(parts: &[String]) -> String {
    match parts {
        [] => String::new(),
        [one] => one.clone(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Unsplit {
    document_id: Uuid,
}

/// Undoes a split: a document's pages go back to the document they were
/// split from, which comes back to To review if it had none left. Refused
/// once the split document is a bill or set aside, or when the pages it
/// would go back to are locked.
pub async fn unsplit(cx: &mut Cx<'_>, input: Unsplit) -> Result<Value, CommandError> {
    let doc = store::get_document(&mut cx.tx, input.document_id)
        .await?
        .ok_or(CommandError::NotFound("document"))?;
    let Some(source_id) = doc.derived_from else {
        return Err(CommandError::Invalid(
            "this document wasn't split from another, so there is nothing to undo".into(),
        ));
    };
    if doc.merged_into.is_some() || store::last_merge(&mut cx.tx, doc.id).await?.is_some() {
        return Err(CommandError::Conflict(
            "Undo the merge before undoing this split".into(),
        ));
    }
    if let Some(credit) = doc.credit_id {
        return Err(CommandError::Conflict(format!(
            "this document is filed with credit {credit}, so its pages stay with it"
        )));
    }
    if let Some(charge) = doc.receipt_charge_id {
        return Err(CommandError::Conflict(format!(
            "this document is filed as a receipt for charge {charge}; detach it first"
        )));
    }
    match (doc.status.as_str(), doc.bill_id) {
        (_, Some(bill)) => {
            return Err(CommandError::Conflict(format!(
                "this document is filed with bill {bill}, so its pages stay with it"
            )));
        }
        ("supporting", _) => {
            return Err(CommandError::Conflict(
                "Detach this supporting document before undoing its split".into(),
            ));
        }
        ("trashed", _) => {
            return Err(CommandError::Conflict(
                "this document was set aside as not a bill, so its pages stay with it".into(),
            ));
        }
        ("split", _) => {
            return Err(CommandError::Conflict(
                "this document has no pages left to give back".into(),
            ));
        }
        ("vendor_document", _) => {
            return Err(CommandError::Conflict(
                "this file is a vendor document".into(),
            ));
        }
        _ => {}
    }
    let source = store::get_document(&mut cx.tx, source_id)
        .await?
        .ok_or(CommandError::NotFound("document"))?;
    if source.status == "supporting" {
        return Err(CommandError::Conflict(
            "Detach the supporting document before returning pages to it".into(),
        ));
    }
    if source.status != "split"
        && let Some(reason) = lock(cx, &source).await?
    {
        return Err(CommandError::Conflict(format!(
            "{} can't take its pages back. {reason}",
            source.filename
        )));
    }
    let count = page_count(cx, &source).await?.ok_or_else(|| {
        anyhow::anyhow!(
            "document {} was split but its pages can't be counted",
            source.id
        )
    })?;
    let mine = current_arrangement(cx, doc.id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("split document {} has no pages", doc.id))?;
    let theirs = current_arrangement(cx, source.id).await?;
    let source_version = theirs.as_ref().map_or(0, |a| a.version);
    let old = arranged(theirs.as_ref(), Some(count)).unwrap_or_default();
    let back = pages::rejoin(&old, &mine.pages);
    let numbers: Vec<u32> = mine.pages.iter().map(|p| p.page).collect();
    let described = pages::describe_pages(&numbers);

    let row = store::insert_arrangement(
        &mut cx.tx,
        cx.org,
        source.id,
        source_version + 1,
        &back,
        cx.now,
        &cx.actor.name,
    )
    .await?;
    store::insert_arrangement(
        &mut cx.tx,
        cx.org,
        doc.id,
        mine.version + 1,
        &[],
        cx.now,
        &cx.actor.name,
    )
    .await?;
    store::set_split(&mut cx.tx, doc.id, true).await?;
    if source.status == "split" {
        store::set_split(&mut cx.tx, source.id, false).await?;
    }
    let restored = super::extract::pages_restored_by_person(cx, doc.id).await?;
    let summary = format!("took back {described} from {}", doc.filename);
    cx.emit(
        "document.unsplit",
        source.id,
        json!({ "document_id": source.id, "from_document_id": doc.id, "pages": numbers, "restored_pages":numbers.iter().filter(|p|restored.contains(p)).collect::<Vec<_>>(),
                "arrangement_id": row.id, "version": row.version, "previous_version": source_version,
                "summary": summary }),
    )
    .await?;
    cx.emit(
        "document.unsplit",
        doc.id,
        json!({ "document_id": doc.id, "to_document_id": source.id, "pages": numbers,
                "summary": format!("gave {described} back to {}", source.filename) }),
    )
    .await?;
    if let Some(bill_id) = source.bill_id {
        store::pin_arrangement(&mut cx.tx, bill_id, row.id).await?;
        cx.emit(
            "bill.pages_arranged",
            bill_id,
            json!({ "bill_id": bill_id, "document_id": source.id, "arrangement_id": row.id,
                    "version": row.version, "summary": summary }),
        )
        .await?;
    }
    let source = store::get_document(&mut cx.tx, source.id)
        .await?
        .ok_or(CommandError::NotFound("document"))?;
    detail(cx, source).await
}

/// The visible pages of a document in its order, when the model should
/// read only those: always for a split document, and for an original whose
/// pages were hidden or reordered. None to read the whole file as it is.
pub(super) async fn pages_to_read(
    cx: &mut Cx<'_>,
    doc: &store::Document,
) -> Result<(Vec<u32>, Option<Vec<u32>>), CommandError> {
    let count = page_count(cx, doc).await?;
    let current = current_arrangement(cx, doc.id).await?;
    let all: Vec<u32> = arranged(current.as_ref(), count)
        .unwrap_or_default()
        .iter()
        .map(|p| p.page)
        .collect();
    let visible: Vec<u32> = arranged(current.as_ref(), count)
        .unwrap_or_default()
        .iter()
        .filter(|p| !p.hidden)
        .map(|p| p.page)
        .collect();
    let whole: Vec<u32> = count.map_or_else(Vec::new, |n| (1..=n).collect());
    let hint = (count.is_some() && visible != whole).then_some(visible);
    Ok((all, hint))
}
