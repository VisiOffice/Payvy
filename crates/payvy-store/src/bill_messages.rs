//! Company-side reads and writes for messages on a bill.
//!
//! Portal reads do not live here. A vendor contact's queries are methods on
//! [`crate::portal::PortalScope`] and bind the vendor as well as the company.
//! Drafts are selected only by the functions below.

use crate::Tx;
use chrono::{DateTime, Utc};
use serde::Serialize;
use sqlx::{Row, postgres::PgRow};
use uuid::Uuid;

#[derive(Debug, Clone, Serialize)]
pub struct Message {
    pub id: Uuid,
    pub bill_id: Uuid,
    pub direction: String,
    pub body: String,
    pub author_actor: String,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Draft {
    pub bill_id: Uuid,
    pub body: String,
    pub author_actor: String,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Attachment {
    pub message_id: Uuid,
    pub document_id: Uuid,
    pub filename: String,
    pub kind: String,
}

/// A queued email about a message. The body is not a column of this row
/// and is not selected: the mail says a message is waiting, not what it says.
#[derive(Debug, Clone, Serialize)]
pub struct Notice {
    pub id: Uuid,
    pub message_id: Uuid,
    pub contact_id: Uuid,
    pub email: String,
    pub status: String,
    pub reason: Option<String>,
    pub attempts: i32,
    pub created_at: DateTime<Utc>,
}

/// The notice locked for delivery. No message body: the columns are the
/// bill, the contact, and the outbox state.
#[derive(Debug, Clone)]
pub struct NoticeLock {
    pub id: Uuid,
    pub message_id: Uuid,
    pub contact_id: Uuid,
    pub bill_id: Uuid,
    pub vendor_id: Uuid,
    pub invoice_number: String,
    pub status: String,
    pub attempts: i32,
    pub next_attempt_at: DateTime<Utc>,
    pub attempted_at: Option<DateTime<Utc>>,
    pub reason: Option<String>,
    pub email: String,
    pub portal_access: bool,
    pub removed_at: Option<DateTime<Utc>>,
}

fn message(r: &PgRow) -> Message {
    Message {
        id: r.get("id"),
        bill_id: r.get("bill_id"),
        direction: r.get("direction"),
        body: r.get("body"),
        author_actor: r.get("author_actor"),
        created_at: r.get("created_at"),
    }
}

/// The acting name and the display name of each contact of the bill's
/// vendor, removed ones included, so a reply can be shown with who wrote it.
pub async fn contact_names(tx: &mut Tx, bill_id: Uuid) -> anyhow::Result<Vec<(String, String)>> {
    let rows = sqlx::query(
        "SELECT 'vendor_contact:' || c.id::text AS actor, c.name
           FROM vendor_contacts c
           JOIN bills b ON b.vendor_id = c.vendor_id AND b.org_id = c.org_id
          WHERE b.id = $1",
    )
    .bind(bill_id)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows
        .iter()
        .map(|r| (r.get("actor"), r.get("name")))
        .collect())
}

/// True when the latest message on the bill was written to the vendor.
/// That is the open question behind "Needs your attention". Company-side:
/// the transaction is already limited to one organization.
pub async fn has_open_question(tx: &mut Tx, bill_id: Uuid) -> anyhow::Result<bool> {
    let open: bool = sqlx::query_scalar(
        "SELECT EXISTS (
            SELECT 1 FROM (
                SELECT direction FROM bill_messages
                 WHERE bill_id = $1
                 ORDER BY seq DESC
                 LIMIT 1
            ) latest
            WHERE direction = 'to_vendor'
        )",
    )
    .bind(bill_id)
    .fetch_one(&mut **tx)
    .await?;
    Ok(open)
}

/// Inserts or replaces the bill's draft. False when the trimmed body is
/// already the draft: the caller turns that into an error.
pub async fn save_draft(
    tx: &mut Tx,
    org: Uuid,
    bill_id: Uuid,
    body: &str,
    author: &str,
    now: DateTime<Utc>,
) -> anyhow::Result<bool> {
    let row = sqlx::query(
        "INSERT INTO bill_message_drafts (bill_id, org_id, body, author_actor, updated_at)
         VALUES ($1, $2, $3, $4, $5)
         ON CONFLICT (bill_id) DO UPDATE
            SET body = EXCLUDED.body,
                author_actor = EXCLUDED.author_actor,
                updated_at = EXCLUDED.updated_at
          WHERE bill_message_drafts.body IS DISTINCT FROM EXCLUDED.body
         RETURNING bill_id",
    )
    .bind(bill_id)
    .bind(org)
    .bind(body)
    .bind(author)
    .bind(now)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.is_some())
}

pub async fn draft(tx: &mut Tx, bill_id: Uuid) -> anyhow::Result<Option<Draft>> {
    let row = sqlx::query(
        "SELECT bill_id, body, author_actor, updated_at FROM bill_message_drafts WHERE bill_id = $1",
    )
    .bind(bill_id)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.map(|r| Draft {
        bill_id: r.get("bill_id"),
        body: r.get("body"),
        author_actor: r.get("author_actor"),
        updated_at: r.get("updated_at"),
    }))
}

pub async fn delete_draft(tx: &mut Tx, bill_id: Uuid) -> anyhow::Result<()> {
    sqlx::query("DELETE FROM bill_message_drafts WHERE bill_id = $1")
        .bind(bill_id)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

pub async fn insert_message(
    tx: &mut Tx,
    org: Uuid,
    bill_id: Uuid,
    direction: &str,
    body: &str,
    author: &str,
    now: DateTime<Utc>,
) -> anyhow::Result<Message> {
    let row = sqlx::query(
        "INSERT INTO bill_messages (id, org_id, bill_id, direction, body, author_actor, created_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7)
         RETURNING id, bill_id, direction, body, author_actor, created_at",
    )
    .bind(Uuid::new_v4())
    .bind(org)
    .bind(bill_id)
    .bind(direction)
    .bind(body)
    .bind(author)
    .bind(now)
    .fetch_one(&mut **tx)
    .await?;
    Ok(message(&row))
}

/// One notice per live contact who can sign in. Empty when none can:
/// the caller rolls the message back.
pub async fn queue_notices(
    tx: &mut Tx,
    org: Uuid,
    message_id: Uuid,
    vendor_id: Uuid,
    now: DateTime<Utc>,
) -> anyhow::Result<Vec<Uuid>> {
    let contacts: Vec<Uuid> = sqlx::query_scalar(
        "SELECT id FROM vendor_contacts
          WHERE org_id = $1 AND vendor_id = $2 AND removed_at IS NULL AND portal_access
          ORDER BY email, id",
    )
    .bind(org)
    .bind(vendor_id)
    .fetch_all(&mut **tx)
    .await?;
    let mut ids = Vec::with_capacity(contacts.len());
    for contact_id in contacts {
        let id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO bill_message_notices
                (id, org_id, message_id, contact_id, status, attempts, next_attempt_at, created_at)
             VALUES ($1, $2, $3, $4, 'queued', 0, $5, $5)",
        )
        .bind(id)
        .bind(org)
        .bind(message_id)
        .bind(contact_id)
        .bind(now)
        .execute(&mut **tx)
        .await?;
        ids.push(id);
    }
    Ok(ids)
}

pub async fn link_document(
    tx: &mut Tx,
    org: Uuid,
    message_id: Uuid,
    document_id: Uuid,
    kind: &str,
) -> anyhow::Result<()> {
    sqlx::query(
        "INSERT INTO bill_message_documents (id, org_id, message_id, document_id, kind)
         VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(Uuid::new_v4())
    .bind(org)
    .bind(message_id)
    .bind(document_id)
    .bind(kind)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

pub async fn messages(tx: &mut Tx, bill_id: Uuid, limit: i64) -> anyhow::Result<Vec<Message>> {
    let rows = sqlx::query(
        "SELECT id, bill_id, direction, body, author_actor, created_at
           FROM bill_messages
          WHERE bill_id = $1
          ORDER BY seq ASC
          LIMIT $2",
    )
    .bind(bill_id)
    .bind(limit)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.iter().map(message).collect())
}

pub async fn attachments(tx: &mut Tx, bill_id: Uuid) -> anyhow::Result<Vec<Attachment>> {
    let rows = sqlx::query(
        "SELECT a.message_id, a.document_id, a.kind, d.filename
           FROM bill_message_documents a
           JOIN bill_messages m ON m.id = a.message_id AND m.org_id = a.org_id
           JOIN documents d ON d.id = a.document_id AND d.org_id = a.org_id
          WHERE m.bill_id = $1
          ORDER BY a.id",
    )
    .bind(bill_id)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows
        .iter()
        .map(|r| Attachment {
            message_id: r.get("message_id"),
            document_id: r.get("document_id"),
            filename: r.get("filename"),
            kind: r.get("kind"),
        })
        .collect())
}

pub async fn notices(tx: &mut Tx, bill_id: Uuid, limit: i64) -> anyhow::Result<Vec<Notice>> {
    let rows = sqlx::query(
        "SELECT n.id, n.message_id, n.contact_id, c.email, n.status, n.reason, n.attempts, n.created_at
           FROM bill_message_notices n
           JOIN bill_messages m ON m.id = n.message_id AND m.org_id = n.org_id
           JOIN vendor_contacts c ON c.id = n.contact_id AND c.org_id = n.org_id
          WHERE m.bill_id = $1
          ORDER BY n.created_at DESC, n.id DESC
          LIMIT $2",
    )
    .bind(bill_id)
    .bind(limit)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows
        .iter()
        .map(|r| Notice {
            id: r.get("id"),
            message_id: r.get("message_id"),
            contact_id: r.get("contact_id"),
            email: r.get("email"),
            status: r.get("status"),
            reason: r.get("reason"),
            attempts: r.get("attempts"),
            created_at: r.get("created_at"),
        })
        .collect())
}

fn notice_lock(r: &PgRow) -> NoticeLock {
    NoticeLock {
        id: r.get("id"),
        message_id: r.get("message_id"),
        contact_id: r.get("contact_id"),
        bill_id: r.get("bill_id"),
        vendor_id: r.get("vendor_id"),
        invoice_number: r.get("invoice_number"),
        status: r.get("status"),
        attempts: r.get("attempts"),
        next_attempt_at: r.get("next_attempt_at"),
        attempted_at: r.get("attempted_at"),
        reason: r.get("reason"),
        email: r.get("email"),
        portal_access: r.get("portal_access"),
        removed_at: r.get("removed_at"),
    }
}

pub async fn lock_notice(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<NoticeLock>> {
    // The message body is not selected. The mail names the invoice and
    // points at the sign-in page; it does not carry what was written.
    let row = sqlx::query(
        "SELECT n.id, n.message_id, n.contact_id, m.bill_id, b.vendor_id, b.invoice_number,
                n.status, n.attempts, n.next_attempt_at, n.attempted_at, n.reason,
                c.email, c.portal_access, c.removed_at
           FROM bill_message_notices n
           JOIN bill_messages m ON m.id = n.message_id AND m.org_id = n.org_id
           JOIN bills b ON b.id = m.bill_id AND b.org_id = n.org_id
           JOIN vendor_contacts c ON c.id = n.contact_id AND c.org_id = n.org_id
          WHERE n.id = $1
          FOR UPDATE OF n",
    )
    .bind(id)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.as_ref().map(notice_lock))
}

pub async fn claim_notice(tx: &mut Tx, id: Uuid, now: DateTime<Utc>) -> anyhow::Result<()> {
    sqlx::query(
        "UPDATE bill_message_notices
            SET status = 'sending', attempts = attempts + 1, attempted_at = $2, reason = NULL
          WHERE id = $1",
    )
    .bind(id)
    .bind(now)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

pub async fn finish_notice(
    tx: &mut Tx,
    id: Uuid,
    status: &str,
    reason: Option<&str>,
    now: DateTime<Utc>,
    retry: Option<DateTime<Utc>>,
) -> anyhow::Result<()> {
    sqlx::query(
        "UPDATE bill_message_notices
            SET status = $2, reason = $3, finished_at = $4, next_attempt_at = COALESCE($5, next_attempt_at)
          WHERE id = $1",
    )
    .bind(id)
    .bind(status)
    .bind(reason)
    .bind(if retry.is_some() { None } else { Some(now) })
    .bind(retry)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

pub async fn notices_due(tx: &mut Tx, now: DateTime<Utc>) -> anyhow::Result<Vec<Uuid>> {
    Ok(sqlx::query_scalar(
        "SELECT id FROM bill_message_notices
          WHERE (status = 'queued' AND next_attempt_at <= $1)
             OR (status = 'sending' AND attempted_at <= $1 - interval '5 minutes')
          ORDER BY next_attempt_at, id
          LIMIT 50",
    )
    .bind(now)
    .fetch_all(&mut **tx)
    .await?)
}
