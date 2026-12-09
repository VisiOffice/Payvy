//! Payment details a vendor contact gives in the vendor portal (#184,
//! migration 0083).
//!
//! The vendor's own reads and writes are methods on [`PortalScope`], like
//! every portal read: each binds the company and the vendor in its SQL. The
//! company's reads (Waiting on you, the vendor page) and a person's
//! decisions are plain functions in the company's scoped transaction.
//!
//! The sealed details are written once and read once: [`take_sealed`]
//! returns them while deleting them and recording the one attempt to create
//! the beneficiary from them (#213). Otherwise they are deleted when the
//! submission closes. Only the masked display, the last four and the
//! destination fingerprint come back from any other read.

use chrono::{DateTime, Utc};
use serde::Serialize;
use sqlx::{Row, postgres::PgRow};
use uuid::Uuid;

use crate::Tx;
use crate::portal::PortalScope;

/// A submission, with what its status is derived from: the bank's
/// invitation and the payee proposal it became.
#[derive(Debug, Clone, Serialize)]
pub struct PaymentDetails {
    pub id: Uuid,
    pub vendor_id: Uuid,
    pub contact_id: Uuid,
    pub connection_id: Uuid,
    pub route: String,
    pub method: String,
    pub invite_id: Option<Uuid>,
    pub entity_type: Option<String>,
    /// Masked: `USD ACH ••4321`. Held details only.
    pub destination: Option<String>,
    pub last_four: Option<String>,
    pub fingerprint: Option<String>,
    pub outcome: Option<String>,
    /// Held: Payvy's one attempt to create the beneficiary from the held
    /// values (`sending`, `unclear`, `created`, `refused`), if made.
    pub create_attempt: Option<String>,
    pub expires_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub created_by: String,
    pub closed_at: Option<DateTime<Utc>>,
    pub closed_by: Option<String>,
    /// Whether sealed details are still held.
    pub holding: bool,
    pub invite_status: Option<String>,
    /// The payee proposal it became, if any.
    pub proposal_id: Option<Uuid>,
    pub proposal_status: Option<String>,
    /// The proposal's masked destination (`…4821`).
    pub proposal_destination: Option<String>,
}

macro_rules! details_cols {
    () => {
        "d.id, d.vendor_id, d.contact_id, d.connection_id, d.route, d.method, d.invite_id,
         d.entity_type, d.destination, d.last_four, d.fingerprint, d.outcome, d.create_attempt, d.expires_at,
         d.created_at, d.created_by, d.closed_at, d.closed_by,
         (d.details_sealed IS NOT NULL) AS holding,
         i.status AS invite_status,
         p.id AS proposal_id, p.status AS proposal_status, p.destination AS proposal_destination
         FROM portal_payment_details d
         LEFT JOIN vendor_payee_invites i ON i.id = d.invite_id AND i.org_id = d.org_id
         LEFT JOIN vendor_payees p ON p.id = COALESCE(d.payee_id, i.proposal_id) AND p.org_id = d.org_id"
    };
}

fn details_from(r: &PgRow) -> PaymentDetails {
    PaymentDetails {
        id: r.get("id"),
        vendor_id: r.get("vendor_id"),
        contact_id: r.get("contact_id"),
        connection_id: r.get("connection_id"),
        route: r.get("route"),
        method: r.get("method"),
        invite_id: r.get("invite_id"),
        entity_type: r.get("entity_type"),
        destination: r.get("destination"),
        last_four: r.get("last_four"),
        fingerprint: r.get("fingerprint"),
        outcome: r.get("outcome"),
        create_attempt: r.get("create_attempt"),
        expires_at: r.get("expires_at"),
        created_at: r.get("created_at"),
        created_by: r.get("created_by"),
        closed_at: r.get("closed_at"),
        closed_by: r.get("closed_by"),
        holding: r.get("holding"),
        invite_status: r.get("invite_status"),
        proposal_id: r.get("proposal_id"),
        proposal_status: r.get("proposal_status"),
        proposal_destination: r.get("proposal_destination"),
    }
}

/// A new submission. The scope supplies the company, vendor and contact.
pub struct NewPaymentDetails<'a> {
    pub id: Uuid,
    pub connection_id: Uuid,
    pub route: &'a str,
    pub method: &'a str,
    pub invite_id: Option<Uuid>,
    pub entity_type: Option<&'a str>,
    pub destination: Option<&'a str>,
    pub last_four: Option<&'a str>,
    pub fingerprint: Option<&'a str>,
    pub details_sealed: Option<&'a [u8]>,
    pub expires_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub created_by: &'a str,
}

impl PortalScope {
    /// This vendor's submissions, newest first.
    pub async fn payment_details(
        &self,
        tx: &mut Tx,
        limit: i64,
    ) -> anyhow::Result<Vec<PaymentDetails>> {
        let rows = sqlx::query(concat!(
            "SELECT ",
            details_cols!(),
            " WHERE d.org_id = $1 AND d.vendor_id = $2
              ORDER BY d.created_at DESC, d.id DESC LIMIT $3"
        ))
        .bind(self.org_id())
        .bind(self.vendor_id())
        .bind(limit)
        .fetch_all(&mut **tx)
        .await?;
        Ok(rows.iter().map(details_from).collect())
    }

    /// Locks this vendor's row, so two submissions at once see each other.
    pub async fn lock_vendor(&self, tx: &mut Tx) -> anyhow::Result<()> {
        sqlx::query("SELECT 1 FROM vendors WHERE org_id = $1 AND id = $2 FOR UPDATE")
            .bind(self.org_id())
            .bind(self.vendor_id())
            .execute(&mut **tx)
            .await?;
        Ok(())
    }

    /// How many submissions this vendor made since `since`, every contact
    /// and route together.
    pub async fn payment_details_since(
        &self,
        tx: &mut Tx,
        since: DateTime<Utc>,
    ) -> anyhow::Result<i64> {
        Ok(sqlx::query_scalar(
            "SELECT count(*) FROM portal_payment_details
              WHERE org_id = $1 AND vendor_id = $2 AND created_at > $3",
        )
        .bind(self.org_id())
        .bind(self.vendor_id())
        .bind(since)
        .fetch_one(&mut **tx)
        .await?)
    }

    /// Closes this vendor's open held submission, if any, as replaced by a
    /// newer one, deleting its sealed details. Returns its id.
    pub async fn replace_held(
        &self,
        tx: &mut Tx,
        at: DateTime<Utc>,
        by: &str,
    ) -> anyhow::Result<Option<Uuid>> {
        Ok(sqlx::query_scalar(
            "UPDATE portal_payment_details
                SET outcome = 'replaced', details_sealed = NULL, closed_at = $3, closed_by = $4
              WHERE org_id = $1 AND vendor_id = $2 AND route = 'held' AND outcome IS NULL
              RETURNING id",
        )
        .bind(self.org_id())
        .bind(self.vendor_id())
        .bind(at)
        .bind(by)
        .fetch_optional(&mut **tx)
        .await?)
    }

    /// Records a submission from this scope's contact for this vendor.
    pub async fn insert_payment_details(
        &self,
        tx: &mut Tx,
        new: &NewPaymentDetails<'_>,
    ) -> anyhow::Result<PaymentDetails> {
        sqlx::query(
            "INSERT INTO portal_payment_details
                (id, org_id, vendor_id, contact_id, connection_id, route, method, invite_id,
                 entity_type, destination, last_four, fingerprint, details_sealed, expires_at,
                 created_at, created_by)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16)",
        )
        .bind(new.id)
        .bind(self.org_id())
        .bind(self.vendor_id())
        .bind(self.contact_id())
        .bind(new.connection_id)
        .bind(new.route)
        .bind(new.method)
        .bind(new.invite_id)
        .bind(new.entity_type)
        .bind(new.destination)
        .bind(new.last_four)
        .bind(new.fingerprint)
        .bind(new.details_sealed)
        .bind(new.expires_at)
        .bind(new.created_at)
        .bind(new.created_by)
        .execute(&mut **tx)
        .await?;
        let row = sqlx::query(concat!(
            "SELECT ",
            details_cols!(),
            " WHERE d.org_id = $1 AND d.vendor_id = $2 AND d.id = $3"
        ))
        .bind(self.org_id())
        .bind(self.vendor_id())
        .bind(new.id)
        .fetch_one(&mut **tx)
        .await?;
        Ok(details_from(&row))
    }
}

/// Held details nobody has decided on yet, oldest first: Waiting on you.
pub async fn open_held(tx: &mut Tx) -> anyhow::Result<Vec<PaymentDetails>> {
    let rows = sqlx::query(concat!(
        "SELECT ",
        details_cols!(),
        " WHERE d.route = 'held' AND d.outcome IS NULL ORDER BY d.created_at, d.id"
    ))
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.iter().map(details_from).collect())
}

/// A vendor's submissions, newest first, for its page.
pub async fn for_vendor(
    tx: &mut Tx,
    vendor: Uuid,
    limit: i64,
) -> anyhow::Result<Vec<PaymentDetails>> {
    let rows = sqlx::query(concat!(
        "SELECT ",
        details_cols!(),
        " WHERE d.vendor_id = $1 ORDER BY d.created_at DESC, d.id DESC LIMIT $2"
    ))
    .bind(vendor)
    .bind(limit)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.iter().map(details_from).collect())
}

/// One submission, its row locked.
pub async fn lock(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<PaymentDetails>> {
    sqlx::query("SELECT 1 FROM portal_payment_details WHERE id = $1 FOR UPDATE")
        .bind(id)
        .execute(&mut **tx)
        .await?;
    let row = sqlx::query(concat!("SELECT ", details_cols!(), " WHERE d.id = $1"))
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
    Ok(row.as_ref().map(details_from))
}

/// Closes an open held submission and deletes its sealed details. False
/// when it was not open.
pub async fn close_held(
    tx: &mut Tx,
    id: Uuid,
    outcome: &str,
    at: DateTime<Utc>,
    by: &str,
) -> anyhow::Result<bool> {
    Ok(sqlx::query(
        "UPDATE portal_payment_details
            SET outcome = $2, details_sealed = NULL, closed_at = $3, closed_by = $4
          WHERE id = $1 AND route = 'held' AND outcome IS NULL",
    )
    .bind(id)
    .bind(outcome)
    .bind(at)
    .bind(by)
    .execute(&mut **tx)
    .await?
    .rows_affected()
        == 1)
}

/// Open held submissions whose hold ran out by `now`, their rows locked.
pub async fn lapsed_held(tx: &mut Tx, now: DateTime<Utc>) -> anyhow::Result<Vec<(Uuid, Uuid)>> {
    let rows = sqlx::query(
        "SELECT id, vendor_id FROM portal_payment_details
          WHERE route = 'held' AND outcome IS NULL AND expires_at <= $1
          ORDER BY expires_at, id FOR UPDATE",
    )
    .bind(now)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows
        .iter()
        .map(|r| (r.get("id"), r.get("vendor_id")))
        .collect())
}

/// Who hears that a vendor's payment details changed: its live contacts
/// who may sign in to the portal, (email, name), oldest first.
pub async fn notice_contacts(
    tx: &mut Tx,
    vendor: Uuid,
) -> anyhow::Result<Vec<(Uuid, String, String)>> {
    let rows = sqlx::query(
        "SELECT id, email, name FROM vendor_contacts
          WHERE vendor_id = $1 AND removed_at IS NULL AND portal_access
          ORDER BY added_at, id",
    )
    .bind(vendor)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows
        .iter()
        .map(|r| (r.get("id"), r.get("email"), r.get("name")))
        .collect())
}

/// When a person accepts a payee whose destination fingerprint is that of
/// the vendor's open held submission on the same connection (they entered
/// the same details, or #213 created the beneficiary from them), closes it
/// as accepted by that payee and deletes its sealed details. Returns its id.
pub async fn settle_held(
    tx: &mut Tx,
    vendor: Uuid,
    connection: Uuid,
    fingerprint: &str,
    payee: Uuid,
    at: DateTime<Utc>,
    by: &str,
) -> anyhow::Result<Option<Uuid>> {
    Ok(sqlx::query_scalar(
        "UPDATE portal_payment_details
            SET outcome = 'accepted', payee_id = $4, details_sealed = NULL, closed_at = $5, closed_by = $6
          WHERE vendor_id = $1 AND connection_id = $2 AND fingerprint = $3
            AND route = 'held' AND outcome IS NULL
          RETURNING id",
    )
    .bind(vendor)
    .bind(connection)
    .bind(fingerprint)
    .bind(payee)
    .bind(at)
    .bind(by)
    .fetch_optional(&mut **tx)
    .await?)
}

/// The submission that started invitation `invite`, if a vendor contact
/// started it from the portal.
pub async fn for_invite(tx: &mut Tx, invite: Uuid) -> anyhow::Result<Option<PaymentDetails>> {
    let row = sqlx::query(concat!(
        "SELECT ",
        details_cols!(),
        " WHERE d.invite_id = $1 AND d.route = 'bank_invite'"
    ))
    .bind(invite)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.as_ref().map(details_from))
}

/// The one read of held sealed details: returns them and, in the same
/// statement, deletes them and records that Payvy is creating the
/// beneficiary from them (`sending`). The caller commits that before
/// asking the bank, so they are never sent twice. None unless the
/// submission is open, still holds them and was never tried.
pub async fn take_sealed(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<Vec<u8>>> {
    Ok(sqlx::query_scalar(
        "WITH old AS (
             SELECT id, details_sealed FROM portal_payment_details
              WHERE id = $1 AND route = 'held' AND outcome IS NULL
                AND create_attempt IS NULL AND details_sealed IS NOT NULL
              FOR UPDATE)
         UPDATE portal_payment_details d
            SET create_attempt = 'sending', details_sealed = NULL
           FROM old WHERE d.id = old.id
         RETURNING old.details_sealed",
    )
    .bind(id)
    .fetch_optional(&mut **tx)
    .await?)
}

/// Records how the attempt to create the beneficiary ended
/// (`unclear` or `created`). False unless it was `sending`.
pub async fn set_create_attempt(tx: &mut Tx, id: Uuid, attempt: &str) -> anyhow::Result<bool> {
    Ok(sqlx::query(
        "UPDATE portal_payment_details SET create_attempt = $2
          WHERE id = $1 AND route = 'held' AND create_attempt = 'sending'",
    )
    .bind(id)
    .bind(attempt)
    .execute(&mut **tx)
    .await?
    .rows_affected()
        == 1)
}

/// Airwallex clearly refused to create the beneficiary (it created
/// nothing): closes the submission as refused. False unless it was being
/// sent.
pub async fn refuse_held(
    tx: &mut Tx,
    id: Uuid,
    at: DateTime<Utc>,
    by: &str,
) -> anyhow::Result<bool> {
    Ok(sqlx::query(
        "UPDATE portal_payment_details
            SET outcome = 'refused', create_attempt = 'refused', details_sealed = NULL,
                closed_at = $2, closed_by = $3
          WHERE id = $1 AND route = 'held' AND outcome IS NULL AND create_attempt = 'sending'",
    )
    .bind(id)
    .bind(at)
    .bind(by)
    .execute(&mut **tx)
    .await?
    .rows_affected()
        == 1)
}

/// Closes held submission `id` as accepted by payee `payee` (the
/// beneficiary Payvy created from it), whatever its fingerprint. False
/// when it was not open.
pub async fn settle_held_id(
    tx: &mut Tx,
    id: Uuid,
    payee: Uuid,
    at: DateTime<Utc>,
    by: &str,
) -> anyhow::Result<bool> {
    Ok(sqlx::query(
        "UPDATE portal_payment_details
            SET outcome = 'accepted', payee_id = $2, details_sealed = NULL,
                create_attempt = CASE WHEN create_attempt IS NULL THEN NULL ELSE 'created' END,
                closed_at = $3, closed_by = $4
          WHERE id = $1 AND route = 'held' AND outcome IS NULL",
    )
    .bind(id)
    .bind(payee)
    .bind(at)
    .bind(by)
    .execute(&mut **tx)
    .await?
    .rows_affected()
        == 1)
}

// ── What the company is told (#234) ─────────────────────────────────────────

/// A vendor contact changed where its vendor is paid, with no person
/// accepting it: Waiting on you until a person has seen it.
#[derive(Debug, Clone, Serialize)]
pub struct ChangeNotice {
    pub id: Uuid,
    pub vendor_id: Uuid,
    pub vendor_name: String,
    pub payee_id: Uuid,
    pub changed_by: String,
    pub previous_last_four: Option<String>,
    pub new_last_four: Option<String>,
    pub created_at: DateTime<Utc>,
    /// The bank the changed payee is at (#242).
    pub connection_id: Uuid,
    pub bank: String,
}

pub struct NewChangeNotice<'a> {
    pub id: Uuid,
    pub org_id: Uuid,
    pub vendor_id: Uuid,
    pub payee_id: Uuid,
    pub changed_by: &'a str,
    pub previous_last_four: Option<&'a str>,
    pub new_last_four: Option<&'a str>,
    pub created_at: DateTime<Utc>,
}

pub async fn insert_change_notice(tx: &mut Tx, n: &NewChangeNotice<'_>) -> anyhow::Result<()> {
    sqlx::query(
        "INSERT INTO payee_change_notices
            (id, org_id, vendor_id, payee_id, changed_by, previous_last_four, new_last_four, created_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
    )
    .bind(n.id)
    .bind(n.org_id)
    .bind(n.vendor_id)
    .bind(n.payee_id)
    .bind(n.changed_by)
    .bind(n.previous_last_four)
    .bind(n.new_last_four)
    .bind(n.created_at)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Notices nobody has marked seen, oldest first.
pub async fn unseen_change_notices(tx: &mut Tx) -> anyhow::Result<Vec<ChangeNotice>> {
    let rows = sqlx::query(
        "SELECT n.id, n.vendor_id, v.name AS vendor_name, n.payee_id, n.changed_by,
                n.previous_last_four, n.new_last_four, n.created_at,
                p.connection_id, c.account_name AS bank
           FROM payee_change_notices n
           JOIN vendors v ON v.id = n.vendor_id AND v.org_id = n.org_id
           JOIN vendor_payees p ON p.id = n.payee_id
           JOIN bank_connections c ON c.id = p.connection_id
          WHERE n.seen_at IS NULL
          ORDER BY n.created_at, n.id",
    )
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows
        .iter()
        .map(|r| ChangeNotice {
            id: r.get("id"),
            vendor_id: r.get("vendor_id"),
            vendor_name: r.get("vendor_name"),
            payee_id: r.get("payee_id"),
            changed_by: r.get("changed_by"),
            previous_last_four: r.get("previous_last_four"),
            new_last_four: r.get("new_last_four"),
            created_at: r.get("created_at"),
            connection_id: r.get("connection_id"),
            bank: r.get("bank"),
        })
        .collect())
}

/// Marks a notice seen. Its vendor, or None when it was missing or
/// already seen.
pub async fn see_change_notice(
    tx: &mut Tx,
    id: Uuid,
    at: DateTime<Utc>,
    by: &str,
) -> anyhow::Result<Option<Uuid>> {
    Ok(sqlx::query_scalar(
        "UPDATE payee_change_notices SET seen_at = $2, seen_by = $3
          WHERE id = $1 AND seen_at IS NULL RETURNING vendor_id",
    )
    .bind(id)
    .bind(at)
    .bind(by)
    .fetch_optional(&mut **tx)
    .await?)
}
