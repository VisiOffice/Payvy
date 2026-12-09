//! Invoices a vendor uploads through the portal (issue #182), and the
//! company's setting for them.
//!
//! An upload goes through the same intake as `document.upload` and email
//! (`documents::receive_from`): the type is read from the bytes, the file is
//! stored by content hash, and it lands in the inbox, where the reader reads
//! it and matches the vendor. The document records the vendor and the contact
//! who sent it (`source = 'portal'`); the vendor is a hint the reading is
//! checked against (`payvy_domain::portal_upload::hinted_match`), never a
//! match by itself. Nothing here makes a bill.
//!
//! Every read and write starts at `portal_commands::enter`, so it is bound
//! to the signed-in contact's company and vendor.

use std::collections::HashSet;

use base64::Engine;
use chrono::{DateTime, Duration, NaiveDate, Utc};
use payvy_domain::documents as rules;
use payvy_domain::portal_upload::{self, UploadStatus};
use payvy_store::portal::{self as store_portal, PortalScope};
use payvy_store::portal_uploads::{
    self as uploads_store, NewUpload, Outcome, PortalUpload, UploadSettings,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::documents::{Origin, PrepareError, Prepared, Received, prepare_file, receive_prepared};
use super::portal_commands::enter;
use super::{CommandError, Cx, Empty};
use crate::scan::Verdict;

/// The daily limit is over the last 24 hours, whatever the time zone.
const WINDOW_HOURS: i64 = 24;
const LIST: i64 = 100;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Upload {
    filename: String,
    content_base64: String,
    #[serde(default)]
    po_number: Option<String>,
}

/// What a vendor sees about an upload. Never the document, its reading, or
/// who else sent the same file.
#[derive(Serialize)]
struct PublicUpload {
    id: Uuid,
    filename: String,
    size_bytes: i64,
    uploaded_at: DateTime<Utc>,
    status: UploadStatus,
    label: &'static str,
    /// A duplicate: when the earlier copy from this vendor arrived.
    #[serde(skip_serializing_if = "Option::is_none")]
    received_on: Option<NaiveDate>,
    #[serde(skip_serializing_if = "Option::is_none")]
    po_number: Option<String>,
    /// The invoice in `portal.invoices` this upload is, once it shows there.
    #[serde(skip_serializing_if = "Option::is_none")]
    invoice_id: Option<Uuid>,
}

fn public(cx: &Cx<'_>, upload: PortalUpload, unbilled: &HashSet<Uuid>) -> PublicUpload {
    let (status, received_on) = match upload.outcome {
        Outcome::Received => (UploadStatus::Received, None),
        // The same file from another sender says nothing to this vendor:
        // the company has it, so it is received.
        Outcome::Duplicate => match upload.earlier_received_at {
            Some(at) => (UploadStatus::Duplicate, Some(cx.date_of(at))),
            None => (UploadStatus::Received, None),
        },
        Outcome::Rejected => (UploadStatus::NotAccepted, None),
    };
    let invoice_id = upload.bill_id.or_else(|| {
        upload
            .document_id
            .filter(|id| upload.outcome == Outcome::Received && unbilled.contains(id))
    });
    PublicUpload {
        id: upload.id,
        filename: upload.filename,
        size_bytes: upload.size_bytes,
        uploaded_at: upload.created_at,
        status,
        label: status.label(),
        received_on,
        po_number: upload.po_number,
        invoice_id,
    }
}

async fn shown_unbilled(
    cx: &mut Cx<'_>,
    scope: &PortalScope,
    only: Option<Uuid>,
) -> Result<HashSet<Uuid>, CommandError> {
    Ok(scope
        .unbilled(&mut cx.tx, only)
        .await?
        .into_iter()
        .map(|doc| doc.id)
        .collect())
}

/// `portal.upload`: a file from the signed-in contact, into the company's
/// inbox.
pub async fn upload(cx: &mut Cx<'_>, input: Upload) -> Result<Value, CommandError> {
    let scope = enter(cx).await?;
    let settings = scope.upload_settings(&mut cx.tx).await?;
    if !settings.accept_uploads {
        return Err(CommandError::Forbidden(
            "this company doesn't take invoices through the portal; send them the way you do now"
                .into(),
        ));
    }
    let po_number =
        portal_upload::po_number(input.po_number.as_deref()).map_err(CommandError::Invalid)?;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(input.content_base64.trim())
        .map_err(|_| CommandError::Invalid("the file didn't arrive whole; try again".into()))?;
    portal_upload::check_size(bytes.len(), settings.max_mb).map_err(CommandError::Invalid)?;
    let filename = rules::clean_filename(&input.filename);
    cx.storage()?;
    let sha = hex::encode(Sha256::digest(&bytes));
    let size_bytes = bytes.len() as i64;

    // The scan and any conversion run before the upload locks are taken:
    // a slow or hostile file must not hold them. The transaction is still
    // open during the conversion; no lock is.
    let mut infected: Option<String> = None;
    if let Some(scanner) = cx.scanner {
        let verdict = scanner.scan(&bytes).await.map_err(|e| {
            tracing::warn!(org = %cx.org, "portal upload scan: {e:#}");
            CommandError::NotConfigured("the file couldn't be checked just now; try again later")
        })?;
        if let Verdict::Infected(signature) = verdict {
            infected = Some(signature);
        }
    }
    // A failed, timed-out or over-limit conversion is recorded below as
    // not accepted, the way a file the scan refuses is.
    enum Ready {
        File(Box<Prepared>),
        AlreadyHere(Box<payvy_store::Document>),
        ConversionFailed(crate::convert::ConvertError),
    }
    let ready = if infected.is_some() {
        None
    } else {
        Some(match prepare_file(cx, bytes, &filename).await {
            Ok(p) => Ready::File(p),
            Err(PrepareError::AlreadyHere(existing)) => Ready::AlreadyHere(existing),
            // The converter being down or busy is not the file's
            // fault: nothing is filed, no not-accepted upload is
            // recorded and the daily limit is not charged.
            Err(PrepareError::Conversion(
                e
                @ (crate::convert::ConvertError::Unavailable | crate::convert::ConvertError::Busy),
            )) => return Err(CommandError::Invalid(e.to_string())),
            Err(PrepareError::Conversion(e)) => Ready::ConversionFailed(e),
            Err(e) => return Err(e.into()),
        })
    };

    scope.lock_uploads(&mut cx.tx).await?;
    let used = scope
        .uploads_since(&mut cx.tx, cx.now - Duration::hours(WINDOW_HOURS))
        .await?;
    if used >= i64::from(settings.per_day) {
        return Err(CommandError::RateLimited(format!(
            "this company takes up to {} files a day from each vendor; try again tomorrow",
            settings.per_day
        )));
    }

    // Kept out of storage and the inbox, and counted against the daily
    // limit. The company's record says why; the vendor is told only that
    // it wasn't accepted.
    let rejected_reason: Option<serde_json::Value> = match (&infected, &ready) {
        (Some(signature), _) => Some(json!({ "scan": signature })),
        // The remote converter scanned the file itself: recorded as a
        // scan refusal, without the scanner's signature (tool output).
        (_, Some(Ready::ConversionFailed(crate::convert::ConvertError::Infected))) => {
            Some(json!({ "scan": "infected" }))
        }
        (_, Some(Ready::ConversionFailed(e))) => Some(json!({ "conversion": e.to_string() })),
        _ => None,
    };
    if let Some(reason) = rejected_reason {
        let row = scope
            .record_upload(
                &mut cx.tx,
                &NewUpload {
                    document_id: None,
                    outcome: Outcome::Rejected,
                    filename: &filename,
                    size_bytes,
                    sha256: &sha,
                    po_number: po_number.as_deref(),
                    created_at: cx.now,
                },
            )
            .await?;
        let mut payload = json!({ "upload_id": row.id, "outcome": "rejected", "filename": filename,
                "size_bytes": size_bytes, "sha256": sha, "contact_id": scope.contact_id() });
        if let Some(scan) = reason.get("scan") {
            payload["scan"] = scan.clone();
        }
        if let Some(conversion) = reason.get("conversion") {
            payload["conversion"] = conversion.clone();
        }
        cx.emit("portal.uploaded", scope.vendor_id(), payload)
            .await?;
        let body = public(cx, row, &HashSet::new());
        return Ok(json!({ "upload": body }));
    }

    let origin = Origin::Portal {
        vendor: scope.vendor_id(),
        contact: scope.contact_id(),
    };
    let (outcome, document_id) = match ready {
        Some(Ready::File(prepared)) => match receive_prepared(cx, prepared, origin).await? {
            Received::New(doc) => (Outcome::Received, doc.id),
            Received::AlreadyHere(existing) => (Outcome::Duplicate, existing.id),
        },
        Some(Ready::AlreadyHere(existing)) => (Outcome::Duplicate, existing.id),
        _ => unreachable!("rejected files returned above"),
    };
    let row = scope
        .record_upload(
            &mut cx.tx,
            &NewUpload {
                document_id: Some(document_id),
                outcome,
                filename: &filename,
                size_bytes,
                sha256: &sha,
                po_number: po_number.as_deref(),
                created_at: cx.now,
            },
        )
        .await?;
    cx.emit(
        "portal.uploaded",
        scope.vendor_id(),
        json!({ "upload_id": row.id, "outcome": outcome.as_str(), "document_id": document_id,
                "filename": filename, "size_bytes": size_bytes, "po_number": po_number,
                "contact_id": scope.contact_id() }),
    )
    .await?;
    let unbilled = shown_unbilled(cx, &scope, Some(document_id)).await?;
    let body = public(cx, row, &unbilled);
    Ok(json!({ "upload": body }))
}

/// `portal.uploads`: this vendor's uploads and what the company takes.
pub async fn uploads(cx: &mut Cx<'_>, _: Empty) -> Result<Value, CommandError> {
    let scope = enter(cx).await?;
    let settings = scope.upload_settings(&mut cx.tx).await?;
    let used = scope
        .uploads_since(&mut cx.tx, cx.now - Duration::hours(WINDOW_HOURS))
        .await?;
    let rows = scope.uploads(&mut cx.tx, LIST).await?;
    let unbilled = shown_unbilled(cx, &scope, None).await?;
    let list: Vec<PublicUpload> = rows
        .into_iter()
        .map(|row| public(cx, row, &unbilled))
        .collect();
    Ok(json!({
        "accepting": settings.accept_uploads,
        "max_file_mb": settings.max_mb,
        "files_per_day": settings.per_day,
        "remaining_today": (i64::from(settings.per_day) - used).max(0),
        "office_converter_available": cx.office_converter.is_some(),
        "uploads": list,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Configure {
    accept_uploads: bool,
    #[serde(default)]
    max_file_mb: Option<i32>,
    #[serde(default)]
    files_per_day: Option<i32>,
}

/// `vendor_portal.configure_uploads`: an Admin's choice, person-only.
pub async fn configure(cx: &mut Cx<'_>, input: Configure) -> Result<Value, CommandError> {
    let max_limit = i32::try_from(rules::MAX_BYTES / (1024 * 1024)).unwrap_or(25);
    if input
        .max_file_mb
        .is_some_and(|mb| !(1..=max_limit).contains(&mb))
    {
        return Err(CommandError::Invalid(format!(
            "max_file_mb is 1 to {max_limit}"
        )));
    }
    if input.files_per_day.is_some_and(|n| !(1..=500).contains(&n)) {
        return Err(CommandError::Invalid("files_per_day is 1 to 500".into()));
    }
    store_portal::lock_settings(&mut cx.tx, cx.org, cx.now).await?;
    let old = uploads_store::settings(&mut cx.tx, cx.org).await?;
    let new = UploadSettings {
        accept_uploads: input.accept_uploads,
        max_mb: input.max_file_mb.unwrap_or(old.max_mb),
        per_day: input.files_per_day.unwrap_or(old.per_day),
    };
    if new == old {
        return Err(CommandError::Conflict(
            "portal upload settings are already the same".into(),
        ));
    }
    uploads_store::set_settings(&mut cx.tx, cx.org, new, cx.now, &cx.actor.name).await?;
    cx.emit(
        "vendor_portal.uploads_configured",
        cx.org,
        json!({ "from": old, "to": new }),
    )
    .await?;
    Ok(json!({ "uploads": new }))
}
