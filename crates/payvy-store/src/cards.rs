//! Cards on file (`vendor_cards`) and the charges the bank reports on them
//! (`card_charges`). Every query runs inside the caller's org-scoped
//! transaction (RLS).

use chrono::{DateTime, NaiveDate, Utc};
use payvy_domain::Cents;
use serde::Serialize;
use sqlx::Row;
use sqlx::postgres::PgRow;
use uuid::Uuid;

use crate::Tx;

#[derive(Debug, Clone, Serialize)]
pub struct VendorCard {
    pub id: Uuid,
    pub vendor_id: Uuid,
    pub connection_id: Uuid,
    pub card_id: String,
    pub last_four: String,
    pub nickname: Option<String>,
    pub kind: String,
    pub charges_from: NaiveDate,
    /// The vendor's general card, as opposed to one scoped to POs.
    pub general: bool,
    pub funding: String,
    /// When this card started following released bills, if it ever has.
    pub per_bill_since: Option<DateTime<Utc>>,
    /// Cursor timestamp of the last successful `card.sync` for this card.
    pub last_synced_at: Option<DateTime<Utc>>,
    pub status: String,
    pub reason: Option<String>,
    pub linked_by: String,
    pub linked_at: DateTime<Utc>,
    pub removed_by: Option<String>,
    pub removed_at: Option<DateTime<Utc>>,
}

macro_rules! card_cols {
    () => {
        "id, vendor_id, connection_id, card_id, last_four, nickname, kind, charges_from, general, funding, per_bill_since, last_synced_at, status, reason, linked_by, linked_at, removed_by, removed_at"
    };
}

fn card(r: &PgRow) -> VendorCard {
    VendorCard {
        id: r.get("id"),
        vendor_id: r.get("vendor_id"),
        connection_id: r.get("connection_id"),
        card_id: r.get("card_id"),
        last_four: r.get("last_four"),
        nickname: r.get("nickname"),
        kind: r.get("kind"),
        charges_from: r.get("charges_from"),
        general: r.get("general"),
        funding: r.get("funding"),
        per_bill_since: r.get("per_bill_since"),
        last_synced_at: r.get("last_synced_at"),
        status: r.get("status"),
        reason: r.get("reason"),
        linked_by: r.get("linked_by"),
        linked_at: r.get("linked_at"),
        removed_by: r.get("removed_by"),
        removed_at: r.get("removed_at"),
    }
}

pub struct NewVendorCard<'a> {
    pub vendor_id: Uuid,
    pub connection_id: Uuid,
    pub card_id: &'a str,
    pub last_four: &'a str,
    pub nickname: Option<&'a str>,
    pub kind: &'a str,
    pub charges_from: NaiveDate,
    pub general: bool,
    pub funding: &'a str,
    pub per_bill_since: Option<DateTime<Utc>>,
    pub reason: Option<&'a str>,
    pub linked_by: &'a str,
    pub linked_at: DateTime<Utc>,
}

pub async fn insert_vendor_card(
    tx: &mut Tx,
    org_id: Uuid,
    new: &NewVendorCard<'_>,
) -> anyhow::Result<VendorCard> {
    let row = sqlx::query(concat!(
        "INSERT INTO vendor_cards (id, org_id, vendor_id, connection_id, card_id, last_four, nickname,
                                   kind, charges_from, general, status, reason, linked_by, linked_at, funding, per_bill_since)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $13, 'active', $10, $11, $12, $14, $15) RETURNING ",
        card_cols!()
    ))
    .bind(Uuid::new_v4())
    .bind(org_id)
    .bind(new.vendor_id)
    .bind(new.connection_id)
    .bind(new.card_id)
    .bind(new.last_four)
    .bind(new.nickname)
    .bind(new.kind)
    .bind(new.charges_from)
    .bind(new.reason)
    .bind(new.linked_by)
    .bind(new.linked_at)
    .bind(new.general)
    .bind(new.funding)
    .bind(new.per_bill_since)
    .fetch_one(&mut **tx)
    .await?;
    Ok(card(&row))
}

/// The vendor's card on file, whatever connection it was linked under.
/// Changes to it take the company's bank lock (`lock_bank`).
pub async fn active_vendor_card(
    tx: &mut Tx,
    vendor_id: Uuid,
) -> anyhow::Result<Option<VendorCard>> {
    let row = sqlx::query(concat!(
        "SELECT ",
        card_cols!(),
        " FROM vendor_cards WHERE vendor_id = $1 AND status = 'active'"
    ))
    .bind(vendor_id)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.as_ref().map(card))
}

/// Every active card on file with this vendor, oldest first.
pub async fn active_vendor_cards(tx: &mut Tx, vendor_id: Uuid) -> anyhow::Result<Vec<VendorCard>> {
    let rows = sqlx::query(concat!(
        "SELECT ",
        card_cols!(),
        " FROM vendor_cards WHERE vendor_id = $1 AND status = 'active' ORDER BY linked_at, id"
    ))
    .bind(vendor_id)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.iter().map(card).collect())
}

/// The vendor's active general card, if any.
pub async fn general_vendor_card(
    tx: &mut Tx,
    vendor_id: Uuid,
) -> anyhow::Result<Option<VendorCard>> {
    let row = sqlx::query(concat!(
        "SELECT ",
        card_cols!(),
        " FROM vendor_cards WHERE vendor_id = $1 AND status = 'active' AND general"
    ))
    .bind(vendor_id)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.as_ref().map(card))
}

/// One active card by its id.
pub async fn vendor_card(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<VendorCard>> {
    let row = sqlx::query(concat!(
        "SELECT ",
        card_cols!(),
        " FROM vendor_cards WHERE id = $1"
    ))
    .bind(id)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.as_ref().map(card))
}

/// The purchase orders a card is scoped to.
pub async fn card_po_ids(tx: &mut Tx, card_id: Uuid) -> anyhow::Result<Vec<Uuid>> {
    Ok(sqlx::query_scalar(
        "SELECT po_id FROM vendor_card_pos WHERE vendor_card_id = $1 ORDER BY po_id",
    )
    .bind(card_id)
    .fetch_all(&mut **tx)
    .await?)
}

/// (po_id, po_number, service_address) a card is scoped to, for showing.
pub async fn card_pos(
    tx: &mut Tx,
    card_id: Uuid,
) -> anyhow::Result<Vec<(Uuid, String, Option<String>)>> {
    Ok(sqlx::query_as(
        "SELECT l.po_id, p.po_number, p.service_address FROM vendor_card_pos l
         JOIN purchase_orders p ON p.id = l.po_id WHERE l.vendor_card_id = $1 ORDER BY p.po_number",
    )
    .bind(card_id)
    .fetch_all(&mut **tx)
    .await?)
}

/// Replace a card's PO scope (also flips its general flag off).
pub async fn set_card_pos(
    tx: &mut Tx,
    org: Uuid,
    card_id: Uuid,
    po_ids: &[Uuid],
) -> anyhow::Result<()> {
    sqlx::query("DELETE FROM vendor_card_sites WHERE vendor_card_id=$1")
        .bind(card_id)
        .execute(&mut **tx)
        .await?;
    sqlx::query("DELETE FROM vendor_card_pos WHERE vendor_card_id = $1")
        .bind(card_id)
        .execute(&mut **tx)
        .await?;
    for po_id in po_ids {
        sqlx::query(
            "INSERT INTO vendor_card_pos (org_id, vendor_card_id, po_id) VALUES ($1, $2, $3)",
        )
        .bind(org)
        .bind(card_id)
        .bind(po_id)
        .execute(&mut **tx)
        .await?;
    }
    sqlx::query("UPDATE vendor_cards SET general = false WHERE id = $1")
        .bind(card_id)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

pub async fn set_card_general(tx: &mut Tx, card_id: Uuid) -> anyhow::Result<()> {
    sqlx::query("DELETE FROM vendor_card_sites WHERE vendor_card_id=$1")
        .bind(card_id)
        .execute(&mut **tx)
        .await?;
    sqlx::query("DELETE FROM vendor_card_pos WHERE vendor_card_id = $1")
        .bind(card_id)
        .execute(&mut **tx)
        .await?;
    sqlx::query("UPDATE vendor_cards SET general = true WHERE id = $1")
        .bind(card_id)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// The active card scoped to this PO, if any.
pub async fn card_for_po(tx: &mut Tx, po_id: Uuid) -> anyhow::Result<Option<VendorCard>> {
    let row = sqlx::query(concat!(
        "SELECT ",
        card_cols!(),
        " FROM vendor_cards k JOIN vendor_card_pos l ON l.vendor_card_id = k.id
         WHERE l.po_id = $1 AND k.status = 'active'"
    ))
    .bind(po_id)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.as_ref().map(card))
}

/// The vendor a card is on file with, at this connection.
pub async fn vendor_card_by_card(
    tx: &mut Tx,
    connection_id: Uuid,
    card_id: &str,
) -> anyhow::Result<Option<VendorCard>> {
    let row = sqlx::query(concat!(
        "SELECT ",
        card_cols!(),
        " FROM vendor_cards WHERE connection_id = $1 AND card_id = $2 AND status = 'active'"
    ))
    .bind(connection_id)
    .bind(card_id)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.as_ref().map(card))
}

/// Every card on file at this connection.
pub async fn vendor_cards_at(tx: &mut Tx, connection_id: Uuid) -> anyhow::Result<Vec<VendorCard>> {
    let rows = sqlx::query(concat!(
        "SELECT ",
        card_cols!(),
        " FROM vendor_cards WHERE connection_id = $1 AND status = 'active' ORDER BY linked_at"
    ))
    .bind(connection_id)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.iter().map(card).collect())
}

pub async fn remove_vendor_card(
    tx: &mut Tx,
    id: Uuid,
    by: &str,
    at: DateTime<Utc>,
) -> anyhow::Result<()> {
    sqlx::query("DELETE FROM vendor_card_sites WHERE vendor_card_id=$1")
        .bind(id)
        .execute(&mut **tx)
        .await?;
    sqlx::query("DELETE FROM vendor_card_pos WHERE vendor_card_id = $1")
        .bind(id)
        .execute(&mut **tx)
        .await?;
    sqlx::query(
        "UPDATE vendor_cards SET status = 'removed', removed_by = $2, removed_at = $3 WHERE id = $1",
    )
    .bind(id)
    .bind(by)
    .bind(at)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

#[derive(Debug, Clone, Serialize, serde::Deserialize)]
pub struct CardChargeBill {
    pub bill_id: Uuid,
    pub invoice_number: String,
    pub bill_state: String,
    pub amount_cents: Cents,
}

#[derive(Debug, Clone, Serialize)]
pub struct CardCharge {
    pub id: Uuid,
    pub connection_id: Uuid,
    pub vendor_card_id: Uuid,
    pub vendor_id: Uuid,
    pub vendor_name: String,
    pub last_four: String,
    pub transaction_id: String,
    pub amount_cents: Cents,
    pub status: String,
    pub counterparty: Option<String>,
    pub charged_at: DateTime<Utc>,
    pub posted_at: Option<DateTime<Utc>>,
    pub link: Option<String>,
    /// Single-bill convenience fields (Some when paired to exactly one bill).
    /// `bills` is the authoritative list of every bill this charge pays.
    pub bill_id: Option<Uuid>,
    pub invoice_number: Option<String>,
    /// The paid bill's state when paired to one bill: open, paid, …
    pub bill_state: Option<String>,
    pub bills: Vec<CardChargeBill>,
    pub rule: Option<String>,
    pub matched_by: Option<String>,
    pub matched_at: Option<DateTime<Utc>>,
    pub dismissed_by: Option<String>,
    pub dismissed_at: Option<DateTime<Utc>>,
    pub dismissed_reason: Option<String>,
    pub receipt_document_id: Option<Uuid>,
    pub receipt_filename: Option<String>,
    /// Recorded only for the yearly limit's offset; never shown.
    #[serde(skip_serializing)]
    pub history_only: bool,
}

impl CardCharge {
    pub fn is_matched(&self) -> bool {
        !self.bills.is_empty()
    }

    pub fn has_open_bills(&self) -> bool {
        self.bills.iter().any(|b| b.bill_state == "open")
    }
}

macro_rules! charge_select {
    () => {
        "SELECT c.id, c.connection_id, c.vendor_card_id, c.vendor_id, v.name AS vendor_name, k.last_four,
                c.transaction_id, c.amount_cents, c.status, c.counterparty, c.charged_at, c.posted_at,
                c.link, c.dismissed_by, c.dismissed_at, c.dismissed_reason, c.history_only,
                rd.id AS receipt_document_id, rd.filename AS receipt_filename,
                COALESCE(cb.bills, '[]'::jsonb) AS bills,
                cb.rule, cb.matched_by, cb.matched_at
         FROM card_charges c
         JOIN vendors v ON v.id = c.vendor_id
         JOIN vendor_cards k ON k.id = c.vendor_card_id
         LEFT JOIN documents rd ON rd.receipt_charge_id = c.id
         LEFT JOIN LATERAL (
             SELECT jsonb_agg(jsonb_build_object(
                        'bill_id', b.id,
                        'invoice_number', b.invoice_number,
                        'bill_state', b.state,
                        'amount_cents', l.amount_cents
                    ) ORDER BY b.invoice_number, b.id) AS bills,
                    min(l.rule) AS rule,
                    min(l.matched_by) AS matched_by,
                    min(l.matched_at) AS matched_at
               FROM card_charge_bills l
               JOIN bills b ON b.id = l.bill_id
              WHERE l.charge_id = c.id
         ) cb ON true "
    };
}

fn charge(r: &PgRow) -> CardCharge {
    let bills_json: serde_json::Value = r.get("bills");
    let bills: Vec<CardChargeBill> = serde_json::from_value(bills_json).unwrap_or_default();
    let single = (bills.len() == 1).then(|| &bills[0]);
    CardCharge {
        id: r.get("id"),
        connection_id: r.get("connection_id"),
        vendor_card_id: r.get("vendor_card_id"),
        vendor_id: r.get("vendor_id"),
        vendor_name: r.get("vendor_name"),
        last_four: r.get("last_four"),
        transaction_id: r.get("transaction_id"),
        amount_cents: r.get("amount_cents"),
        status: r.get("status"),
        counterparty: r.get("counterparty"),
        charged_at: r.get("charged_at"),
        posted_at: r.get("posted_at"),
        link: r.get("link"),
        bill_id: single.map(|b| b.bill_id),
        invoice_number: single.map(|b| b.invoice_number.clone()),
        bill_state: single.map(|b| b.bill_state.clone()),
        bills,
        rule: r.get("rule"),
        matched_by: r.get("matched_by"),
        matched_at: r.get("matched_at"),
        dismissed_by: r.get("dismissed_by"),
        dismissed_at: r.get("dismissed_at"),
        dismissed_reason: r.get("dismissed_reason"),
        receipt_document_id: r.get("receipt_document_id"),
        receipt_filename: r.get("receipt_filename"),
        history_only: r.get("history_only"),
    }
}

pub struct SeenCharge<'a> {
    pub connection_id: Uuid,
    pub vendor_card_id: Uuid,
    pub vendor_id: Uuid,
    pub transaction_id: &'a str,
    pub amount_cents: Cents,
    pub status: &'a str,
    pub counterparty: Option<&'a str>,
    pub charged_at: DateTime<Utc>,
    pub posted_at: Option<DateTime<Utc>>,
    pub link: Option<&'a str>,
    /// Recorded only for the yearly limit's prior-spend offset: never
    /// matched, listed or shown as waiting on a person.
    pub history_only: bool,
}

/// Row versions at the start of a bank read. Overlapping feeds may finish in
/// either order. A response may only replace the version it started from.
pub async fn charge_versions(
    tx: &mut Tx,
    connection: Uuid,
    cards: &[String],
    since: DateTime<Utc>,
) -> anyhow::Result<std::collections::HashMap<String, String>> {
    charge_versions_opt(tx, connection, cards, Some(since)).await
}

pub async fn charge_versions_opt(
    tx: &mut Tx,
    connection: Uuid,
    cards: &[String],
    since: Option<DateTime<Utc>>,
) -> anyhow::Result<std::collections::HashMap<String, String>> {
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT c.transaction_id, c.xmin::text FROM card_charges c
         JOIN vendor_cards k ON k.id=c.vendor_card_id
         WHERE c.connection_id=$1 AND k.card_id=ANY($2) AND ($3::timestamptz IS NULL OR c.charged_at >= $3)",
    )
    .bind(connection)
    .bind(cards)
    .bind(since)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.into_iter().collect())
}

/// Earliest still-pending charge timestamp for a linked card, so cursor-based
/// syncs still pick up clearing/reversal transitions on older authorizations.
pub async fn earliest_pending_charge_at(
    tx: &mut Tx,
    vendor_card_id: Uuid,
) -> anyhow::Result<Option<DateTime<Utc>>> {
    Ok(sqlx::query_scalar(
        "SELECT min(charged_at) FROM card_charges WHERE vendor_card_id = $1 AND status = 'pending'",
    )
    .bind(vendor_card_id)
    .fetch_one(&mut **tx)
    .await?)
}

/// Advances the `last_synced_at` cursor on a linked card.
pub async fn set_last_synced_at(
    tx: &mut Tx,
    vendor_card_id: Uuid,
    at: DateTime<Utc>,
) -> anyhow::Result<()> {
    sqlx::query(
        "UPDATE vendor_cards SET last_synced_at = GREATEST(COALESCE(last_synced_at, $2), $2) WHERE id = $1",
    )
    .bind(vendor_card_id)
    .bind(at)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Skips a charge changed by another transaction during the bank read.
/// Otherwise records the charge as the bank reports it now. Returns the charge and the
/// status and amount it had before (None when it is new). The vendor and card it was
/// first seen under stay, even if the card is later moved.
pub async fn record_charge(
    tx: &mut Tx,
    org_id: Uuid,
    seen: &SeenCharge<'_>,
    at: DateTime<Utc>,
    initial_version: Option<&str>,
) -> anyhow::Result<Option<(Uuid, Option<(String, Cents)>)>> {
    let before: Option<(Uuid, String, Cents, String)> = sqlx::query_as(
        "SELECT id, status, amount_cents, xmin::text FROM card_charges WHERE connection_id = $1 AND transaction_id = $2 FOR UPDATE",
    )
    .bind(seen.connection_id)
    .bind(seen.transaction_id)
    .fetch_optional(&mut **tx)
    .await?;
    if before.as_ref().map(|row| row.3.as_str()) != initial_version {
        return Ok(None);
    }
    if let Some((id, status, cents, _)) = before {
        sqlx::query(
            "UPDATE card_charges SET status = $2, amount_cents = $3, posted_at = $4,
                    link = COALESCE($5, link), counterparty = COALESCE($6, counterparty), updated_at = $7
             WHERE id = $1",
        )
        .bind(id)
        .bind(seen.status)
        .bind(seen.amount_cents)
        .bind(seen.posted_at)
        .bind(seen.link)
        .bind(seen.counterparty)
        .bind(at)
        .execute(&mut **tx)
        .await?;
        return Ok(Some((id, Some((status, cents)))));
    }
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO card_charges (id, org_id, connection_id, vendor_card_id, vendor_id, transaction_id,
                                   amount_cents, status, counterparty, charged_at, posted_at, link,
                                   created_at, updated_at, history_only)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $13, $14)",
    )
    .bind(id)
    .bind(org_id)
    .bind(seen.connection_id)
    .bind(seen.vendor_card_id)
    .bind(seen.vendor_id)
    .bind(seen.transaction_id)
    .bind(seen.amount_cents)
    .bind(seen.status)
    .bind(seen.counterparty)
    .bind(seen.charged_at)
    .bind(seen.posted_at)
    .bind(seen.link)
    .bind(at)
    .bind(seen.history_only)
    .execute(&mut **tx)
    .await?;
    Ok(Some((id, None)))
}

/// Locks the charge for the rest of the transaction. A history-only
/// charge answers as if missing: it is not a person's to decide.
pub async fn get_charge(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<CardCharge>> {
    sqlx::query("SELECT 1 FROM card_charges WHERE id = $1 FOR UPDATE")
        .bind(id)
        .execute(&mut **tx)
        .await?;
    let row = sqlx::query(concat!(
        charge_select!(),
        "WHERE c.id = $1 AND NOT c.history_only"
    ))
    .bind(id)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.as_ref().map(charge))
}

/// The charge that paid this bill, if one did.
pub async fn charge_for_bill(tx: &mut Tx, bill_id: Uuid) -> anyhow::Result<Option<CardCharge>> {
    let row = sqlx::query(concat!(
        charge_select!(),
        "WHERE EXISTS (SELECT 1 FROM card_charge_bills l WHERE l.charge_id = c.id AND l.bill_id = $1)"
    ))
    .bind(bill_id)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.as_ref().map(charge))
}

/// Charges newest first. `open` keeps only the ones a person still has to
/// look at: not reversed, not dismissed, and paying no bill, or paying at
/// least one bill not yet paid.
pub async fn list_charges(
    tx: &mut Tx,
    vendor_id: Option<Uuid>,
    open: bool,
    limit: i64,
) -> anyhow::Result<Vec<CardCharge>> {
    let rows = sqlx::query(concat!(
        charge_select!(),
        "WHERE ($1::uuid IS NULL OR c.vendor_id = $1) AND NOT c.history_only
           AND (NOT $2 OR (c.status <> 'reversed' AND c.dismissed_at IS NULL
                           AND (NOT EXISTS (SELECT 1 FROM card_charge_bills l WHERE l.charge_id = c.id)
                                OR EXISTS (SELECT 1 FROM card_charge_bills l
                                           JOIN bills b ON b.id = l.bill_id
                                           WHERE l.charge_id = c.id AND b.state = 'open'))))
         ORDER BY c.charged_at DESC, c.id LIMIT $3"
    ))
    .bind(vendor_id)
    .bind(open)
    .bind(limit)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.iter().map(charge).collect())
}

/// Non-reversed, non-history positive charges of this vendor that have no receipt yet.
pub async fn unreceipted_charges_for_vendor(
    tx: &mut Tx,
    vendor_id: Uuid,
) -> anyhow::Result<Vec<CardCharge>> {
    let rows = sqlx::query(concat!(
        charge_select!(),
        "WHERE c.vendor_id = $1 AND NOT c.history_only
           AND c.amount_cents > 0 AND c.status <> 'reversed'
           AND rd.id IS NULL
         ORDER BY c.charged_at DESC, c.id"
    ))
    .bind(vendor_id)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.iter().map(charge).collect())
}

/// Posted charges of this vendor that pay no bill and weren't dismissed.
/// Locked, skipping ones another transaction is deciding.
pub async fn unmatched_posted_charges(
    tx: &mut Tx,
    vendor_id: Uuid,
) -> anyhow::Result<Vec<CardCharge>> {
    let ids: Vec<Uuid> = sqlx::query_scalar(
        "SELECT id FROM card_charges
         WHERE vendor_id = $1 AND status = 'posted' AND dismissed_at IS NULL AND NOT history_only
           AND NOT EXISTS (SELECT 1 FROM card_charge_bills l WHERE l.charge_id = card_charges.id)
         ORDER BY charged_at, id FOR UPDATE SKIP LOCKED",
    )
    .bind(vendor_id)
    .fetch_all(&mut **tx)
    .await?;
    let rows = sqlx::query(concat!(
        charge_select!(),
        "WHERE c.id = ANY($1) ORDER BY c.charged_at, c.id"
    ))
    .bind(&ids)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.iter().map(charge).collect())
}

/// Open bills of this vendor that no charge pays: (id, amount, invoice date, released).
pub async fn bills_awaiting_a_charge(
    tx: &mut Tx,
    vendor_id: Uuid,
) -> anyhow::Result<Vec<(Uuid, Cents, NaiveDate, bool)>> {
    Ok(sqlx::query_as(
        "SELECT b.id, b.amount_cents, b.invoice_date, (b.released_at IS NOT NULL) AS released
         FROM bills b
         WHERE b.vendor_id = $1 AND b.state = 'open' AND b.currency = 'USD'
           AND NOT EXISTS (SELECT 1 FROM card_charge_bills l WHERE l.bill_id = b.id)
         ORDER BY b.invoice_date, b.id",
    )
    .bind(vendor_id)
    .fetch_all(&mut **tx)
    .await?)
}

/// Charges that pay at least one open bill: settled once each bill is cleared.
pub async fn charges_paying_open_bills(
    tx: &mut Tx,
    vendor_id: Uuid,
) -> anyhow::Result<Vec<CardCharge>> {
    let rows = sqlx::query(concat!(
        charge_select!(),
        "WHERE c.vendor_id = $1 AND c.status = 'posted'
           AND EXISTS (SELECT 1 FROM card_charge_bills l
                       JOIN bills b ON b.id = l.bill_id
                       WHERE l.charge_id = c.id AND b.state = 'open')
         ORDER BY c.charged_at, c.id"
    ))
    .bind(vendor_id)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.iter().map(charge).collect())
}

/// A person's choice, while matching this charge by hand, not to email
/// a remittance when it pays a bill: kept on the charge until it settles.
pub async fn set_charge_remittance_suppression(
    tx: &mut Tx,
    id: Uuid,
    by: Option<&str>,
) -> anyhow::Result<()> {
    sqlx::query("UPDATE card_charges SET remittance_suppressed_by = $2 WHERE id = $1")
        .bind(id)
        .bind(by)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

pub async fn charge_remittance_suppression(
    tx: &mut Tx,
    id: Uuid,
) -> anyhow::Result<Option<String>> {
    Ok(
        sqlx::query_scalar("SELECT remittance_suppressed_by FROM card_charges WHERE id=$1")
            .bind(id)
            .fetch_optional(&mut **tx)
            .await?
            .flatten(),
    )
}

/// Records the bills this charge pays in `card_charge_bills`.
/// Callers enforce that the bill payable amounts sum to the charge amount.
pub async fn set_charge_bills(
    tx: &mut Tx,
    org_id: Uuid,
    charge_id: Uuid,
    bills: &[(Uuid, Cents)],
    rule: &str,
    by: &str,
    at: DateTime<Utc>,
) -> anyhow::Result<()> {
    for &(bill_id, amount_cents) in bills {
        sqlx::query(
            "INSERT INTO card_charge_bills (org_id, charge_id, bill_id, amount_cents, rule, matched_by, matched_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7)",
        )
        .bind(org_id)
        .bind(charge_id)
        .bind(bill_id)
        .bind(amount_cents)
        .bind(rule)
        .bind(by)
        .bind(at)
        .execute(&mut **tx)
        .await?;
    }
    Ok(())
}

/// Clears every bill pairing for this charge (reversal or bank amount correction).
pub async fn clear_charge_bills(tx: &mut Tx, charge_id: Uuid) -> anyhow::Result<()> {
    sqlx::query("DELETE FROM card_charge_bills WHERE charge_id = $1")
        .bind(charge_id)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// Files an inbox document as the receipt for this charge, skipping automatic
/// reading from then on (`supporting_upload = true`). Returns false if the
/// document is no longer in the inbox or the charge already has a receipt.
pub async fn attach_receipt(
    tx: &mut Tx,
    charge_id: Uuid,
    document_id: Uuid,
) -> anyhow::Result<bool> {
    let updated = sqlx::query(
        "UPDATE documents
            SET status = 'filed', receipt_charge_id = $1, supporting_upload = true
          WHERE id = $2 AND status = 'inbox'
            AND NOT EXISTS (SELECT 1 FROM documents other WHERE other.receipt_charge_id = $1)",
    )
    .bind(charge_id)
    .bind(document_id)
    .execute(&mut **tx)
    .await?
    .rows_affected();
    Ok(updated == 1)
}

/// Returns a charge's receipt document to the inbox (`supporting_upload` stays
/// true so the automatic reader keeps skipping it).
pub async fn detach_receipt(
    tx: &mut Tx,
    charge_id: Uuid,
    document_id: Uuid,
) -> anyhow::Result<bool> {
    let updated = sqlx::query(
        "UPDATE documents
            SET status = 'inbox', receipt_charge_id = NULL
          WHERE id = $2 AND receipt_charge_id = $1",
    )
    .bind(charge_id)
    .bind(document_id)
    .execute(&mut **tx)
    .await?
    .rows_affected();
    Ok(updated == 1)
}

/// Inbox documents whose current (latest, non-stale) reading is a receipt
/// matched to `vendor_id` at high or medium confidence with a positive total
/// and a date: `(document_id, total_cents, receipt_date)`.
pub async fn unfiled_receipts_for_vendor(
    tx: &mut Tx,
    vendor_id: Uuid,
) -> anyhow::Result<Vec<(Uuid, Cents, NaiveDate)>> {
    let rows = sqlx::query(
        "SELECT d.id,
                (reading.draft->>'total_cents')::bigint AS total_cents,
                (reading.draft->>'invoice_date')::date AS receipt_date
           FROM documents d
           CROSS JOIN LATERAL (
               SELECT status, answer, draft, vendor_match, arrangement_version
                 FROM extractions e
                WHERE e.document_id = d.id
                ORDER BY e.created_at DESC, e.id DESC
                LIMIT 1
           ) AS reading
           LEFT JOIN LATERAL (
               SELECT version
                 FROM document_arrangements a
                WHERE a.document_id = d.id
                ORDER BY a.version DESC
                LIMIT 1
           ) AS arrangement ON true
          WHERE d.status = 'inbox'
            AND reading.status = 'read'
            AND reading.arrangement_version = COALESCE(arrangement.version, 0)
            AND reading.answer->>'kind' = 'receipt'
            AND reading.vendor_match->>'result' = 'matched'
            AND reading.vendor_match->>'confidence' IN ('high', 'medium')
            AND reading.vendor_match->>'vendor_id' = $1::text
            AND (reading.draft->>'total_cents') IS NOT NULL
            AND (reading.draft->>'invoice_date') IS NOT NULL
          ORDER BY d.received_at, d.id",
    )
    .bind(vendor_id)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows
        .iter()
        .filter_map(|r| {
            let total: Cents = r.try_get("total_cents").ok()?;
            let date: NaiveDate = r.try_get("receipt_date").ok()?;
            (total > 0).then(|| (r.get("id"), total, date))
        })
        .collect())
}

pub async fn dismiss_charge(
    tx: &mut Tx,
    id: Uuid,
    by: &str,
    reason: &str,
    at: DateTime<Utc>,
) -> anyhow::Result<()> {
    sqlx::query(
        "UPDATE card_charges SET dismissed_by = $2, dismissed_reason = $3, dismissed_at = $4 WHERE id = $1",
    )
    .bind(id)
    .bind(by)
    .bind(reason)
    .bind(at)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

pub async fn live_cards_for_vendors(
    tx: &mut Tx,
    vendors: &[Uuid],
) -> anyhow::Result<Vec<VendorCard>> {
    let rows = sqlx::query(concat!("SELECT ",card_cols!()," FROM vendor_cards WHERE vendor_id=ANY($1) AND status='active'
        AND connection_id IN (SELECT id FROM bank_connections WHERE retired_at IS NULL AND mode <> 'read_only') ORDER BY linked_at,id"))
        .bind(vendors).fetch_all(&mut **tx).await?;
    Ok(rows.iter().map(card).collect())
}

pub async fn set_card_sites(
    tx: &mut Tx,
    org: Uuid,
    id: Uuid,
    sites: &[Uuid],
) -> anyhow::Result<()> {
    set_card_pos(tx, org, id, &[]).await?;
    sqlx::query("INSERT INTO vendor_card_sites(org_id,vendor_card_id,site_id) SELECT $1,$2,s FROM unnest($3::uuid[]) s")
        .bind(org).bind(id).bind(sites).execute(&mut **tx).await?;
    Ok(())
}

pub async fn pending_issue(
    tx: &mut Tx,
    vendor: Uuid,
    connection: Uuid,
) -> anyhow::Result<Option<(Uuid, serde_json::Value)>> {
    Ok(sqlx::query_as("SELECT id,requested_scope FROM card_issue_attempts WHERE vendor_id=$1 AND connection_id=$2 AND state='unknown'").bind(vendor).bind(connection).fetch_optional(&mut **tx).await?)
}

/// Looks up an uncertain issue attempt by id and vendor, returning its connection id and requested scope.
pub async fn pending_issue_by_id(
    tx: &mut Tx,
    id: Uuid,
    vendor: Uuid,
) -> anyhow::Result<Option<(Uuid, serde_json::Value)>> {
    Ok(sqlx::query_as(
        "SELECT connection_id, requested_scope FROM card_issue_attempts WHERE id=$1 AND vendor_id=$2 AND state='unknown'",
    )
    .bind(id)
    .bind(vendor)
    .fetch_optional(&mut **tx)
    .await?)
}

#[allow(clippy::too_many_arguments)]
pub async fn start_issue(
    tx: &mut Tx,
    org: Uuid,
    id: Uuid,
    vendor: Uuid,
    connection: Uuid,
    scope: &serde_json::Value,
    actor: &str,
    now: DateTime<Utc>,
) -> anyhow::Result<()> {
    sqlx::query("INSERT INTO card_issue_attempts (id,org_id,vendor_id,connection_id,requested_scope,state,created_by,created_at) VALUES ($1,$2,$3,$4,$5,'unknown',$6,$7)")
        .bind(id).bind(org).bind(vendor).bind(connection).bind(scope).bind(actor).bind(now).execute(&mut **tx).await?;
    Ok(())
}

pub async fn finish_issue(tx: &mut Tx, id: Uuid, card: Option<Uuid>) -> anyhow::Result<()> {
    let result = sqlx::query(
        "UPDATE card_issue_attempts SET state=$2,vendor_card_id=$3 WHERE id=$1 AND state='unknown'",
    )
    .bind(id)
    .bind(if card.is_some() { "applied" } else { "failed" })
    .bind(card)
    .execute(&mut **tx)
    .await?;
    anyhow::ensure!(
        result.rows_affected() == 1,
        "card issue is no longer pending"
    );
    Ok(())
}

pub async fn start_link_preview(tx: &mut Tx) -> anyhow::Result<()> {
    sqlx::query("SAVEPOINT proposed_card")
        .execute(&mut **tx)
        .await?;
    Ok(())
}
pub async fn rollback_link_preview(tx: &mut Tx) -> anyhow::Result<()> {
    sqlx::query("ROLLBACK TO SAVEPOINT proposed_card")
        .execute(&mut **tx)
        .await?;
    sqlx::query("RELEASE SAVEPOINT proposed_card")
        .execute(&mut **tx)
        .await?;
    Ok(())
}

pub mod funding;
