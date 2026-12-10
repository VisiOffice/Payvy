//! The vendor portal: a company's setting, its vendors' contacts, the
//! emailed links that let a contact sign in, and their sessions.
//!
//! Two kinds of reads live here:
//! - The company's own (contacts on a vendor page, the setting), in the
//!   ordinary organization-scoped transaction.
//! - A vendor contact's. Those go through exactly one door, [`scope`],
//!   which takes `(org, vendor, contact)` and checks the contact is live,
//!   belongs to that vendor and may sign in, and the company's portal is
//!   on. Every portal read is a method on the [`PortalScope`] it returns and
//!   binds both the organization and the vendor in its SQL, so no portal
//!   query can leave the vendor filter out.
//!
//! Links and sessions are looked up before any organization is known, like
//! `email_proofs` and `sessions`: they keep only SHA-256 hashes and ids.

use std::collections::{HashMap, HashSet};

use crate::{Store, Tx};
use chrono::{DateTime, NaiveDate, Utc};
use payvy_domain::extraction::{Confidence, Kind, VendorMatch};
use serde::Deserialize;
use serde::Serialize;
use serde_json::Value;
use sqlx::{Row, postgres::PgRow};
use uuid::Uuid;

/// The actor name a vendor contact acts and is recorded as.
pub fn actor_name(contact_id: Uuid) -> String {
    format!("vendor_contact:{contact_id}")
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct PortalSettings {
    pub enabled: bool,
    pub sender_name: Option<String>,
    /// Vendors see each invoice's due date. Off by default. A due date, not
    /// a date the company promised to pay.
    pub show_due_dates: bool,
    /// Print the portal address, as text and not a link, in the footer of
    /// remittance emails. Off by default.
    pub show_address_on_remittances: bool,
    /// A person at the company accepts bank details a vendor contact
    /// enters in the portal. Off by default: they take effect at once,
    /// accepted by the contact, and the vendor is emailed (#234).
    pub require_payee_approval: bool,
    pub updated_at: Option<DateTime<Utc>>,
    pub updated_by: Option<String>,
}

pub async fn settings(tx: &mut Tx, org: Uuid) -> anyhow::Result<PortalSettings> {
    let row = sqlx::query(
        "SELECT enabled, sender_name, show_due_dates, show_address_on_remittances,
                require_payee_approval, updated_at, updated_by
           FROM portal_settings WHERE org_id = $1",
    )
    .bind(org)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row
        .map(|r| PortalSettings {
            enabled: r.get("enabled"),
            sender_name: r.get("sender_name"),
            show_due_dates: r.get("show_due_dates"),
            show_address_on_remittances: r.get("show_address_on_remittances"),
            require_payee_approval: r.get("require_payee_approval"),
            updated_at: r.get("updated_at"),
            updated_by: r.get("updated_by"),
        })
        .unwrap_or_default())
}

/// Locks the company's portal settings row (creating it off if missing), so
/// configuring and inviting don't interleave.
pub async fn lock_settings(tx: &mut Tx, org: Uuid, now: DateTime<Utc>) -> anyhow::Result<()> {
    sqlx::query(
        "INSERT INTO portal_settings (org_id, enabled, updated_at, updated_by)
         VALUES ($1, false, $2, 'payvy') ON CONFLICT (org_id) DO NOTHING",
    )
    .bind(org)
    .bind(now)
    .execute(&mut **tx)
    .await?;
    sqlx::query("SELECT 1 FROM portal_settings WHERE org_id = $1 FOR UPDATE")
        .bind(org)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// The settings a company is writing. `updated_at` and `updated_by` on a
/// read are not part of this; the caller passes the clock and the actor.
pub struct PortalSettingsWrite<'a> {
    pub enabled: bool,
    pub sender_name: Option<&'a str>,
    pub show_due_dates: bool,
    pub show_address_on_remittances: bool,
    pub require_payee_approval: bool,
}

pub async fn set_settings(
    tx: &mut Tx,
    org: Uuid,
    settings: &PortalSettingsWrite<'_>,
    now: DateTime<Utc>,
    actor: &str,
) -> anyhow::Result<()> {
    sqlx::query(
        "INSERT INTO portal_settings
            (org_id, enabled, sender_name, show_due_dates, show_address_on_remittances,
             require_payee_approval, updated_at, updated_by)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
         ON CONFLICT (org_id) DO UPDATE
            SET enabled = $2, sender_name = $3, show_due_dates = $4,
                show_address_on_remittances = $5, require_payee_approval = $6,
                updated_at = $7, updated_by = $8",
    )
    .bind(org)
    .bind(settings.enabled)
    .bind(settings.sender_name)
    .bind(settings.show_due_dates)
    .bind(settings.show_address_on_remittances)
    .bind(settings.require_payee_approval)
    .bind(now)
    .bind(actor)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Ends every portal session, revokes every unused link and every vendor
/// API key of the company (the portal was turned off). Returns (sessions,
/// links, keys).
pub async fn end_all(
    tx: &mut Tx,
    org: Uuid,
    now: DateTime<Utc>,
) -> anyhow::Result<(u64, u64, u64)> {
    let keys = crate::vendor_api_keys::revoke_all_keys(tx, org, "portal_off", now).await?;
    let sessions = sqlx::query(
        "UPDATE portal_sessions SET ended_at = $2 WHERE org_id = $1 AND ended_at IS NULL AND expires_at > $2",
    )
    .bind(org)
    .bind(now)
    .execute(&mut **tx)
    .await?
    .rows_affected();
    let links = sqlx::query(
        "UPDATE portal_links SET revoked_at = $2
         WHERE org_id = $1 AND used_at IS NULL AND revoked_at IS NULL AND expires_at > $2",
    )
    .bind(org)
    .bind(now)
    .execute(&mut **tx)
    .await?
    .rows_affected();
    Ok((sessions, links, keys))
}

#[derive(Debug, Clone, Serialize)]
pub struct VendorContact {
    pub id: Uuid,
    pub vendor_id: Uuid,
    pub email: String,
    pub name: String,
    pub portal_access: bool,
    pub added_by: String,
    pub added_at: DateTime<Utc>,
    pub removed_by: Option<String>,
    pub removed_at: Option<DateTime<Utc>>,
    /// When a portal session of theirs last started.
    pub last_signed_in_at: Option<DateTime<Utc>>,
    /// When the latest invitation was sent.
    pub invited_at: Option<DateTime<Utc>>,
    /// Until when that invitation can still be opened, if it can.
    pub invitation_open_until: Option<DateTime<Utc>>,
}

macro_rules! contact_cols {
    () => {
        "c.id, c.vendor_id, c.email, c.name, c.portal_access, c.added_by, c.added_at,
         c.removed_by, c.removed_at,
         (SELECT max(s.created_at) FROM portal_sessions s
           WHERE s.contact_id = c.id AND s.org_id = c.org_id) AS last_signed_in_at,
         (SELECT max(l.created_at) FROM portal_links l
           WHERE l.contact_id = c.id AND l.org_id = c.org_id AND l.kind = 'invite') AS invited_at,
         (SELECT max(l.expires_at) FROM portal_links l
           WHERE l.contact_id = c.id AND l.org_id = c.org_id AND l.kind = 'invite'
             AND l.used_at IS NULL AND l.revoked_at IS NULL AND l.expires_at > $2) AS invitation_open_until"
    };
}

fn contact_from(r: &PgRow) -> VendorContact {
    VendorContact {
        id: r.get("id"),
        vendor_id: r.get("vendor_id"),
        email: r.get("email"),
        name: r.get("name"),
        portal_access: r.get("portal_access"),
        added_by: r.get("added_by"),
        added_at: r.get("added_at"),
        removed_by: r.get("removed_by"),
        removed_at: r.get("removed_at"),
        last_signed_in_at: r.get("last_signed_in_at"),
        invited_at: r.get("invited_at"),
        invitation_open_until: r.get("invitation_open_until"),
    }
}

/// A vendor's live contacts, oldest first.
pub async fn contacts(
    tx: &mut Tx,
    vendor: Uuid,
    now: DateTime<Utc>,
) -> anyhow::Result<Vec<VendorContact>> {
    let rows = sqlx::query(concat!(
        "SELECT ",
        contact_cols!(),
        " FROM vendor_contacts c WHERE c.vendor_id = $1 AND c.removed_at IS NULL
          ORDER BY c.added_at, c.id"
    ))
    .bind(vendor)
    .bind(now)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.iter().map(contact_from).collect())
}

/// One contact, live or removed, its row locked.
pub async fn lock_contact(
    tx: &mut Tx,
    id: Uuid,
    now: DateTime<Utc>,
) -> anyhow::Result<Option<VendorContact>> {
    sqlx::query("SELECT 1 FROM vendor_contacts WHERE id = $1 FOR UPDATE")
        .bind(id)
        .execute(&mut **tx)
        .await?;
    let row = sqlx::query(concat!(
        "SELECT ",
        contact_cols!(),
        " FROM vendor_contacts c WHERE c.id = $1"
    ))
    .bind(id)
    .bind(now)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.as_ref().map(contact_from))
}

pub async fn live_contact_with_email(
    tx: &mut Tx,
    vendor: Uuid,
    email: &str,
) -> anyhow::Result<bool> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM vendor_contacts
                         WHERE vendor_id = $1 AND email = $2 AND removed_at IS NULL)",
    )
    .bind(vendor)
    .bind(email)
    .fetch_one(&mut **tx)
    .await?)
}

pub struct NewContact<'a> {
    pub id: Uuid,
    pub org_id: Uuid,
    pub vendor_id: Uuid,
    pub email: &'a str,
    /// SHA-256 of `email`, for the pre-sign-in route.
    pub email_hash: &'a str,
    pub name: &'a str,
    pub portal_access: bool,
    pub added_by: &'a str,
    pub at: DateTime<Utc>,
}

pub async fn insert_contact(tx: &mut Tx, c: &NewContact<'_>) -> anyhow::Result<VendorContact> {
    sqlx::query(
        "INSERT INTO vendor_contacts (id, org_id, vendor_id, email, name, portal_access, added_by, added_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
    )
    .bind(c.id)
    .bind(c.org_id)
    .bind(c.vendor_id)
    .bind(c.email)
    .bind(c.name)
    .bind(c.portal_access)
    .bind(c.added_by)
    .bind(c.at)
    .execute(&mut **tx)
    .await?;
    if c.portal_access {
        add_route(tx, c.org_id, c.id, c.email_hash).await?;
    }
    lock_contact(tx, c.id, c.at)
        .await?
        .ok_or_else(|| anyhow::anyhow!("inserted contact missing"))
}

async fn add_route(tx: &mut Tx, org: Uuid, contact: Uuid, email_hash: &str) -> anyhow::Result<()> {
    sqlx::query(
        "INSERT INTO portal_contact_routes (contact_id, email_hash, org_id) VALUES ($1, $2, $3)
         ON CONFLICT (contact_id) DO NOTHING",
    )
    .bind(contact)
    .bind(email_hash)
    .bind(org)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// What stopping a contact's portal access ended.
#[derive(Debug, Clone, Copy, Default, Serialize)]
pub struct Ended {
    pub sessions_ended: u64,
    pub links_revoked: u64,
    pub keys_revoked: u64,
}

/// Ends a contact's sessions, revokes its unused links and its vendor API
/// keys, and drops its route.
async fn cut_off(
    tx: &mut Tx,
    org: Uuid,
    contact: Uuid,
    now: DateTime<Utc>,
) -> anyhow::Result<Ended> {
    let keys_revoked =
        crate::vendor_api_keys::revoke_keys_of_contact(tx, org, contact, "contact_cut_off", now)
            .await?;
    sqlx::query("DELETE FROM portal_contact_routes WHERE contact_id = $1 AND org_id = $2")
        .bind(contact)
        .bind(org)
        .execute(&mut **tx)
        .await?;
    let sessions_ended = sqlx::query(
        "UPDATE portal_sessions SET ended_at = $3
         WHERE contact_id = $1 AND org_id = $2 AND ended_at IS NULL",
    )
    .bind(contact)
    .bind(org)
    .bind(now)
    .execute(&mut **tx)
    .await?
    .rows_affected();
    let links_revoked = sqlx::query(
        "UPDATE portal_links SET revoked_at = $3
         WHERE contact_id = $1 AND org_id = $2 AND used_at IS NULL AND revoked_at IS NULL",
    )
    .bind(contact)
    .bind(org)
    .bind(now)
    .execute(&mut **tx)
    .await?
    .rows_affected();
    Ok(Ended {
        sessions_ended,
        links_revoked,
        keys_revoked,
    })
}

pub async fn remove_contact(
    tx: &mut Tx,
    org: Uuid,
    id: Uuid,
    by: &str,
    now: DateTime<Utc>,
) -> anyhow::Result<Ended> {
    sqlx::query(
        "UPDATE vendor_contacts SET removed_at = $2, removed_by = $3 WHERE id = $1 AND removed_at IS NULL",
    )
    .bind(id)
    .bind(now)
    .bind(by)
    .execute(&mut **tx)
    .await?;
    cut_off(tx, org, id, now).await
}

pub async fn set_contact_access(
    tx: &mut Tx,
    org: Uuid,
    contact: &VendorContact,
    email_hash: &str,
    access: bool,
    now: DateTime<Utc>,
) -> anyhow::Result<Ended> {
    sqlx::query("UPDATE vendor_contacts SET portal_access = $2 WHERE id = $1")
        .bind(contact.id)
        .bind(access)
        .execute(&mut **tx)
        .await?;
    if access {
        add_route(tx, org, contact.id, email_hash).await?;
        Ok(Ended::default())
    } else {
        cut_off(tx, org, contact.id, now).await
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkKind {
    Invite,
    SignIn,
}

impl LinkKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Invite => "invite",
            Self::SignIn => "sign_in",
        }
    }
}

pub struct NewLink<'a> {
    pub token_hash: &'a str,
    pub kind: LinkKind,
    pub org_id: Uuid,
    pub vendor_id: Uuid,
    pub contact_id: Uuid,
    pub at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
}

/// Records a link (its hash only). A new invitation revokes the contact's
/// earlier unused ones; returns how many.
pub async fn insert_link(tx: &mut Tx, l: &NewLink<'_>) -> anyhow::Result<u64> {
    let replaced = if l.kind == LinkKind::Invite {
        sqlx::query(
            "UPDATE portal_links SET revoked_at = $3
             WHERE contact_id = $1 AND org_id = $2 AND kind = 'invite'
               AND used_at IS NULL AND revoked_at IS NULL AND expires_at > $3",
        )
        .bind(l.contact_id)
        .bind(l.org_id)
        .bind(l.at)
        .execute(&mut **tx)
        .await?
        .rows_affected()
    } else {
        0
    };
    sqlx::query(
        "INSERT INTO portal_links (token_hash, kind, org_id, vendor_id, contact_id, created_at, expires_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7)",
    )
    .bind(l.token_hash)
    .bind(l.kind.as_str())
    .bind(l.org_id)
    .bind(l.vendor_id)
    .bind(l.contact_id)
    .bind(l.at)
    .bind(l.expires_at)
    .execute(&mut **tx)
    .await?;
    Ok(replaced)
}

/// A signed-in vendor contact's reach: one company, one vendor, one
/// contact. Only [`scope`] makes one, after checking the contact.
#[derive(Debug, Clone, Copy)]
pub struct PortalScope {
    org_id: Uuid,
    vendor_id: Uuid,
    contact_id: Uuid,
}

/// The one door to a vendor's data for a vendor contact. None unless the
/// contact is live, may sign in, belongs to this vendor of this company,
/// and the company's portal is on. Runs in the company's scoped
/// transaction, so row-level security holds as well.
pub async fn scope(
    tx: &mut Tx,
    org: Uuid,
    vendor: Uuid,
    contact: Uuid,
) -> anyhow::Result<Option<PortalScope>> {
    let ok: bool = sqlx::query_scalar(
        "SELECT EXISTS (
            SELECT 1 FROM vendor_contacts c
              JOIN vendors v ON v.id = c.vendor_id AND v.org_id = c.org_id
              JOIN portal_settings s ON s.org_id = c.org_id
             WHERE c.org_id = $1 AND c.vendor_id = $2 AND c.id = $3
               AND c.removed_at IS NULL AND c.portal_access AND s.enabled)",
    )
    .bind(org)
    .bind(vendor)
    .bind(contact)
    .fetch_one(&mut **tx)
    .await?;
    Ok(ok.then_some(PortalScope {
        org_id: org,
        vendor_id: vendor,
        contact_id: contact,
    }))
}

/// The same door for a vendor API key: the key is live (not revoked, not
/// expired), belongs to this vendor of this company, its contact is live
/// with portal access, and the company's portal is on.
pub async fn scope_for_key(
    tx: &mut Tx,
    org: Uuid,
    vendor: Uuid,
    contact: Uuid,
    key: Uuid,
    now: DateTime<Utc>,
) -> anyhow::Result<Option<PortalScope>> {
    let ok: bool = sqlx::query_scalar(
        "SELECT EXISTS (
            SELECT 1 FROM vendor_api_keys k
              JOIN vendor_contacts c
                ON c.id = k.contact_id AND c.org_id = k.org_id AND c.vendor_id = k.vendor_id
              JOIN vendors v ON v.id = k.vendor_id AND v.org_id = k.org_id
              JOIN portal_settings s ON s.org_id = k.org_id
             WHERE k.org_id = $1 AND k.vendor_id = $2 AND k.contact_id = $3 AND k.id = $4
               AND k.revoked_at IS NULL
               AND (k.expires_at IS NULL OR k.expires_at > $5)
               AND c.removed_at IS NULL AND c.portal_access AND s.enabled)",
    )
    .bind(org)
    .bind(vendor)
    .bind(contact)
    .bind(key)
    .bind(now)
    .fetch_one(&mut **tx)
    .await?;
    Ok(ok.then_some(PortalScope {
        org_id: org,
        vendor_id: vendor,
        contact_id: contact,
    }))
}

/// The door for a preview (`vendor.portal_preview`): a person at the
/// company looking at this vendor's portal. No contact, no key, and the
/// portal may be off; the vendor must be this company's. The caller has
/// already checked the person may see the vendor. The scope carries the nil
/// contact id, which is no contact's, so nothing read through it is "yours".
pub async fn scope_for_preview(
    tx: &mut Tx,
    org: Uuid,
    vendor: Uuid,
) -> anyhow::Result<Option<PortalScope>> {
    let ok: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM vendors v WHERE v.org_id = $1 AND v.id = $2)",
    )
    .bind(org)
    .bind(vendor)
    .fetch_one(&mut **tx)
    .await?;
    Ok(ok.then_some(PortalScope {
        org_id: org,
        vendor_id: vendor,
        contact_id: Uuid::nil(),
    }))
}

#[derive(Debug, Clone, Serialize)]
pub struct Whoami {
    pub company: String,
    pub vendor: String,
    pub contact_name: String,
    pub contact_email: String,
}

impl PortalScope {
    pub fn org_id(&self) -> Uuid {
        self.org_id
    }
    pub fn vendor_id(&self) -> Uuid {
        self.vendor_id
    }
    pub fn contact_id(&self) -> Uuid {
        self.contact_id
    }

    /// Whether this is a person's preview: no contact is signed in.
    pub fn is_preview(&self) -> bool {
        self.contact_id.is_nil()
    }

    /// Who is signed in, for whom, at which company. In a preview there is
    /// no contact and both contact fields are empty.
    pub async fn whoami(&self, tx: &mut Tx) -> anyhow::Result<Option<Whoami>> {
        let row = sqlx::query(
            "SELECT o.name AS company, v.name AS vendor,
                    COALESCE(c.name, '') AS contact_name, COALESCE(c.email, '') AS contact_email
               FROM vendors v
               JOIN organizations o ON o.id = v.org_id
               LEFT JOIN vendor_contacts c
                 ON c.vendor_id = v.id AND c.org_id = v.org_id AND c.id = $3
              WHERE v.org_id = $1 AND v.id = $2
                AND (c.id IS NOT NULL OR $3 = '00000000-0000-0000-0000-000000000000'::uuid)",
        )
        .bind(self.org_id)
        .bind(self.vendor_id)
        .bind(self.contact_id)
        .fetch_optional(&mut **tx)
        .await?;
        Ok(row.map(|r| Whoami {
            company: r.get("company"),
            vendor: r.get("vendor"),
            contact_name: r.get("contact_name"),
            contact_email: r.get("contact_email"),
        }))
    }

    /// Whether vendors see due dates. The settings row is the company's;
    /// the vendor is bound so this read cannot run without one.
    pub async fn show_due_dates(&self, tx: &mut Tx) -> anyhow::Result<bool> {
        let on: Option<bool> = sqlx::query_scalar(
            "SELECT s.show_due_dates FROM portal_settings s
              WHERE s.org_id = $1
                AND EXISTS (SELECT 1 FROM vendors v WHERE v.org_id = s.org_id AND v.id = $2)",
        )
        .bind(self.org_id)
        .bind(self.vendor_id)
        .fetch_optional(&mut **tx)
        .await?;
        Ok(on.unwrap_or(false))
    }

    /// This vendor's bills, newest first. `search.text` empty matches all.
    /// The filter is the same test as `portal_invoice::matches`.
    pub async fn bills(
        &self,
        tx: &mut Tx,
        search: &InvoiceSearch<'_>,
        limit: i64,
    ) -> anyhow::Result<Vec<crate::Bill>> {
        let rows = sqlx::query(concat!(
            "SELECT ",
            bill_cols!(),
            " FROM bills b
               JOIN vendors v ON v.id = b.vendor_id AND v.org_id = b.org_id
              WHERE b.org_id = $1 AND b.vendor_id = $2
                AND ($3 = ''
                     OR b.invoice_number ILIKE ('%' || $4 || '%') ESCAPE '\\'
                     OR ($5 <> '' AND b.invoice_key LIKE ('%' || $5 || '%'))
                     OR ($6::bigint IS NOT NULL AND b.amount_cents = $6))
              ORDER BY b.received_at DESC, b.id DESC
              LIMIT $7"
        ))
        .bind(self.org_id)
        .bind(self.vendor_id)
        .bind(search.text)
        .bind(search.like)
        .bind(search.key)
        .bind(search.amount_cents)
        .bind(limit)
        .fetch_all(&mut **tx)
        .await?;
        rows.iter().map(crate::bill).collect()
    }

    /// One bill of this vendor. None when the id is another vendor's, another
    /// company's, or not a bill. Not locked: a portal read doesn't write.
    pub async fn bill(&self, tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<crate::Bill>> {
        let row = sqlx::query(concat!(
            "SELECT ",
            bill_cols!(),
            " FROM bills b
               JOIN vendors v ON v.id = b.vendor_id AND v.org_id = b.org_id
              WHERE b.org_id = $1 AND b.vendor_id = $2 AND b.id = $3"
        ))
        .bind(self.org_id)
        .bind(self.vendor_id)
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
        row.as_ref().map(crate::bill).transpose()
    }

    /// Inbox invoices the reading matched to this vendor with high
    /// confidence, newest first. Medium and ambiguous matches are not
    /// returned. A document is included only once its latest read has an
    /// invoice number, an invoice date, and a positive total, and only
    /// when it is a single invoice. The draft itself is not returned.
    pub async fn unbilled(
        &self,
        tx: &mut Tx,
        only: Option<Uuid>,
    ) -> anyhow::Result<Vec<UnbilledInvoice>> {
        let rows = sqlx::query(
            "SELECT id, received_at, draft, vendor_match, invoices FROM (
               SELECT DISTINCT ON (d.id)
                      d.id, d.received_at, e.draft, e.vendor_match, e.invoices
                 FROM documents d
                 JOIN extractions e ON e.document_id = d.id AND e.org_id = d.org_id
                WHERE d.org_id = $1
                  AND d.status = 'inbox'
                  AND d.supporting_upload = false
                  AND d.bill_id IS NULL
                  AND d.credit_id IS NULL
                  AND d.receipt_charge_id IS NULL
                  AND e.status = 'read'
                  AND e.vendor_match->>'result' = 'matched'
                  AND e.vendor_match->>'vendor_id' = $2::text
                  AND e.vendor_match->>'confidence' = 'high'
                  AND (e.invoices IS NULL OR jsonb_typeof(e.invoices) <> 'array'
                       OR jsonb_array_length(e.invoices) <= 1)
                  AND ($3::uuid IS NULL OR d.id = $3)
                ORDER BY d.id, e.created_at DESC, e.id DESC
             ) latest
             ORDER BY received_at DESC, id DESC",
        )
        .bind(self.org_id)
        .bind(self.vendor_id)
        .bind(only)
        .fetch_all(&mut **tx)
        .await?;
        let mut out = Vec::new();
        for row in &rows {
            let Some(invoice) = unbilled_from(self.vendor_id, row) else {
                continue;
            };
            out.push(invoice);
        }
        Ok(out)
    }

    /// Non-void bills of this vendor, keyed for duplicate detection. The
    /// earliest bill keeps a shared key.
    pub async fn invoice_bills(&self, tx: &mut Tx) -> anyhow::Result<HashMap<String, Uuid>> {
        let rows = sqlx::query(
            "SELECT invoice_key, id FROM bills
              WHERE org_id = $1 AND vendor_id = $2 AND state <> 'void'
              ORDER BY received_at, id",
        )
        .bind(self.org_id)
        .bind(self.vendor_id)
        .fetch_all(&mut **tx)
        .await?;
        let mut keys = HashMap::new();
        for row in &rows {
            keys.entry(row.get::<String, _>("invoice_key"))
                .or_insert_with(|| row.get("id"));
        }
        Ok(keys)
    }

    /// Payments on these bills, newest first. Destination is the payee's
    /// last four or a check address; the caller decides which of those a
    /// vendor may see. Failure text is not selected. This is the invoice's
    /// payment phase, including ones not yet sent. Settled payments a vendor
    /// is told about are [`Self::payments`].
    pub async fn bill_payments(
        &self,
        tx: &mut Tx,
        ids: &[Uuid],
    ) -> anyhow::Result<Vec<PortalPayment>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let rows = sqlx::query(
            "SELECT p.bill_id, p.status, p.method, payee.destination, p.updated_at
               FROM payments p
               JOIN bills b ON b.id = p.bill_id AND b.org_id = p.org_id
               JOIN vendor_payees payee ON payee.id = p.payee_id AND payee.org_id = p.org_id
              WHERE p.org_id = $1 AND b.vendor_id = $2 AND p.bill_id = ANY($3)
              ORDER BY p.updated_at DESC, p.seq DESC",
        )
        .bind(self.org_id)
        .bind(self.vendor_id)
        .bind(ids)
        .fetch_all(&mut **tx)
        .await?;
        Ok(rows
            .iter()
            .map(|r| PortalPayment {
                bill_id: r.get("bill_id"),
                status: r.get("status"),
                method: r.get("method"),
                destination: r.get("destination"),
                updated_at: r.get("updated_at"),
            })
            .collect())
    }

    /// Card charges on these bills that were not dismissed. A pending charge
    /// is not a scheduled payment; a posted one is money the vendor took.
    pub async fn cards(&self, tx: &mut Tx, ids: &[Uuid]) -> anyhow::Result<Vec<PortalCard>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let rows = sqlx::query(
            "SELECT l.bill_id, c.status, k.last_four, c.posted_at
               FROM card_charge_bills l
               JOIN card_charges c ON c.id = l.charge_id AND c.org_id = l.org_id
               JOIN bills b ON b.id = l.bill_id AND b.org_id = l.org_id
               JOIN vendor_cards k ON k.id = c.vendor_card_id AND k.org_id = c.org_id
              WHERE c.org_id = $1 AND b.vendor_id = $2 AND c.dismissed_at IS NULL
                AND l.bill_id = ANY($3)
              ORDER BY c.posted_at DESC NULLS LAST, c.charged_at DESC",
        )
        .bind(self.org_id)
        .bind(self.vendor_id)
        .bind(ids)
        .fetch_all(&mut **tx)
        .await?;
        Ok(rows
            .iter()
            .map(|r| PortalCard {
                bill_id: r.get("bill_id"),
                status: r.get("status"),
                last_four: r.get("last_four"),
                posted_at: r.get("posted_at"),
            })
            .collect())
    }

    /// Disputes that still withhold money on these bills. `open` is the
    /// public "needs your attention" flag. The internal reason is not
    /// selected; `vendor_note` is the note a person wrote for the vendor.
    /// An open row wins over a later closed one on the same bill.
    pub async fn vendor_disputes(
        &self,
        tx: &mut Tx,
        ids: &[Uuid],
    ) -> anyhow::Result<Vec<VendorDispute>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let rows = sqlx::query(
            "SELECT DISTINCT ON (d.bill_id)
                    d.bill_id, d.disputed_cents, d.vendor_note, (d.status = 'open') AS open
               FROM bill_disputes d
               JOIN bills b ON b.id = d.bill_id AND b.org_id = d.org_id
              WHERE d.org_id = $1 AND b.vendor_id = $2 AND d.bill_id = ANY($3)
                AND (d.status = 'open'
                     OR d.outcome IN ('written_off', 'credited')
                     OR d.remainder_bill_id IS NOT NULL)
              ORDER BY d.bill_id, (d.status = 'open') DESC, d.opened_at DESC",
        )
        .bind(self.org_id)
        .bind(self.vendor_id)
        .bind(ids)
        .fetch_all(&mut **tx)
        .await?;
        Ok(rows
            .iter()
            .map(|r| VendorDispute {
                bill_id: r.get("bill_id"),
                disputed_cents: r.get("disputed_cents"),
                vendor_note: r.get("vendor_note"),
                open: r.get("open"),
            })
            .collect())
    }

    /// Bills whose latest message was written to the vendor: an open
    /// question. A reply makes the latest row `from_vendor` and drops the
    /// bill from this list.
    pub async fn open_questions(&self, tx: &mut Tx, ids: &[Uuid]) -> anyhow::Result<Vec<Uuid>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        Ok(sqlx::query_scalar(
            "SELECT bill_id FROM (
                SELECT DISTINCT ON (m.bill_id) m.bill_id, m.direction
                  FROM bill_messages m
                  JOIN bills b ON b.id = m.bill_id AND b.org_id = m.org_id
                 WHERE m.org_id = $1 AND b.vendor_id = $2 AND m.bill_id = ANY($3)
                 ORDER BY m.bill_id, m.seq DESC
             ) latest
             WHERE direction = 'to_vendor'",
        )
        .bind(self.org_id)
        .bind(self.vendor_id)
        .bind(ids)
        .fetch_all(&mut **tx)
        .await?)
    }

    /// Messages on one bill of this vendor, oldest first. Drafts are a
    /// different table and are not selected. None of the columns is the
    /// company's internal dispute or rejection reason.
    pub async fn messages(
        &self,
        tx: &mut Tx,
        bill_id: Uuid,
        limit: i64,
    ) -> anyhow::Result<Vec<PortalMessage>> {
        let rows = sqlx::query(
            "SELECT m.id, m.direction, m.body, m.author_actor, m.created_at
               FROM bill_messages m
               JOIN bills b ON b.id = m.bill_id AND b.org_id = m.org_id
              WHERE m.org_id = $1 AND b.vendor_id = $2 AND m.bill_id = $3
              ORDER BY m.seq ASC
              LIMIT $4",
        )
        .bind(self.org_id)
        .bind(self.vendor_id)
        .bind(bill_id)
        .bind(limit)
        .fetch_all(&mut **tx)
        .await?;
        Ok(rows
            .iter()
            .map(|r| PortalMessage {
                id: r.get("id"),
                direction: r.get("direction"),
                body: r.get("body"),
                author_actor: r.get("author_actor"),
                created_at: r.get("created_at"),
            })
            .collect())
    }

    pub async fn message_attachments(
        &self,
        tx: &mut Tx,
        bill_id: Uuid,
    ) -> anyhow::Result<Vec<PortalAttachment>> {
        let rows = sqlx::query(
            "SELECT a.message_id, a.document_id, a.kind, d.filename
               FROM bill_message_documents a
               JOIN bill_messages m ON m.id = a.message_id AND m.org_id = a.org_id
               JOIN bills b ON b.id = m.bill_id AND b.org_id = a.org_id
               JOIN documents d ON d.id = a.document_id AND d.org_id = a.org_id
              WHERE a.org_id = $1 AND b.vendor_id = $2 AND m.bill_id = $3
              ORDER BY a.id",
        )
        .bind(self.org_id)
        .bind(self.vendor_id)
        .bind(bill_id)
        .fetch_all(&mut **tx)
        .await?;
        Ok(rows
            .iter()
            .map(|r| PortalAttachment {
                message_id: r.get("message_id"),
                document_id: r.get("document_id"),
                filename: r.get("filename"),
                kind: r.get("kind"),
            })
            .collect())
    }

    /// A file attached to a message on this vendor's bill. A company
    /// document that is not on such a message is absent, the same as a
    /// missing id. The storage key is selected only so the server can sign
    /// a download link; the command does not return it.
    pub async fn attachment(
        &self,
        tx: &mut Tx,
        document_id: Uuid,
    ) -> anyhow::Result<Option<PortalFile>> {
        let row = sqlx::query(
            "SELECT d.id, d.filename, d.content_type, d.storage_key, a.kind
               FROM bill_message_documents a
               JOIN bill_messages m ON m.id = a.message_id AND m.org_id = a.org_id
               JOIN bills b ON b.id = m.bill_id AND b.org_id = a.org_id
               JOIN documents d ON d.id = a.document_id AND d.org_id = a.org_id
              WHERE a.org_id = $1 AND b.vendor_id = $2 AND d.id = $3
              LIMIT 1",
        )
        .bind(self.org_id)
        .bind(self.vendor_id)
        .bind(document_id)
        .fetch_optional(&mut **tx)
        .await?;
        Ok(row.map(|r| PortalFile {
            id: r.get("id"),
            filename: r.get("filename"),
            content_type: r.get("content_type"),
            storage_key: r.get("storage_key"),
            kind: r.get("kind"),
        }))
    }

    /// Messages this vendor's contacts wrote since `since`, on any of its bills.
    pub async fn replies_since(&self, tx: &mut Tx, since: DateTime<Utc>) -> anyhow::Result<i64> {
        Ok(sqlx::query_scalar(
            "SELECT count(*) FROM bill_messages m
               JOIN bills b ON b.id = m.bill_id AND b.org_id = m.org_id
              WHERE m.org_id = $1 AND b.vendor_id = $2
                AND m.direction = 'from_vendor' AND m.created_at > $3",
        )
        .bind(self.org_id)
        .bind(self.vendor_id)
        .bind(since)
        .fetch_one(&mut **tx)
        .await?)
    }

    /// Inserts the vendor's reply only when the bill is this vendor's.
    /// None when it is not, and nothing is written.
    pub async fn insert_reply(
        &self,
        tx: &mut Tx,
        bill_id: Uuid,
        body: &str,
        author: &str,
        now: DateTime<Utc>,
    ) -> anyhow::Result<Option<Uuid>> {
        let id = Uuid::new_v4();
        let row = sqlx::query(
            "INSERT INTO bill_messages (id, org_id, bill_id, direction, body, author_actor, created_at)
             SELECT $1, b.org_id, b.id, 'from_vendor', $4, $5, $6
               FROM bills b
              WHERE b.org_id = $2 AND b.vendor_id = $3 AND b.id = $7
             RETURNING id",
        )
        .bind(id)
        .bind(self.org_id)
        .bind(self.vendor_id)
        .bind(body)
        .bind(author)
        .bind(now)
        .bind(bill_id)
        .fetch_optional(&mut **tx)
        .await?;
        Ok(row.map(|r| r.get("id")))
    }

    /// Payable adjustments for these bills, after checking each id is this
    /// vendor's. Uses the one payable query; ids that fail the check are
    /// dropped before it runs.
    pub async fn adjustments(
        &self,
        tx: &mut Tx,
        ids: &[Uuid],
    ) -> anyhow::Result<HashMap<Uuid, crate::payables::Payable>> {
        if ids.is_empty() {
            return Ok(HashMap::new());
        }
        let owned: Vec<Uuid> = sqlx::query_scalar(
            "SELECT id FROM bills WHERE org_id = $1 AND vendor_id = $2 AND id = ANY($3)",
        )
        .bind(self.org_id)
        .bind(self.vendor_id)
        .bind(ids)
        .fetch_all(&mut **tx)
        .await?;
        let owned_set: HashSet<Uuid> = owned.iter().copied().collect();
        let rows = crate::payables::adjusted_bills(tx, Some(&owned)).await?;
        Ok(rows
            .into_iter()
            .filter(|(id, _)| owned_set.contains(id))
            .collect())
    }

    /// The site name on each bill, when every live allocation shares one
    /// site. A bill allocated to two sites has no public site. Purchase
    /// order numbers are not selected.
    pub async fn sites(&self, tx: &mut Tx, ids: &[Uuid]) -> anyhow::Result<HashMap<Uuid, String>> {
        if ids.is_empty() {
            return Ok(HashMap::new());
        }
        let rows = sqlx::query(
            "SELECT b.id AS bill_id, s.name
               FROM po_allocations a
               JOIN purchase_orders po ON po.id = a.po_id AND po.org_id = a.org_id
               JOIN bills b ON b.id = a.bill_id AND b.org_id = a.org_id
               JOIN sites s ON s.id = po.site_id AND s.org_id = po.org_id
              WHERE a.org_id = $1 AND b.vendor_id = $2 AND po.vendor_id = $2
                AND a.state IN ('reserved', 'consumed')
                AND a.bill_id = ANY($3)",
        )
        .bind(self.org_id)
        .bind(self.vendor_id)
        .bind(ids)
        .fetch_all(&mut **tx)
        .await?;
        let mut names: HashMap<Uuid, HashSet<String>> = HashMap::new();
        for row in &rows {
            names
                .entry(row.get("bill_id"))
                .or_default()
                .insert(row.get("name"));
        }
        Ok(names
            .into_iter()
            .filter_map(|(id, set)| {
                if set.len() == 1 {
                    set.into_iter().next().map(|name| (id, name))
                } else {
                    None
                }
            })
            .collect())
    }

    /// The vendor's account number with this company, when they have exactly
    /// one. Several accounts are not guessed between. This is the customer's
    /// account at the vendor, not a ledger account.
    pub async fn account(&self, tx: &mut Tx) -> anyhow::Result<Option<String>> {
        let numbers: Vec<String> = sqlx::query_scalar(
            "SELECT account_number FROM vendor_accounts
              WHERE org_id = $1 AND vendor_id = $2
              ORDER BY account_number",
        )
        .bind(self.org_id)
        .bind(self.vendor_id)
        .fetch_all(&mut **tx)
        .await?;
        Ok(if numbers.len() == 1 {
            numbers.into_iter().next()
        } else {
            None
        })
    }

    /// Live custom fields a vendor may see on a bill: the label, never the
    /// key's neighbours that are not vendor-visible. Definitions are the
    /// company's; the vendor is bound so the read stays inside the scope.
    pub async fn visible_fields(&self, tx: &mut Tx) -> anyhow::Result<Vec<VisibleField>> {
        let rows = sqlx::query(
            "SELECT d.key, d.label
               FROM custom_field_defs d
              WHERE d.org_id = $1
                AND d.vendor_visible
                AND d.retired_at IS NULL
                AND 'bill' = ANY(d.applies_to)
                AND EXISTS (SELECT 1 FROM vendors v WHERE v.org_id = d.org_id AND v.id = $2)
              ORDER BY d.position, d.key",
        )
        .bind(self.org_id)
        .bind(self.vendor_id)
        .fetch_all(&mut **tx)
        .await?;
        Ok(rows
            .iter()
            .map(|r| VisibleField {
                key: r.get("key"),
                label: r.get("label"),
            })
            .collect())
    }

    /// Payments this vendor can be told about: a bank payment the bank has
    /// sent (or later returned), a posted card charge, or a bill recorded
    /// paid another way. One row per payment, so a group is one row and its
    /// member payments are the invoices. Submitting, pending, failed,
    /// cancelled, rejected and exported payments are not returned. Failure
    /// text, bank ids and connection fields are not selected.
    ///
    /// `only` is one id, looked up inside this vendor. Another vendor's id
    /// and an id that is not a sent payment are both absent.
    pub async fn payments(
        &self,
        tx: &mut Tx,
        only: Option<Uuid>,
        limit: i64,
    ) -> anyhow::Result<Vec<ScopedPayment>> {
        let mut rows = self.bank_payments(tx, only, limit).await?;
        rows.extend(self.group_payments(tx, only, limit).await?);
        rows.extend(self.card_payments(tx, only, limit).await?);
        // A bill paid by a sent bank payment or a posted charge is that
        // payment, never also an outside one. A returned payment reopens
        // its bill, so a later record of paying another way can stand
        // beside it.
        if only.is_none() || rows.is_empty() {
            rows.extend(self.outside_payments(tx, only, limit).await?);
        }
        rows.retain(|row| !row.invoices.is_empty());
        Ok(rows)
    }

    /// Credit memos applied to these bills: the number and the amount only.
    pub async fn applied_credits(
        &self,
        tx: &mut Tx,
        ids: &[Uuid],
    ) -> anyhow::Result<Vec<ScopedCredit>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let rows = sqlx::query(
            "SELECT a.bill_id, c.credit_number AS number, a.amount_cents
               FROM vendor_credit_applications a
               JOIN vendor_credits c ON c.id = a.credit_id AND c.org_id = a.org_id
               JOIN bills b ON b.id = a.bill_id AND b.org_id = a.org_id
              WHERE a.org_id = $1 AND b.vendor_id = $2 AND a.removed_at IS NULL
                AND a.bill_id = ANY($3)
              ORDER BY a.applied_at, a.id",
        )
        .bind(self.org_id)
        .bind(self.vendor_id)
        .bind(ids)
        .fetch_all(&mut **tx)
        .await?;
        Ok(rows
            .iter()
            .map(|r| ScopedCredit {
                bill_id: r.get("bill_id"),
                number: r.get("number"),
                amount_cents: r.get("amount_cents"),
            })
            .collect())
    }

    async fn bank_payments(
        &self,
        tx: &mut Tx,
        only: Option<Uuid>,
        limit: i64,
    ) -> anyhow::Result<Vec<ScopedPayment>> {
        let rows = sqlx::query(
            "SELECT p.id, 'bank' AS kind, p.method, p.amount_cents,
                    (p.status = 'returned' OR COALESCE(r.payment_later, '') = 'returned') AS returned,
                    payee.destination, r.bank_memo, NULL::text AS reference, b.paid_on,
                    r.created_at AS advised_at, p.updated_at,
                    jsonb_build_array(jsonb_build_object(
                      'id', b.id, 'number', b.invoice_number, 'date', b.invoice_date,
                      'invoiced_cents', b.amount_cents, 'paid_cents', p.amount_cents
                    )) AS invoices
               FROM payments p
               JOIN bills b ON b.id = p.bill_id AND b.org_id = p.org_id
               JOIN vendor_payees payee
                 ON payee.id = p.payee_id AND payee.org_id = p.org_id AND payee.vendor_id = b.vendor_id
               LEFT JOIN remittances r
                 ON r.org_id = p.org_id AND r.kind = 'bank' AND r.source_id = p.id AND r.group_id IS NULL
              WHERE p.org_id = $1 AND b.vendor_id = $2 AND p.group_id IS NULL
                AND p.status IN ('sent', 'returned')
                AND ($3::uuid IS NULL OR p.id = $3)
              ORDER BY COALESCE(b.paid_on, (r.created_at AT TIME ZONE 'UTC')::date,
                                (p.updated_at AT TIME ZONE 'UTC')::date) DESC, p.id DESC
              LIMIT $4",
        )
        .bind(self.org_id)
        .bind(self.vendor_id)
        .bind(only)
        .bind(limit)
        .fetch_all(&mut **tx)
        .await?;
        rows.iter().map(scoped_payment).collect()
    }

    async fn group_payments(
        &self,
        tx: &mut Tx,
        only: Option<Uuid>,
        limit: i64,
    ) -> anyhow::Result<Vec<ScopedPayment>> {
        let rows = sqlx::query(
            "SELECT g.id, 'bank' AS kind, g.method, g.amount_cents,
                    (g.status = 'returned' OR COALESCE(r.payment_later, '') = 'returned') AS returned,
                    payee.destination, r.bank_memo, NULL::text AS reference,
                    (SELECT max(b.paid_on) FROM payments p
                       JOIN bills b ON b.id = p.bill_id AND b.org_id = p.org_id
                      WHERE p.org_id = g.org_id AND p.group_id = g.id AND b.vendor_id = g.vendor_id) AS paid_on,
                    r.created_at AS advised_at, g.updated_at,
                    COALESCE((
                      SELECT jsonb_agg(jsonb_build_object(
                               'id', b.id, 'number', b.invoice_number, 'date', b.invoice_date,
                               'invoiced_cents', b.amount_cents, 'paid_cents', p.amount_cents
                             ) ORDER BY b.invoice_number, b.id)
                        FROM payments p
                        JOIN bills b ON b.id = p.bill_id AND b.org_id = p.org_id
                       WHERE p.org_id = g.org_id AND p.group_id = g.id AND b.vendor_id = g.vendor_id
                         AND p.status IN ('sent', 'returned')
                    ), '[]'::jsonb) AS invoices
               FROM payment_groups g
               JOIN vendor_payees payee
                 ON payee.id = g.payee_id AND payee.org_id = g.org_id AND payee.vendor_id = g.vendor_id
               LEFT JOIN remittances r
                 ON r.org_id = g.org_id AND r.kind = 'bank' AND r.source_id = g.id
              WHERE g.org_id = $1 AND g.vendor_id = $2
                AND g.status IN ('sent', 'returned')
                AND ($3::uuid IS NULL OR g.id = $3)
              ORDER BY COALESCE(
                         (SELECT max(b.paid_on) FROM payments p
                            JOIN bills b ON b.id = p.bill_id AND b.org_id = p.org_id
                           WHERE p.org_id = g.org_id AND p.group_id = g.id
                             AND b.vendor_id = g.vendor_id),
                         (r.created_at AT TIME ZONE 'UTC')::date,
                         (g.updated_at AT TIME ZONE 'UTC')::date
                       ) DESC, g.id DESC
              LIMIT $4",
        )
        .bind(self.org_id)
        .bind(self.vendor_id)
        .bind(only)
        .bind(limit)
        .fetch_all(&mut **tx)
        .await?;
        rows.iter().map(scoped_payment).collect()
    }

    async fn card_payments(
        &self,
        tx: &mut Tx,
        only: Option<Uuid>,
        limit: i64,
    ) -> anyhow::Result<Vec<ScopedPayment>> {
        let rows = sqlx::query(
            "SELECT c.id, 'card' AS kind, 'card' AS method, c.amount_cents, false AS returned,
                    k.last_four AS destination, NULL::text AS bank_memo, NULL::text AS reference,
                    NULL::date AS paid_on, c.posted_at AS advised_at, c.updated_at,
                    jsonb_agg(jsonb_build_object(
                      'id', b.id, 'number', b.invoice_number, 'date', b.invoice_date,
                      'invoiced_cents', b.amount_cents, 'paid_cents', l.amount_cents
                    ) ORDER BY b.invoice_number, b.id) AS invoices
               FROM card_charges c
               JOIN vendor_cards k
                 ON k.id = c.vendor_card_id AND k.org_id = c.org_id AND k.vendor_id = c.vendor_id
               JOIN card_charge_bills l
                 ON l.charge_id = c.id AND l.org_id = c.org_id
               JOIN bills b
                 ON b.id = l.bill_id AND b.org_id = c.org_id AND b.vendor_id = c.vendor_id
              WHERE c.org_id = $1 AND c.vendor_id = $2
                AND c.status = 'posted' AND c.dismissed_at IS NULL
                AND ($3::uuid IS NULL OR c.id = $3)
              GROUP BY c.id, k.last_four
              ORDER BY COALESCE((c.posted_at AT TIME ZONE 'UTC')::date,
                                (c.updated_at AT TIME ZONE 'UTC')::date) DESC, c.id DESC
              LIMIT $4",
        )
        .bind(self.org_id)
        .bind(self.vendor_id)
        .bind(only)
        .bind(limit)
        .fetch_all(&mut **tx)
        .await?;
        rows.iter().map(scoped_payment).collect()
    }

    async fn outside_payments(
        &self,
        tx: &mut Tx,
        only: Option<Uuid>,
        limit: i64,
    ) -> anyhow::Result<Vec<ScopedPayment>> {
        let rows = sqlx::query(
            "SELECT b.id, 'outside' AS kind, COALESCE(b.paid_method, 'other') AS method, b.amount_cents,
                    false AS returned, NULL::text AS destination, NULL::text AS bank_memo,
                    b.paid_reference AS reference, b.paid_on, NULL::timestamptz AS advised_at,
                    (b.paid_on::timestamp AT TIME ZONE 'UTC') AS updated_at,
                    jsonb_build_array(jsonb_build_object(
                      'id', b.id, 'number', b.invoice_number, 'date', b.invoice_date,
                      'invoiced_cents', b.amount_cents, 'paid_cents', b.amount_cents
                    )) AS invoices
               FROM bills b
              WHERE b.org_id = $1 AND b.vendor_id = $2
                AND b.state = 'paid' AND b.paid_on IS NOT NULL
                AND NOT EXISTS (
                      SELECT 1 FROM payments p
                       WHERE p.org_id = b.org_id AND p.bill_id = b.id AND p.status = 'sent')
                AND NOT EXISTS (
                      SELECT 1 FROM card_charge_bills l
                      JOIN card_charges c ON c.id = l.charge_id AND c.org_id = l.org_id
                       WHERE l.org_id = b.org_id AND l.bill_id = b.id
                         AND c.status = 'posted' AND c.dismissed_at IS NULL)
                AND ($3::uuid IS NULL OR b.id = $3)
              ORDER BY b.paid_on DESC, b.id DESC
              LIMIT $4",
        )
        .bind(self.org_id)
        .bind(self.vendor_id)
        .bind(only)
        .bind(limit)
        .fetch_all(&mut **tx)
        .await?;
        rows.iter().map(scoped_payment).collect()
    }
}

/// A search against this vendor's invoices. Built by the portal command
/// from `portal_invoice`. Empty `text` matches every bill.
#[derive(Debug, Clone, Copy)]
pub struct InvoiceSearch<'a> {
    pub text: &'a str,
    pub like: &'a str,
    pub key: &'a str,
    pub amount_cents: Option<i64>,
}

/// An inbox invoice. Only the fields a vendor may see, plus when it arrived
/// so the list can be ordered. Not serialized.
#[derive(Debug, Clone)]
pub struct UnbilledInvoice {
    pub id: Uuid,
    pub received_at: DateTime<Utc>,
    pub invoice_number: String,
    pub invoice_date: NaiveDate,
    pub due_date: Option<NaiveDate>,
    pub amount_cents: i64,
}

#[derive(Debug, Clone)]
pub struct PortalPayment {
    pub bill_id: Uuid,
    pub status: String,
    pub method: String,
    pub destination: String,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone)]
pub struct PortalCard {
    pub bill_id: Uuid,
    pub status: String,
    pub last_four: String,
    pub posted_at: Option<DateTime<Utc>>,
}

/// A settled payment inside a portal scope. Not serialized: the command
/// narrows it through `portal_payment::publish`.
#[derive(Debug, Clone)]
pub struct ScopedPayment {
    pub id: Uuid,
    /// `bank`, `card`, or `outside`.
    pub kind: String,
    pub method: String,
    pub amount_cents: i64,
    pub returned: bool,
    pub destination: Option<String>,
    pub bank_memo: Option<String>,
    pub reference: Option<String>,
    pub paid_on: Option<NaiveDate>,
    pub advised_at: Option<DateTime<Utc>>,
    pub updated_at: DateTime<Utc>,
    pub invoices: Vec<ScopedPaymentInvoice>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ScopedPaymentInvoice {
    pub id: Uuid,
    pub number: String,
    pub date: NaiveDate,
    pub invoiced_cents: i64,
    pub paid_cents: i64,
}

#[derive(Debug, Clone)]
pub struct ScopedCredit {
    pub bill_id: Uuid,
    pub number: String,
    pub amount_cents: i64,
}

fn scoped_payment(r: &PgRow) -> anyhow::Result<ScopedPayment> {
    let invoices: Value = r.get("invoices");
    Ok(ScopedPayment {
        id: r.get("id"),
        kind: r.get("kind"),
        method: r.get("method"),
        amount_cents: r.get("amount_cents"),
        returned: r.get("returned"),
        destination: r.get("destination"),
        bank_memo: r.get("bank_memo"),
        reference: r.get("reference"),
        paid_on: r.get("paid_on"),
        advised_at: r.get("advised_at"),
        updated_at: r.get("updated_at"),
        invoices: serde_json::from_value(invoices)?,
    })
}

/// A dispute the vendor may see: the amount withheld and the note a person
/// wrote for them. `open` is true only while the dispute itself is open.
/// The internal reason is not a field.
#[derive(Debug, Clone)]
pub struct VendorDispute {
    pub bill_id: Uuid,
    pub disputed_cents: i64,
    pub vendor_note: Option<String>,
    pub open: bool,
}

#[derive(Debug, Clone)]
pub struct PortalMessage {
    pub id: Uuid,
    pub direction: String,
    pub body: String,
    pub author_actor: String,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone)]
pub struct PortalAttachment {
    pub message_id: Uuid,
    pub document_id: Uuid,
    pub filename: String,
    pub kind: String,
}

/// A file on a message. `storage_key` is how the server signs a download
/// link; it is not returned to the vendor.
#[derive(Debug, Clone)]
pub struct PortalFile {
    pub id: Uuid,
    pub filename: String,
    pub content_type: String,
    pub storage_key: String,
    pub kind: String,
}

/// A vendor-visible bill field. The key selects the value; the portal
/// response shows `label` only.
#[derive(Debug, Clone)]
pub struct VisibleField {
    pub key: String,
    pub label: String,
}

#[derive(Deserialize)]
struct Glance {
    #[serde(default)]
    kind: Kind,
    #[serde(default)]
    invoice_number: Option<String>,
    #[serde(default)]
    invoice_date: Option<NaiveDate>,
    #[serde(default)]
    due_date: Option<NaiveDate>,
    #[serde(default)]
    total_cents: Option<i64>,
}

/// Drops a reading that is not, on a second look, one high-confidence
/// invoice for this vendor with a number, a date, and a positive total.
fn unbilled_from(vendor: Uuid, row: &PgRow) -> Option<UnbilledInvoice> {
    let matched = serde_json::from_value::<VendorMatch<Uuid>>(row.get("vendor_match")).ok()?;
    match matched {
        VendorMatch::Matched {
            vendor_id,
            confidence: Confidence::High,
            ..
        } if vendor_id == vendor => {}
        _ => return None,
    }
    let invoices: Option<Value> = row.get("invoices");
    if invoices
        .as_ref()
        .and_then(Value::as_array)
        .is_some_and(|items| items.len() > 1)
    {
        return None;
    }
    let glance: Glance = serde_json::from_value(row.get("draft")).ok()?;
    if glance.kind != Kind::Invoice {
        return None;
    }
    let invoice_number = glance.invoice_number.unwrap_or_default();
    if payvy_domain::bills::invoice_key(&invoice_number).is_empty() {
        return None;
    }
    let invoice_date = glance.invoice_date?;
    let amount_cents = glance.total_cents.filter(|cents| *cents > 0)?;
    Some(UnbilledInvoice {
        id: row.get("id"),
        received_at: row.get("received_at"),
        invoice_number,
        invoice_date,
        due_date: glance.due_date,
        amount_cents,
    })
}

/// A portal session's reach. Carries nothing else.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PortalSession {
    pub org_id: Uuid,
    pub vendor_id: Uuid,
    pub contact_id: Uuid,
}

/// Why opening a link didn't sign in. Each answers the vendor the same.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotOpened {
    /// Unknown, used, revoked or expired.
    Invalid,
    /// The contact was removed or lost access, or the portal is off.
    Refused,
}

pub struct OpenPortalLink<'a> {
    pub link_hash: &'a str,
    pub session_hash: &'a str,
    pub at: DateTime<Utc>,
    pub session_expires_at: DateTime<Utc>,
}

impl Store {
    /// The companies and contacts an address (by hash) is a live contact
    /// with portal access at, before any company is known.
    pub async fn portal_routes(&self, email_hash: &str) -> anyhow::Result<Vec<(Uuid, Uuid)>> {
        let rows = sqlx::query(
            "SELECT org_id, contact_id FROM portal_contact_routes WHERE email_hash = $1
             ORDER BY org_id, contact_id LIMIT 20",
        )
        .bind(email_hash)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .iter()
            .map(|r| (r.get("org_id"), r.get("contact_id")))
            .collect())
    }

    /// Opens a portal link, once, and starts a session: the link is used,
    /// the contact checked through [`scope`], the session written and the
    /// sign-in recorded as an event by the contact, in one transaction.
    /// Refused links are left as they were.
    pub async fn open_portal_link(
        &self,
        o: &OpenPortalLink<'_>,
    ) -> anyhow::Result<Result<(PortalSession, LinkKind), NotOpened>> {
        let mut tx = self.pool.begin().await?;
        let row = sqlx::query(
            "UPDATE portal_links SET used_at = $2
             WHERE token_hash = $1 AND used_at IS NULL AND revoked_at IS NULL AND expires_at > $2
             RETURNING kind, org_id, vendor_id, contact_id",
        )
        .bind(o.link_hash)
        .bind(o.at)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(row) = row else {
            return Ok(Err(NotOpened::Invalid));
        };
        let kind = if row.get::<String, _>("kind") == "invite" {
            LinkKind::Invite
        } else {
            LinkKind::SignIn
        };
        let session = PortalSession {
            org_id: row.get("org_id"),
            vendor_id: row.get("vendor_id"),
            contact_id: row.get("contact_id"),
        };
        let mut tx = Self::scope(tx, session.org_id).await?;
        if scope(
            &mut tx,
            session.org_id,
            session.vendor_id,
            session.contact_id,
        )
        .await?
        .is_none()
        {
            tx.rollback().await?;
            return Ok(Err(NotOpened::Refused));
        }
        sqlx::query(
            "INSERT INTO portal_sessions
               (token_hash, org_id, vendor_id, contact_id, created_at, expires_at, last_seen_at)
             VALUES ($1, $2, $3, $4, $5, $6, $5)",
        )
        .bind(o.session_hash)
        .bind(session.org_id)
        .bind(session.vendor_id)
        .bind(session.contact_id)
        .bind(o.at)
        .bind(o.session_expires_at)
        .execute(&mut *tx)
        .await?;
        crate::append_event(
            &mut tx,
            session.org_id,
            "portal.signed_in",
            Some(session.vendor_id),
            &actor_name(session.contact_id),
            &serde_json::json!({
                "vendor_id": session.vendor_id,
                "contact_id": session.contact_id,
                "via": kind.as_str(),
            }),
            o.at,
        )
        .await?;
        tx.commit().await?;
        Ok(Ok((session, kind)))
    }

    /// The session a cookie carries, if it is live: started under 12 hours
    /// ago (its `expires_at`), seen within `idle`, its contact still
    /// allowed in through [`scope`]. Marks it seen.
    pub async fn portal_session(
        &self,
        session_hash: &str,
        at: DateTime<Utc>,
        idle: chrono::Duration,
    ) -> anyhow::Result<Option<PortalSession>> {
        let mut tx = self.pool.begin().await?;
        let row = sqlx::query(
            "SELECT org_id, vendor_id, contact_id FROM portal_sessions
              WHERE token_hash = $1 AND ended_at IS NULL AND expires_at > $2 AND last_seen_at > $3
              FOR UPDATE",
        )
        .bind(session_hash)
        .bind(at)
        .bind(at - idle)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let session = PortalSession {
            org_id: row.get("org_id"),
            vendor_id: row.get("vendor_id"),
            contact_id: row.get("contact_id"),
        };
        let mut tx = Self::scope(tx, session.org_id).await?;
        if scope(
            &mut tx,
            session.org_id,
            session.vendor_id,
            session.contact_id,
        )
        .await?
        .is_none()
        {
            tx.rollback().await?;
            return Ok(None);
        }
        sqlx::query("UPDATE portal_sessions SET last_seen_at = $2 WHERE token_hash = $1")
            .bind(session_hash)
            .bind(at)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(Some(session))
    }

    /// Signs a portal session out, recording it as the contact's event.
    pub async fn end_portal_session(
        &self,
        session_hash: &str,
        at: DateTime<Utc>,
    ) -> anyhow::Result<()> {
        let mut tx = self.pool.begin().await?;
        let row = sqlx::query(
            "UPDATE portal_sessions SET ended_at = $2
              WHERE token_hash = $1 AND ended_at IS NULL AND expires_at > $2
              RETURNING org_id, vendor_id, contact_id",
        )
        .bind(session_hash)
        .bind(at)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(row) = row else {
            tx.rollback().await?;
            return Ok(());
        };
        let (org, vendor, contact): (Uuid, Uuid, Uuid) = (
            row.get("org_id"),
            row.get("vendor_id"),
            row.get("contact_id"),
        );
        let mut tx = Self::scope(tx, org).await?;
        crate::append_event(
            &mut tx,
            org,
            "portal.signed_out",
            Some(vendor),
            &actor_name(contact),
            &serde_json::json!({ "vendor_id": vendor, "contact_id": contact }),
            at,
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }
}
