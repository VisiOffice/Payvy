//! What a vendor reads and writes on a bill's messages.
//!
//! Every read goes through the portal scope, which binds the company and
//! the vendor. The vendor's words are stored as text. A corrected invoice
//! is stacked with the bill's existing rules and is not the amount owed
//! until a person accepts it. A credit memo is a supporting file; it does
//! not record a credit.

use base64::Engine;
use chrono::Duration;
use payvy_domain::bills::State;
use payvy_domain::documents::{self as rules};
use payvy_domain::portal_upload;
use payvy_store::portal_uploads::{NewUpload, Outcome};
use payvy_store::{self as store};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::documents::{self, Origin, Received};
use super::portal_commands::enter;
use super::{CommandError, Cx};
use crate::scan::Verdict;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InvoiceId {
    id: Uuid,
}

pub async fn messages(cx: &mut Cx<'_>, input: InvoiceId) -> Result<Value, CommandError> {
    let scope = enter(cx).await?;
    let bill = scope
        .bill(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("invoice"))?;
    let rows = scope.messages(&mut cx.tx, bill.id, 200).await?;
    let files = scope.message_attachments(&mut cx.tx, bill.id).await?;
    // In a preview nobody is the vendor's contact, so no message is "yours",
    // even one this person wrote to the vendor.
    let mine = if scope.is_preview() {
        ""
    } else {
        cx.actor.name.as_str()
    };
    let messages: Vec<Value> = rows
        .iter()
        .map(|row| public_message(row, &files, mine))
        .collect();
    let mut out = json!({ "messages": messages });
    if let Some(dispute) = scope
        .vendor_disputes(&mut cx.tx, &[bill.id])
        .await?
        .into_iter()
        .next()
    {
        let mut shown = json!({ "withheld_cents": dispute.disputed_cents });
        if let Some(note) = dispute.vendor_note {
            shown["vendor_note"] = json!(note);
        }
        out["dispute"] = shown;
    }
    Ok(out)
}

fn public_message(
    row: &store::portal::PortalMessage,
    files: &[store::portal::PortalAttachment],
    mine: &str,
) -> Value {
    let attachments: Vec<Value> = files
        .iter()
        .filter(|file| file.message_id == row.id)
        .map(|file| json!({ "document_id": file.document_id, "filename": file.filename, "kind": file.kind }))
        .collect();
    json!({
        "id": row.id,
        "direction": row.direction,
        "body": row.body,
        "created_at": row.created_at,
        "yours": row.author_actor == mine,
        "attachments": attachments,
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AttachmentIn {
    filename: String,
    content_base64: String,
    kind: String,
}

struct ReadyFile {
    filename: String,
    bytes: Vec<u8>,
    kind: rules::Kind,
    label: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Reply {
    id: Uuid,
    body: String,
    #[serde(default)]
    attachments: Vec<AttachmentIn>,
}

/// Replies a vendor may write in 24 hours, across its invoices.
const REPLIES_PER_DAY: i64 = 50;

fn prepare(raw: Vec<AttachmentIn>) -> Result<Vec<ReadyFile>, CommandError> {
    if raw.len() > 3 {
        return Err(CommandError::Invalid(
            "a reply attaches at most 3 files".into(),
        ));
    }
    let corrected = raw
        .iter()
        .filter(|file| file.kind == "corrected_invoice")
        .count();
    if corrected > 1 {
        return Err(CommandError::Invalid(
            "a reply has at most one corrected invoice".into(),
        ));
    }
    let mut ready = Vec::with_capacity(raw.len());
    for file in raw {
        if !matches!(
            file.kind.as_str(),
            "file" | "credit_memo" | "corrected_invoice"
        ) {
            return Err(CommandError::Invalid(
                "kind is file, credit_memo or corrected_invoice".into(),
            ));
        }
        let name = file.filename.trim();
        if name.is_empty() || name.chars().count() > 200 {
            return Err(CommandError::Invalid(
                "a filename is 1 to 200 characters".into(),
            ));
        }
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(file.content_base64.trim())
            .map_err(|_| CommandError::Invalid("a file didn't arrive whole; try again".into()))?;
        let sniffed = rules::check(&bytes).map_err(|e| CommandError::Invalid(e.to_string()))?;
        ready.push(ReadyFile {
            filename: rules::clean_filename(name),
            bytes,
            kind: sniffed,
            label: file.kind,
        });
    }
    Ok(ready)
}

pub async fn reply(cx: &mut Cx<'_>, input: Reply) -> Result<Value, CommandError> {
    if input.body.contains('\0') {
        return Err(CommandError::Invalid(
            "a message cannot contain a null byte".into(),
        ));
    }
    let body = input.body.trim().to_owned();
    let n = body.chars().count();
    if !(1..=4000).contains(&n) {
        return Err(CommandError::Invalid(
            "a message is 1 to 4000 characters".into(),
        ));
    }
    let ready = prepare(input.attachments)?;
    let scope = enter(cx).await?;
    let bill = scope
        .bill(&mut cx.tx, input.id)
        .await?
        .ok_or(CommandError::NotFound("invoice"))?;
    // Locks the bill in this company. The scope check above is what keeps
    // another vendor's bill out: get_bill is organization-scoped only.
    let locked = store::get_bill(&mut cx.tx, bill.id)
        .await?
        .ok_or(CommandError::NotFound("invoice"))?;

    // Words are small, but they are a row and an event each.
    scope.lock_uploads(&mut cx.tx).await?;
    let written = scope
        .replies_since(&mut cx.tx, cx.now - Duration::hours(24))
        .await?;
    if written >= REPLIES_PER_DAY {
        return Err(CommandError::RateLimited(format!(
            "that's {REPLIES_PER_DAY} messages in a day; try again tomorrow"
        )));
    }

    // A file on a reply is a file from outside like any portal upload: the
    // company's switch, size limit, daily limit and malware scan all apply.
    let mut not_accepted: Vec<String> = Vec::new();
    let mut clean: Vec<ReadyFile> = Vec::with_capacity(ready.len());
    if !ready.is_empty() {
        // The same refusal bill.attach_document gives: nothing is filed on
        // a bill that is closed for good.
        if matches!(locked.state, State::Void | State::Rejected) {
            return Err(CommandError::Conflict(
                "this invoice is closed, so it takes no files; reply without one".into(),
            ));
        }
        let settings = scope.upload_settings(&mut cx.tx).await?;
        if !settings.accept_uploads {
            return Err(CommandError::Forbidden(
                "this company doesn't take files through the portal; reply without one".into(),
            ));
        }
        for file in &ready {
            portal_upload::check_size(file.bytes.len(), settings.max_mb)
                .map_err(CommandError::Invalid)?;
        }
        cx.storage()?;
        let used = scope
            .uploads_since(&mut cx.tx, cx.now - Duration::hours(24))
            .await?;
        if used + ready.len() as i64 > i64::from(settings.per_day) {
            return Err(CommandError::RateLimited(format!(
                "this company takes up to {} files a day from each vendor; try again tomorrow",
                settings.per_day
            )));
        }
        for file in ready {
            let verdict = match cx.scanner {
                Some(scanner) => scanner.scan(&file.bytes).await.map_err(|e| {
                    tracing::warn!(org = %cx.org, "portal reply scan: {e:#}");
                    CommandError::NotConfigured(
                        "the file couldn't be checked just now; try again later",
                    )
                })?,
                None => Verdict::Clean,
            };
            if let Verdict::Infected(signature) = verdict {
                // Kept out of storage and off the bill, recorded for the
                // company and counted against the daily limit, as
                // portal.upload does. The vendor is told only that it
                // wasn't accepted; the words still go.
                let size_bytes = file.bytes.len() as i64;
                let sha = hex::encode(Sha256::digest(&file.bytes));
                let row = scope
                    .record_upload(
                        &mut cx.tx,
                        &NewUpload {
                            document_id: None,
                            outcome: Outcome::Rejected,
                            filename: &file.filename,
                            size_bytes,
                            sha256: &sha,
                            po_number: None,
                            created_at: cx.now,
                        },
                    )
                    .await?;
                cx.emit(
                    "portal.uploaded",
                    scope.vendor_id(),
                    json!({ "upload_id": row.id, "outcome": "rejected", "filename": file.filename,
                            "size_bytes": size_bytes, "sha256": sha, "contact_id": scope.contact_id(),
                            "scan": signature, "bill_id": bill.id }),
                )
                .await?;
                not_accepted.push(file.filename);
            } else {
                clean.push(file);
            }
        }
    }

    let mut stored: Vec<(Uuid, String)> = Vec::with_capacity(clean.len());
    let mut corrected_received = false;
    for file in clean {
        let size_bytes = file.bytes.len() as i64;
        let sha = hex::encode(Sha256::digest(&file.bytes));
        let received = documents::receive_from(
            cx,
            file.bytes,
            file.kind,
            &file.filename,
            Origin::Portal {
                vendor: scope.vendor_id(),
                contact: scope.contact_id(),
            },
        )
        .await?;
        let (outcome, document_id) = match &received {
            Received::New(doc) => (Outcome::Received, doc.id),
            Received::AlreadyHere(existing) => (Outcome::Duplicate, existing.id),
        };
        // Counted against the vendor's daily limit like any other upload.
        scope
            .record_upload(
                &mut cx.tx,
                &NewUpload {
                    document_id: Some(document_id),
                    outcome,
                    filename: &file.filename,
                    size_bytes,
                    sha256: &sha,
                    po_number: None,
                    created_at: cx.now,
                },
            )
            .await?;
        let doc = match received {
            Received::New(doc) => doc,
            // The company has these exact bytes already. Nothing is filed a
            // second time and the reply still goes. The message links the
            // file only when this vendor sent the earlier copy, so a reply
            // never shows a vendor anything about someone else's document.
            Received::AlreadyHere(existing) => {
                if existing.portal_vendor_id == Some(scope.vendor_id())
                    && !stored.iter().any(|(id, _)| *id == existing.id)
                {
                    stored.push((existing.id, file.label));
                }
                continue;
            }
        };
        if file.label == "corrected_invoice" {
            // Read like any invoice that arrives: it stays in the inbox
            // with this vendor as the hint, the reader reads what it
            // prints, and a person files it. The same invoice number then
            // stacks on the bill as a revision under the existing rules.
            // Nothing the vendor typed becomes an amount.
            corrected_received = true;
        } else {
            // A file or a credit memo sits beside the bill. It is not a
            // credit, and it is not a new copy of the invoice.
            store::mark_supporting_upload(&mut cx.tx, doc.id).await?;
            let attached = store::supporting_documents::attach(
                &mut cx.tx,
                cx.org,
                bill.id,
                &doc,
                &cx.actor.name,
                cx.now,
                None,
            )
            .await?;
            if !attached {
                return Err(CommandError::Conflict(
                    "this file is already attached to this invoice".into(),
                ));
            }
            // Both sides of the filing, as bill.attach_document records them.
            cx.emit(
                "bill.document_attached",
                bill.id,
                json!({ "document_id": doc.id, "bill_id": bill.id, "filename": doc.filename, "note": null }),
            )
            .await?;
            cx.emit(
                "document.attached",
                doc.id,
                json!({ "document_id": doc.id, "supporting_bill_id": bill.id, "filename": doc.filename }),
            )
            .await?;
        }
        stored.push((doc.id, file.label));
    }

    let message_id = scope
        .insert_reply(&mut cx.tx, bill.id, &body, &cx.actor.name, cx.now)
        .await?
        .ok_or(CommandError::NotFound("invoice"))?;
    let mut attachments = Vec::with_capacity(stored.len());
    for (document_id, label) in &stored {
        store::bill_messages::link_document(&mut cx.tx, cx.org, message_id, *document_id, label)
            .await?;
        let filename = store::get_document(&mut cx.tx, *document_id)
            .await?
            .map(|doc| doc.filename)
            .unwrap_or_default();
        attachments
            .push(json!({ "document_id": document_id, "filename": filename, "kind": label }));
    }
    cx.emit(
        "bill.message_received",
        bill.id,
        json!({ "bill_id": bill.id, "message_id": message_id, "body": body,
                "attachments": attachments.iter().map(|file| json!({
                    "document_id": file["document_id"], "kind": file["kind"]
                })).collect::<Vec<_>>() }),
    )
    .await?;
    let mut out = json!({
        "message": {
            "id": message_id,
            "direction": "from_vendor",
            "body": body,
            "created_at": cx.now,
            "yours": true,
            "attachments": attachments,
        }
    });
    if corrected_received {
        out["corrected_invoice_received"] = json!(true);
    }
    if !not_accepted.is_empty() {
        out["not_accepted"] = json!(not_accepted);
    }
    Ok(out)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DocumentId {
    document_id: Uuid,
}

pub async fn attachment(cx: &mut Cx<'_>, input: DocumentId) -> Result<Value, CommandError> {
    let scope = enter(cx).await?;
    let file = scope
        .attachment(&mut cx.tx, input.document_id)
        .await?
        .ok_or(CommandError::NotFound("document"))?;
    let url = cx.storage()?.download_url(&file.storage_key);
    Ok(json!({
        "document_id": file.id,
        "filename": file.filename,
        "kind": file.kind,
        "download_url": url,
        "download_url_expires_in_seconds": 900,
    }))
}
