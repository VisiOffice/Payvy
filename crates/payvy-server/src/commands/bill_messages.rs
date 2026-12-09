//! Messages a person sends a vendor about a bill, and the notice that
//! tells the vendor one is waiting.
//!
//! The words live on `bill_messages`. The email does not: a notice is an
//! outbox row, and `deliver` builds a mail that names the company and the
//! invoice and links to the portal's sign-in page. Drafts stay on their
//! own table, which portal queries never read.

use std::collections::HashSet;

use crate::mailer::DeliveryFailure;
use chrono::Duration;
use payvy_store::{self as store};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use super::{CommandError, Cx};

fn not_offered() -> CommandError {
    CommandError::NotConfigured(
        "the vendor portal isn't available on this server (it needs PAYVY_PUBLIC_URL and outgoing email, and PAYVY_PORTAL not off)",
    )
}

/// Trimmed text, 1 to 4000 characters, stored as written. A null byte is
/// refused. Markup is kept as characters; nothing here interprets it.
fn message_body(raw: String) -> Result<String, CommandError> {
    if raw.contains('\0') {
        return Err(CommandError::Invalid(
            "a message cannot contain a null byte".into(),
        ));
    }
    let body = raw.trim().to_owned();
    let n = body.chars().count();
    if !(1..=4000).contains(&n) {
        return Err(CommandError::Invalid(
            "a message is 1 to 4000 characters".into(),
        ));
    }
    Ok(body)
}

fn document_ids(ids: Option<Vec<Uuid>>) -> Result<Vec<Uuid>, CommandError> {
    let ids = ids.unwrap_or_default();
    if ids.len() > 5 {
        return Err(CommandError::Invalid(
            "a message attaches at most 5 documents".into(),
        ));
    }
    let mut seen = HashSet::new();
    for id in &ids {
        if !seen.insert(*id) {
            return Err(CommandError::Invalid("a document is listed twice".into()));
        }
    }
    Ok(ids)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DraftInput {
    bill_id: Uuid,
    body: String,
}

pub async fn draft(cx: &mut Cx<'_>, input: DraftInput) -> Result<Value, CommandError> {
    let body = message_body(input.body)?;
    let bill = store::get_bill(&mut cx.tx, input.bill_id)
        .await?
        .ok_or(CommandError::NotFound("bill"))?;
    let wrote = store::bill_messages::save_draft(
        &mut cx.tx,
        cx.org,
        bill.id,
        &body,
        &cx.actor.name,
        cx.now,
    )
    .await?;
    if !wrote {
        return Err(CommandError::Conflict("the draft is unchanged".into()));
    }
    cx.emit(
        "bill.message_drafted",
        bill.id,
        json!({ "bill_id": bill.id, "body": body }),
    )
    .await?;
    let saved = store::bill_messages::draft(&mut cx.tx, bill.id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("draft for {} was not saved", bill.id))?;
    Ok(json!({ "draft": saved }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Send {
    bill_id: Uuid,
    body: String,
    #[serde(default)]
    document_ids: Option<Vec<Uuid>>,
}

/// Sends the words the vendor will see and queues one notice per contact
/// who can sign in. Does not call the mailer: delivery is the outbox.
pub async fn send(cx: &mut Cx<'_>, input: Send) -> Result<Value, CommandError> {
    let body = message_body(input.body)?;
    if cx.portal.is_none() || cx.auth.is_none() {
        return Err(not_offered());
    }
    if !store::portal::settings(&mut cx.tx, cx.org).await?.enabled {
        return Err(CommandError::Conflict(
            "the vendor portal is off: an Admin turns it on in Settings → Vendor portal".into(),
        ));
    }
    let bill = store::get_bill(&mut cx.tx, input.bill_id)
        .await?
        .ok_or(CommandError::NotFound("bill"))?;
    let docs = document_ids(input.document_ids)?;
    // The vendor can download what is attached, so only this bill's own
    // files qualify: its invoice copies and its supporting documents.
    for id in &docs {
        let doc = store::get_document(&mut cx.tx, *id)
            .await?
            .ok_or(CommandError::NotFound("document"))?;
        let on_bill = doc.bill_id == Some(bill.id)
            || store::supporting_documents::bill_for(&mut cx.tx, *id).await? == Some(bill.id);
        if !on_bill {
            return Err(CommandError::Invalid(
                "a message attaches only documents filed on this bill".into(),
            ));
        }
    }
    let message = store::bill_messages::insert_message(
        &mut cx.tx,
        cx.org,
        bill.id,
        "to_vendor",
        &body,
        &cx.actor.name,
        cx.now,
    )
    .await?;
    for id in &docs {
        store::bill_messages::link_document(&mut cx.tx, cx.org, message.id, *id, "file").await?;
    }
    store::bill_messages::delete_draft(&mut cx.tx, bill.id).await?;
    let notices =
        store::bill_messages::queue_notices(&mut cx.tx, cx.org, message.id, bill.vendor_id, cx.now)
            .await?;
    if notices.is_empty() {
        return Err(CommandError::Conflict(
            "no vendor contact can sign in to read a message".into(),
        ));
    }
    cx.emit(
        "bill.message_sent",
        bill.id,
        json!({ "bill_id": bill.id, "message_id": message.id, "body": body,
                "document_ids": docs, "notice_ids": notices }),
    )
    .await?;
    let attachments = store::bill_messages::attachments(&mut cx.tx, bill.id).await?;
    Ok(json!({
        "message": message_json(&message, &attachments, &[]),
        "notices": notices,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BillId {
    bill_id: Uuid,
}

pub async fn list(cx: &mut Cx<'_>, input: BillId) -> Result<Value, CommandError> {
    store::get_bill_read(&mut cx.tx, input.bill_id)
        .await?
        .ok_or(CommandError::NotFound("bill"))?;
    let messages = store::bill_messages::messages(&mut cx.tx, input.bill_id, 200).await?;
    let attachments = store::bill_messages::attachments(&mut cx.tx, input.bill_id).await?;
    let draft = store::bill_messages::draft(&mut cx.tx, input.bill_id).await?;
    let notices = store::bill_messages::notices(&mut cx.tx, input.bill_id, 50).await?;
    let names = store::bill_messages::contact_names(&mut cx.tx, input.bill_id).await?;
    let messages: Vec<Value> = messages
        .iter()
        .map(|message| message_json(message, &attachments, &names))
        .collect();
    Ok(json!({ "messages": messages, "draft": draft, "notices": notices }))
}

fn message_json(
    message: &store::bill_messages::Message,
    attachments: &[store::bill_messages::Attachment],
    contacts: &[(String, String)],
) -> Value {
    // A vendor contact acts under an id; the company reads a name.
    let author_name = contacts
        .iter()
        .find(|(actor, _)| *actor == message.author_actor)
        .map(|(_, name)| name.as_str());
    let files: Vec<Value> = attachments
        .iter()
        .filter(|file| file.message_id == message.id)
        .map(|file| json!({ "document_id": file.document_id, "filename": file.filename, "kind": file.kind }))
        .collect();
    json!({
        "id": message.id,
        "direction": message.direction,
        "body": message.body,
        "author_actor": message.author_actor,
        "author_name": author_name,
        "created_at": message.created_at,
        "attachments": files,
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Deliver {
    notice_id: Uuid,
}

async fn finish(
    cx: &mut Cx<'_>,
    notice: &store::bill_messages::NoticeLock,
    status: &str,
    reason: Option<&str>,
    retry: Option<chrono::DateTime<chrono::Utc>>,
) -> Result<Value, CommandError> {
    store::bill_messages::finish_notice(&mut cx.tx, notice.id, status, reason, (cx.clock)(), retry)
        .await?;
    cx.emit(
        "bill.message_delivery",
        notice.bill_id,
        json!({ "notice_id": notice.id, "message_id": notice.message_id,
                "status": status, "reason": reason }),
    )
    .await?;
    Ok(json!({ "notice_id": notice.id, "status": status, "reason": reason }))
}

/// Rechecks the portal and the contact, then sends the notice. The mail
/// function takes no message body, and this select does not load one.
pub async fn deliver(cx: &mut Cx<'_>, input: Deliver) -> Result<Value, CommandError> {
    let notice = store::bill_messages::lock_notice(&mut cx.tx, input.notice_id)
        .await?
        .ok_or(CommandError::NotFound("notice"))?;
    if notice.status == "sending" {
        if notice
            .attempted_at
            .is_some_and(|t| t + Duration::minutes(5) <= cx.now)
        {
            return finish(cx, &notice, "unknown", Some("interrupted_send"), None).await;
        }
        return Err(CommandError::Conflict(
            "message notice is already being delivered".into(),
        ));
    }
    if notice.status != "queued" || notice.next_attempt_at > cx.now {
        return Err(CommandError::Conflict(
            "message notice is not due for delivery".into(),
        ));
    }

    let enabled = store::portal::settings(&mut cx.tx, cx.org).await?.enabled;
    let contact_ok = notice.removed_at.is_none() && notice.portal_access;
    let cancel = if cx.portal.is_none() || cx.auth.is_none() {
        Some("portal_not_offered")
    } else if !enabled {
        Some("portal_off")
    } else if !contact_ok {
        Some("contact_gone")
    } else {
        None
    };
    if let Some(reason) = cancel {
        return finish(cx, &notice, "cancelled", Some(reason), None).await;
    }

    let (company, vendor, from_name, reply_to) =
        crate::portal::sender_details(&mut cx.tx, cx.org, notice.vendor_id).await?;
    let sign_in_page = cx.portal.expect("portal was checked").sign_in_page();
    let mail = crate::emails::portal_message_notice(&crate::emails::PortalMessageNotice {
        to: &notice.email,
        company: &company,
        vendor: &vendor,
        invoice_number: &notice.invoice_number,
        sign_in_page: &sign_in_page,
        from_name: &from_name,
        reply_to: reply_to.as_deref(),
    });
    if cx.preview {
        return Ok(json!({ "notice_id": notice.id, "subject": mail.subject, "would_send": true }));
    }
    store::bill_messages::claim_notice(&mut cx.tx, notice.id, cx.now).await?;
    cx.emit(
        "bill.message_sending",
        notice.bill_id,
        json!({ "notice_id": notice.id, "attempt": notice.attempts + 1 }),
    )
    .await?;
    let next = cx.store.begin(cx.org).await?;
    let previous = std::mem::replace(&mut cx.tx, next);
    previous.commit().await.map_err(anyhow::Error::from)?;
    let result = cx
        .auth
        .expect("auth was checked")
        .mailer
        .deliver(mail)
        .await;
    let current = store::bill_messages::lock_notice(&mut cx.tx, notice.id)
        .await?
        .ok_or(CommandError::NotFound("notice"))?;
    if current.status != "sending" {
        return Err(CommandError::Conflict(
            "delivery has already been settled".into(),
        ));
    }
    let (status, reason, retry) = match result {
        Ok(()) => (
            if cx.auth.expect("auth was checked").mailer.is_log() {
                "logged"
            } else {
                "sent"
            },
            None,
            None,
        ),
        Err(DeliveryFailure::RateLimited) if current.attempts < 5 => (
            "queued",
            Some("rate_limited"),
            Some((cx.clock)() + Duration::minutes(1_i64 << current.attempts)),
        ),
        Err(DeliveryFailure::RateLimited) => ("failed", Some("rate_limit_exhausted"), None),
        Err(DeliveryFailure::Refused) => ("failed", Some("provider_refused"), None),
        Err(DeliveryFailure::Uncertain) => ("unknown", Some("provider_uncertain"), None),
    };
    finish(cx, &current, status, reason, retry).await
}
