//! Facts used by the one domain spending-limit rule.
use super::*;
use payvy_domain::cards::{ChargeResolution, ChargeStatus, WindowCharge, WindowRefund};

/// Bill writers can run concurrently until an active card needs per-bill funding.
/// The shared mode lock prevents the first activation racing this decision. Check
/// for cards in a separate READ COMMITTED statement after acquiring the lock.
pub async fn lock_payments_if_funded(tx: &mut Tx, org: Uuid) -> anyhow::Result<()> {
    sqlx::query("SELECT pg_advisory_xact_lock_shared(hashtextextended($1, 0))")
        .bind(format!("card funding mode:{org}"))
        .execute(&mut **tx)
        .await?;
    let managed: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT FROM vendor_cards k
        JOIN bank_connections c ON c.id=k.connection_id
        WHERE k.org_id=$1 AND k.status='active' AND k.funding='per_bill' AND c.retired_at IS NULL)",
    )
    .bind(org)
    .fetch_one(&mut **tx)
    .await?;
    if managed {
        crate::purchase_orders::lock_outside_payments(tx, org).await?;
    }
    Ok(())
}

/// Take before the payment and bank locks when introducing per-bill funding.
pub async fn lock_mode_change(tx: &mut Tx, org: Uuid) -> anyhow::Result<()> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("card funding mode:{org}"))
        .execute(&mut **tx)
        .await?;
    Ok(())
}

pub async fn released_to(tx: &mut Tx, bill: Uuid, card: Uuid) -> anyhow::Result<()> {
    sqlx::query(
        "UPDATE bills SET released_vendor_card_id=$2 WHERE id=$1 AND released_at IS NOT NULL",
    )
    .bind(bill)
    .bind(card)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

pub async fn card_for_release(tx: &mut Tx, bill: Uuid) -> anyhow::Result<Option<Uuid>> {
    Ok(sqlx::query_scalar("SELECT b.released_vendor_card_id FROM bills b JOIN vendor_cards k ON k.id=b.released_vendor_card_id WHERE b.id=$1 AND b.released_at IS NOT NULL AND k.funding='per_bill'").bind(bill).fetch_optional(&mut **tx).await?)
}

pub async fn waiting(tx: &mut Tx, card: Uuid) -> anyhow::Result<Vec<i64>> {
    let bills: Vec<(Uuid, i64)> = sqlx::query_as(
        "SELECT b.id,b.amount_cents FROM bills b WHERE b.released_vendor_card_id=$1
        AND b.state='open' AND b.released_at IS NOT NULL
        AND NOT EXISTS (SELECT FROM bill_arrivals a WHERE a.bill_id=b.id AND a.decision='pending')
        AND NOT EXISTS (SELECT FROM card_charge_bills l JOIN card_charges c ON c.id=l.charge_id WHERE l.bill_id=b.id AND c.status <> 'reversed')
        ORDER BY b.id",
    )
    .bind(card)
    .fetch_all(&mut **tx)
    .await?;
    if bills.is_empty() {
        return Ok(Vec::new());
    }
    let ids: Vec<_> = bills.iter().map(|(id, _)| *id).collect();
    let (ids, payables) = crate::payables::adjusted_payables(tx, Some(&ids)).await?;
    let adjusted: std::collections::HashMap<_, _> = ids.into_iter().zip(payables).collect();
    Ok(bills
        .into_iter()
        .map(|(id, cents)| adjusted.get(&id).copied().unwrap_or(cents))
        .collect())
}

/// Charges and refunds for the limit. Refunds are the history-only
/// rows with a negative amount (migration 0088); charges are positive.
pub async fn charges(
    tx: &mut Tx,
    card: Uuid,
) -> anyhow::Result<(Vec<WindowCharge>, Vec<WindowRefund>)> {
    let rows = sqlx::query("SELECT c.amount_cents,c.charged_at,c.status,
        EXISTS (SELECT 1 FROM card_charge_bills l WHERE l.charge_id=c.id)
          AND NOT EXISTS (SELECT 1 FROM card_charge_bills l JOIN bills b ON b.id=l.bill_id WHERE l.charge_id=c.id AND b.released_at IS NULL) AS paired,
        c.dismissed_at IS NOT NULL OR EXISTS (SELECT 1 FROM card_charge_bills l WHERE l.charge_id=c.id AND l.rule='person') AS decided
        FROM vendor_cards k JOIN vendor_cards history ON history.connection_id=k.connection_id AND history.card_id=k.card_id
        JOIN card_charges c ON c.vendor_card_id=history.id
        WHERE k.id=$1 AND c.status <> 'reversed'")
        .bind(card).fetch_all(&mut **tx).await?;
    let mut charges = Vec::new();
    let mut refunds = Vec::new();
    for r in &rows {
        let cents: i64 = r.get("amount_cents");
        let status = if r.get::<&str, _>("status") == "posted" {
            ChargeStatus::Posted
        } else {
            ChargeStatus::Pending
        };
        if cents < 0 {
            refunds.push(WindowRefund {
                cents: -cents,
                authorized_at: r.get("charged_at"),
                status,
            });
            continue;
        }
        charges.push(WindowCharge {
            cents,
            authorized_at: r.get("charged_at"),
            status,
            resolution: if r.get::<Option<bool>, _>("paired") == Some(true) {
                ChargeResolution::PairedToRelease
            } else if r.get::<Option<bool>, _>("decided") == Some(true) {
                ChargeResolution::ResolvedByPerson
            } else {
                ChargeResolution::Unresolved
            },
        });
    }
    Ok((charges, refunds))
}

#[derive(sqlx::FromRow, serde::Serialize)]
pub struct Attempt {
    pub id: Uuid,
    pub vendor_card_id: Uuid,
    pub bill_id: Option<Uuid>,
    pub purpose: String,
    pub old_target: i64,
    pub new_target: i64,
    pub state: String,
    pub created_at: DateTime<Utc>,
}
pub async fn record(
    tx: &mut Tx,
    org: Uuid,
    a: &Attempt,
    interval: &str,
    actor: &str,
) -> anyhow::Result<()> {
    sqlx::query("INSERT INTO card_fundings(id,org_id,vendor_card_id,bill_id,old_target,new_target,old_interval,state,created_by,created_at,purpose)
        VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11)").bind(a.id).bind(org).bind(a.vendor_card_id).bind(a.bill_id).bind(a.old_target).bind(a.new_target).bind(interval).bind(&a.state).bind(actor).bind(a.created_at).bind(&a.purpose).execute(&mut **tx).await?;
    Ok(())
}
pub async fn pending(tx: &mut Tx, card: Uuid) -> anyhow::Result<Vec<Attempt>> {
    Ok(sqlx::query_as("SELECT * FROM card_fundings WHERE vendor_card_id=$1 AND state='unknown' ORDER BY created_at,id").bind(card).fetch_all(&mut **tx).await?)
}
pub async fn finish(tx: &mut Tx, id: Uuid, state: &str) -> anyhow::Result<()> {
    sqlx::query("UPDATE card_fundings SET state=$2 WHERE id=$1 AND state='unknown'")
        .bind(id)
        .bind(state)
        .execute(&mut **tx)
        .await?;
    Ok(())
}
pub async fn latest_applied(tx: &mut Tx, card: Uuid) -> anyhow::Result<Option<i64>> {
    Ok(sqlx::query_scalar("SELECT new_target FROM card_fundings WHERE vendor_card_id=$1 AND state='applied' ORDER BY created_at DESC,seq DESC LIMIT 1").bind(card).fetch_optional(&mut **tx).await?)
}
pub async fn bill_attempt(tx: &mut Tx, bill: Uuid) -> anyhow::Result<Option<Attempt>> {
    Ok(sqlx::query_as("SELECT f.* FROM bills b JOIN vendor_cards k ON k.id=b.released_vendor_card_id
        JOIN card_fundings f ON f.vendor_card_id=k.id AND (f.bill_id=b.id OR f.purpose='mode_change')
        WHERE b.id=$1 AND k.funding='per_bill' AND f.created_at>=b.released_at ORDER BY f.seq DESC LIMIT 1")
        .bind(bill).fetch_optional(&mut **tx).await?)
}
pub async fn set_mode(
    tx: &mut Tx,
    card: Uuid,
    mode: &str,
    at: DateTime<Utc>,
) -> anyhow::Result<()> {
    sqlx::query(
        "UPDATE vendor_cards SET funding=$2,
            per_bill_since=CASE WHEN $2='per_bill' THEN $3 ELSE NULL END WHERE id=$1",
    )
    .bind(card)
    .bind(mode)
    .bind(at)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

pub async fn legacy_release_on(tx: &mut Tx, bill: Uuid, last_four: &str) -> anyhow::Result<bool> {
    Ok(sqlx::query_scalar("SELECT EXISTS(SELECT FROM bills b JOIN events e ON e.entity_id=b.id AND e.created_at=b.released_at
        WHERE b.id=$1 AND b.released_vendor_card_id IS NULL AND e.kind IN('bill.released','bill.auto_released')
        AND e.payload->'card'->>'card'='••'||$2)").bind(bill).bind(last_four).fetch_one(&mut **tx).await?)
}

pub async fn wait_days(tx: &mut Tx, org: Uuid) -> anyhow::Result<i32> {
    Ok(
        sqlx::query_scalar("SELECT card_wait_days FROM organizations WHERE id=$1")
            .bind(org)
            .fetch_one(&mut **tx)
            .await?,
    )
}
pub async fn set_wait_days(tx: &mut Tx, org: Uuid, days: i32) -> anyhow::Result<bool> {
    Ok(
        sqlx::query(
            "UPDATE organizations SET card_wait_days=$2 WHERE id=$1 AND card_wait_days<>$2",
        )
        .bind(org)
        .bind(days)
        .execute(&mut **tx)
        .await?
        .rows_affected()
            > 0,
    )
}
#[derive(sqlx::FromRow, serde::Serialize)]
pub struct WaitingBill {
    pub bill_id: Uuid,
    pub vendor_name: String,
    pub invoice_number: String,
    pub last_four: String,
    pub funded_at: DateTime<Utc>,
}
pub async fn overdue(
    tx: &mut Tx,
    org: Uuid,
    now: DateTime<Utc>,
) -> anyhow::Result<Vec<WaitingBill>> {
    Ok(sqlx::query_as("SELECT b.id AS bill_id,v.name AS vendor_name,b.invoice_number,k.last_four,f.created_at AS funded_at
        FROM bills b JOIN vendor_cards k ON k.id=b.released_vendor_card_id JOIN vendors v ON v.id=b.vendor_id
        JOIN organizations o ON o.id=b.org_id
        JOIN LATERAL (SELECT state,created_at FROM card_fundings
            WHERE vendor_card_id=k.id AND (bill_id=b.id OR purpose='mode_change') AND created_at>=b.released_at ORDER BY seq DESC LIMIT 1) f ON f.state='applied'
        WHERE b.org_id=$1 AND b.state='open' AND k.funding='per_bill' AND b.released_at IS NOT NULL
        AND NOT EXISTS(SELECT FROM card_charge_bills l JOIN card_charges c ON c.id=l.charge_id WHERE l.bill_id=b.id AND c.status<>'reversed')
        AND extract(epoch FROM $2::timestamptz-f.created_at) >= o.card_wait_days::bigint*86400 ORDER BY f.created_at,b.id")
        .bind(org).bind(now).fetch_all(&mut **tx).await?)
}
pub async fn reopen_funded(tx: &mut Tx, bill: Uuid) -> anyhow::Result<()> {
    sqlx::query("UPDATE bills SET state='open',paid_on=NULL,paid_method=NULL,paid_reference=NULL WHERE id=$1").bind(bill).execute(&mut **tx).await?;
    Ok(())
}

/// Claim an intent on the transaction that will send it, before its checkpoint
/// becomes visible. Other reconcilers cannot mistake an in-flight POST for refusal.
pub async fn claim(tx: &mut Tx, id: Uuid) -> anyhow::Result<bool> {
    Ok(sqlx::query_scalar(
        "SELECT pg_try_advisory_xact_lock(hashtextextended('card limit ' || $1::uuid::text,0))",
    )
    .bind(id)
    .fetch_one(&mut **tx)
    .await?)
}

pub async fn next_boundaries(
    tx: &mut Tx,
    now: DateTime<Utc>,
) -> anyhow::Result<Vec<(DateTime<Utc>, Uuid)>> {
    Ok(sqlx::query_as(
        "SELECT min(c.charged_at) + make_interval(days => $2),k.id FROM card_charges c
        JOIN vendor_cards history ON history.id=c.vendor_card_id
        JOIN vendor_cards k ON k.connection_id=history.connection_id AND k.card_id=history.card_id
        JOIN bank_connections bc ON bc.id=k.connection_id
        WHERE k.status='active' AND k.funding='per_bill' AND bc.provider='mercury' AND c.status<>'reversed'
        AND c.charged_at > $1::timestamptz - make_interval(days => $2) AND c.charged_at <= $1
        GROUP BY k.id ORDER BY min(c.charged_at),k.id",
    )
    .bind(now)
    .bind(payvy_domain::cards::FUNDING_WINDOW_DAYS as i32)
    .fetch_all(&mut **tx)
    .await?)
}

pub async fn latest_state(tx: &mut Tx, card: Uuid) -> anyhow::Result<Option<String>> {
    Ok(sqlx::query_scalar(
        "SELECT state FROM card_fundings WHERE vendor_card_id=$1 ORDER BY seq DESC LIMIT 1",
    )
    .bind(card)
    .fetch_optional(&mut **tx)
    .await?)
}

/// A retired connection cannot reduce a live spending limit or settle an uncertain write.
/// For rolling-window limits (`rolling_window = true`, Mercury), any positive limit
/// still needs the connection because spend rolls off after 365 days. For lifetime
/// `ALL_TIME` limits (`rolling_window = false`, Airwallex), spend never rolls off, so
/// a card with no pending charges and `latest_applied <= posted_net_spend` has $0
/// remaining permanently.
pub async fn needs_connection(
    tx: &mut Tx,
    connection: Uuid,
    rolling_window: bool,
) -> anyhow::Result<bool> {
    if rolling_window {
        Ok(sqlx::query_scalar("SELECT EXISTS(SELECT FROM vendor_cards k WHERE k.connection_id=$1
            AND k.funding='per_bill' AND k.status='active' AND (
              EXISTS(SELECT FROM bills b WHERE b.released_vendor_card_id=k.id AND b.released_at IS NOT NULL AND b.state='open')
              OR EXISTS(SELECT FROM card_fundings f WHERE f.vendor_card_id=k.id AND f.state='unknown')
              OR COALESCE((SELECT new_target FROM card_fundings f WHERE f.vendor_card_id=k.id AND f.state='applied' ORDER BY seq DESC LIMIT 1),0)>0
              OR (SELECT state FROM card_fundings f WHERE f.vendor_card_id=k.id ORDER BY seq DESC LIMIT 1)='failed'))")
            .bind(connection).fetch_one(&mut **tx).await?)
    } else {
        Ok(sqlx::query_scalar("SELECT EXISTS(SELECT FROM vendor_cards k WHERE k.connection_id=$1
            AND k.funding='per_bill' AND k.status='active' AND (
              EXISTS(SELECT FROM bills b WHERE b.released_vendor_card_id=k.id AND b.released_at IS NOT NULL AND b.state='open')
              OR EXISTS(SELECT FROM card_fundings f WHERE f.vendor_card_id=k.id AND f.state='unknown')
              OR (SELECT state FROM card_fundings f WHERE f.vendor_card_id=k.id ORDER BY seq DESC LIMIT 1)='failed'
              OR EXISTS(SELECT FROM vendor_cards h JOIN card_charges c ON c.vendor_card_id=h.id
                WHERE h.connection_id=k.connection_id AND h.card_id=k.card_id AND c.status='pending')
              OR COALESCE((SELECT new_target FROM card_fundings f WHERE f.vendor_card_id=k.id AND f.state='applied' ORDER BY seq DESC LIMIT 1),0)
                 > GREATEST(0, COALESCE((SELECT SUM(c.amount_cents) FROM vendor_cards h JOIN card_charges c ON c.vendor_card_id=h.id
                   WHERE h.connection_id=k.connection_id AND h.card_id=k.card_id AND c.status='posted'), 0))))")
            .bind(connection).fetch_one(&mut **tx).await?)
    }
}

pub async fn reopen_dismissal(tx: &mut Tx, id: Uuid) -> anyhow::Result<()> {
    sqlx::query("UPDATE card_charges SET dismissed_at=NULL,dismissed_by=NULL,dismissed_reason=NULL WHERE id=$1")
        .bind(id).execute(&mut **tx).await?;
    Ok(())
}

/// Active per-bill card this bill is currently released to, if any.
pub async fn active_card_for_release(tx: &mut Tx, bill: Uuid) -> anyhow::Result<Option<Uuid>> {
    Ok(sqlx::query_scalar(
        "SELECT b.released_vendor_card_id FROM bills b
         JOIN vendor_cards k ON k.id = b.released_vendor_card_id
         WHERE b.id = $1 AND b.released_at IS NOT NULL
           AND k.funding = 'per_bill' AND k.status = 'active'",
    )
    .bind(bill)
    .fetch_optional(&mut **tx)
    .await?)
}

/// True when a non-reversed card charge (pending or posted) is already paired to `bill`.
pub async fn has_live_charge_for_bill(tx: &mut Tx, bill: Uuid) -> anyhow::Result<bool> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS(
             SELECT 1 FROM card_charge_bills l
             JOIN card_charges c ON c.id = l.charge_id
             WHERE l.bill_id = $1 AND c.status <> 'reversed'
         )",
    )
    .bind(bill)
    .fetch_one(&mut **tx)
    .await?)
}

/// Append-only fact recording that a bill's per-bill card room was recalled
/// because PO customer funding dropped below its pinned policy before the
/// vendor charged.
#[derive(Debug, Clone, sqlx::FromRow, serde::Serialize)]
pub struct CardFundingRecall {
    pub id: Uuid,
    pub bill_id: Uuid,
    pub vendor_card_id: Uuid,
    pub po_id: Uuid,
    pub po_number: String,
    pub funding_id: Uuid,
    pub reason: String,
    pub recalled_by: String,
    pub recalled_at: DateTime<Utc>,
}

#[allow(clippy::too_many_arguments)]
pub async fn insert_recall(
    tx: &mut Tx,
    org: Uuid,
    bill_id: Uuid,
    vendor_card_id: Uuid,
    po_id: Uuid,
    po_number: &str,
    funding_id: Uuid,
    reason: &str,
    recalled_by: &str,
    recalled_at: DateTime<Utc>,
) -> anyhow::Result<CardFundingRecall> {
    let prior_seq: i64 =
        sqlx::query_scalar("SELECT COALESCE(MAX(seq), 0) FROM card_fundings WHERE bill_id = $1")
            .bind(bill_id)
            .fetch_one(&mut **tx)
            .await?;
    let row = sqlx::query_as(
        "INSERT INTO card_funding_recalls
             (id, org_id, bill_id, vendor_card_id, po_id, po_number, funding_id, prior_card_funding_seq, reason, recalled_by, recalled_at)
         VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11)
         RETURNING id, bill_id, vendor_card_id, po_id, po_number, funding_id, reason, recalled_by, recalled_at",
    )
    .bind(Uuid::new_v4())
    .bind(org)
    .bind(bill_id)
    .bind(vendor_card_id)
    .bind(po_id)
    .bind(po_number)
    .bind(funding_id)
    .bind(prior_seq)
    .bind(reason)
    .bind(recalled_by)
    .bind(recalled_at)
    .fetch_one(&mut **tx)
    .await?;
    Ok(row)
}

/// Derived active card-room recall for each bill in `bill_ids`: the latest
/// recall fact on an open, unreleased (`release_by_person`) bill that has had
/// no newer card release or bank payment since that recall.
pub async fn active_recalls_for_bills(
    tx: &mut Tx,
    bill_ids: &[Uuid],
) -> anyhow::Result<Vec<CardFundingRecall>> {
    if bill_ids.is_empty() {
        return Ok(Vec::new());
    }
    Ok(sqlx::query_as(
        "SELECT DISTINCT ON (r.bill_id)
             r.id, r.bill_id, r.vendor_card_id, r.po_id, r.po_number, r.funding_id,
             r.reason, r.recalled_by, r.recalled_at
         FROM card_funding_recalls r
         JOIN bills b ON b.id = r.bill_id
         WHERE r.bill_id = ANY($1)
           AND b.state = 'open'
           AND b.released_at IS NULL
           AND b.release_by_person = true
           AND NOT EXISTS (
               SELECT 1 FROM card_fundings f
               WHERE f.bill_id = r.bill_id
                 AND f.purpose IN ('release', 'auto_release')
                 AND f.seq > r.prior_card_funding_seq
           )
           AND NOT EXISTS (
               SELECT 1 FROM payments p
               WHERE p.bill_id = r.bill_id
                 AND p.created_at > r.recalled_at
           )
         ORDER BY r.bill_id, r.seq DESC",
    )
    .bind(bill_ids)
    .fetch_all(&mut **tx)
    .await?)
}

pub async fn active_recall_for_bill(
    tx: &mut Tx,
    bill_id: Uuid,
) -> anyhow::Result<Option<CardFundingRecall>> {
    Ok(active_recalls_for_bills(tx, &[bill_id]).await?.pop())
}
