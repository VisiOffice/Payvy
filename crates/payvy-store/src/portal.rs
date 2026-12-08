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

use crate::{Store, Tx};
use chrono::{DateTime, Utc};
use serde::Serialize;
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
    pub updated_at: Option<DateTime<Utc>>,
    pub updated_by: Option<String>,
}

pub async fn settings(tx: &mut Tx, org: Uuid) -> anyhow::Result<PortalSettings> {
    let row = sqlx::query(
        "SELECT enabled, sender_name, updated_at, updated_by FROM portal_settings WHERE org_id = $1",
    )
    .bind(org)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row
        .map(|r| PortalSettings {
            enabled: r.get("enabled"),
            sender_name: r.get("sender_name"),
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

pub async fn set_settings(
    tx: &mut Tx,
    org: Uuid,
    enabled: bool,
    sender_name: Option<&str>,
    now: DateTime<Utc>,
    actor: &str,
) -> anyhow::Result<()> {
    sqlx::query(
        "INSERT INTO portal_settings (org_id, enabled, sender_name, updated_at, updated_by)
         VALUES ($1, $2, $3, $4, $5)
         ON CONFLICT (org_id) DO UPDATE SET enabled = $2, sender_name = $3, updated_at = $4, updated_by = $5",
    )
    .bind(org)
    .bind(enabled)
    .bind(sender_name)
    .bind(now)
    .bind(actor)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Ends every portal session and revokes every unused link of the company
/// (the portal was turned off). Returns (sessions, links).
pub async fn end_all(tx: &mut Tx, org: Uuid, now: DateTime<Utc>) -> anyhow::Result<(u64, u64)> {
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
    Ok((sessions, links))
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
}

/// Ends a contact's sessions, revokes its unused links and drops its route.
async fn cut_off(
    tx: &mut Tx,
    org: Uuid,
    contact: Uuid,
    now: DateTime<Utc>,
) -> anyhow::Result<Ended> {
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

    /// Who is signed in, for whom, at which company.
    pub async fn whoami(&self, tx: &mut Tx) -> anyhow::Result<Option<Whoami>> {
        let row = sqlx::query(
            "SELECT o.name AS company, v.name AS vendor, c.name AS contact_name, c.email AS contact_email
               FROM vendor_contacts c
               JOIN vendors v ON v.id = c.vendor_id AND v.org_id = c.org_id
               JOIN organizations o ON o.id = c.org_id
              WHERE c.org_id = $1 AND c.vendor_id = $2 AND c.id = $3",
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
