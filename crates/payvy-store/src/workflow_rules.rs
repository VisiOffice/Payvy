//! Storage for company-wide versioned workflow rules (`rule_set_versions`)
//! and batched fact queries for rule evaluation and replay.

use std::collections::HashMap;

use chrono::{DateTime, NaiveDate, Utc};
use payvy_domain::Cents;
use payvy_domain::vendor_groups::ProposedGroups;
use payvy_domain::workflow_rules::{PoFact, PoFundingLevel, RuleSet, VendorPaymentFact};
use serde::Serialize;
use sqlx::Row;
use sqlx::postgres::PgRow;
use uuid::Uuid;

use crate::{Bill, Tx};

#[derive(Debug, Clone, Serialize)]
pub struct RuleSetVersionRow {
    pub id: Uuid,
    pub version: Option<i32>,
    pub base_version_id: Option<Uuid>,
    pub rule_set: RuleSet,
    pub group_changes: ProposedGroups,
    pub status: String,
    pub reason: Option<String>,
    pub proposed_by: String,
    pub decided_by: Option<String>,
    pub decided_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
}

/// How an open proposal transitions when a person Admin decides on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProposalDecision {
    /// Rules changed: supersede any active rule set and assign the next version number.
    Activate,
    /// Rules are unchanged (group-only proposal): record acceptance without creating a new rule version.
    AcceptGroupsOnly,
    /// Declined: no rules and no groups change.
    Decline,
}

macro_rules! rule_set_cols {
    () => {
        "id, version, base_version_id, definition, group_changes, status, reason, proposed_by, decided_by, decided_at, created_at"
    };
}

fn row_from(r: &PgRow) -> anyhow::Result<RuleSetVersionRow> {
    let raw_groups: Option<serde_json::Value> = r.get("group_changes");
    let group_changes = match raw_groups {
        Some(v) => serde_json::from_value(v)?,
        None => ProposedGroups::default(),
    };
    Ok(RuleSetVersionRow {
        id: r.get("id"),
        version: r.get("version"),
        base_version_id: r.get("base_version_id"),
        rule_set: serde_json::from_value(r.get("definition"))?,
        group_changes,
        status: r.get("status"),
        reason: r.get("reason"),
        proposed_by: r.get("proposed_by"),
        decided_by: r.get("decided_by"),
        decided_at: r.get("decided_at"),
        created_at: r.get("created_at"),
    })
}

/// Serializes rule-set acceptance/version allocation within one company.
pub async fn lock_rule_sets(tx: &mut Tx, org_id: Uuid) -> anyhow::Result<()> {
    sqlx::query(
        "SELECT pg_advisory_xact_lock(hashtextextended('payvy.workflow_rules.' || $1::text, 0))",
    )
    .bind(org_id)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

pub async fn active_rule_set(tx: &mut Tx) -> anyhow::Result<Option<RuleSetVersionRow>> {
    let row = sqlx::query(concat!(
        "SELECT ",
        rule_set_cols!(),
        " FROM rule_set_versions WHERE status = 'active'"
    ))
    .fetch_optional(&mut **tx)
    .await?;
    row.as_ref().map(row_from).transpose()
}

pub async fn get_rule_set(tx: &mut Tx, id: Uuid) -> anyhow::Result<Option<RuleSetVersionRow>> {
    let row = sqlx::query(concat!(
        "SELECT ",
        rule_set_cols!(),
        " FROM rule_set_versions WHERE id = $1"
    ))
    .bind(id)
    .fetch_optional(&mut **tx)
    .await?;
    row.as_ref().map(row_from).transpose()
}

pub async fn get_rule_set_for_update(
    tx: &mut Tx,
    id: Uuid,
) -> anyhow::Result<Option<RuleSetVersionRow>> {
    let row = sqlx::query(concat!(
        "SELECT ",
        rule_set_cols!(),
        " FROM rule_set_versions WHERE id = $1 FOR UPDATE"
    ))
    .bind(id)
    .fetch_optional(&mut **tx)
    .await?;
    row.as_ref().map(row_from).transpose()
}

pub async fn rule_sets_by_id(tx: &mut Tx, ids: &[Uuid]) -> anyhow::Result<HashMap<Uuid, RuleSet>> {
    let mut out = HashMap::new();
    if ids.is_empty() {
        return Ok(out);
    }
    let rows = sqlx::query("SELECT id, definition FROM rule_set_versions WHERE id = ANY($1)")
        .bind(ids)
        .fetch_all(&mut **tx)
        .await?;
    for r in rows {
        let id: Uuid = r.get("id");
        let rs: RuleSet = serde_json::from_value(r.get("definition"))?;
        out.insert(id, rs);
    }
    Ok(out)
}

pub async fn rule_set_versions_by_id(
    tx: &mut Tx,
    ids: &[Uuid],
) -> anyhow::Result<HashMap<Uuid, RuleSetVersionRow>> {
    let mut out = HashMap::new();
    if ids.is_empty() {
        return Ok(out);
    }
    let rows = sqlx::query(concat!(
        "SELECT ",
        rule_set_cols!(),
        " FROM rule_set_versions WHERE id = ANY($1)"
    ))
    .bind(ids)
    .fetch_all(&mut **tx)
    .await?;
    for r in &rows {
        let row = row_from(r)?;
        out.insert(row.id, row);
    }
    Ok(out)
}

pub async fn open_proposals(tx: &mut Tx) -> anyhow::Result<Vec<RuleSetVersionRow>> {
    let rows = sqlx::query(concat!(
        "SELECT ",
        rule_set_cols!(),
        " FROM rule_set_versions WHERE status = 'proposed' ORDER BY created_at DESC"
    ))
    .fetch_all(&mut **tx)
    .await?;
    rows.iter().map(row_from).collect()
}

pub async fn history(tx: &mut Tx, limit: i64) -> anyhow::Result<Vec<RuleSetVersionRow>> {
    let rows = sqlx::query(concat!(
        "SELECT ",
        rule_set_cols!(),
        " FROM rule_set_versions ORDER BY created_at DESC LIMIT $1"
    ))
    .bind(limit)
    .fetch_all(&mut **tx)
    .await?;
    rows.iter().map(row_from).collect()
}

pub struct NewRuleProposal<'a> {
    pub org_id: Uuid,
    pub base_version_id: Option<Uuid>,
    pub rule_set: &'a RuleSet,
    pub group_changes: &'a ProposedGroups,
    pub reason: Option<&'a str>,
    pub proposed_by: &'a str,
    pub created_at: DateTime<Utc>,
}

pub async fn insert_proposal(
    tx: &mut Tx,
    proposal: NewRuleProposal<'_>,
) -> anyhow::Result<RuleSetVersionRow> {
    let groups_json = (!proposal.group_changes.is_empty())
        .then(|| serde_json::to_value(proposal.group_changes))
        .transpose()?;
    let row = sqlx::query(concat!(
        "INSERT INTO rule_set_versions (id, org_id, base_version_id, definition, group_changes, status, reason, proposed_by, created_at)
         VALUES ($1, $2, $3, $4, $5, 'proposed', $6, $7, $8)
         RETURNING ",
        rule_set_cols!()
    ))
    .bind(Uuid::new_v4())
    .bind(proposal.org_id)
    .bind(proposal.base_version_id)
    .bind(serde_json::to_value(proposal.rule_set)?)
    .bind(groups_json)
    .bind(proposal.reason)
    .bind(proposal.proposed_by)
    .bind(proposal.created_at)
    .fetch_one(&mut **tx)
    .await?;
    row_from(&row)
}

pub async fn decide_proposal(
    tx: &mut Tx,
    id: Uuid,
    decision: ProposalDecision,
    decided_by: &str,
    decided_at: DateTime<Utc>,
) -> anyhow::Result<RuleSetVersionRow> {
    let row = match decision {
        ProposalDecision::Activate => {
            sqlx::query(
                "UPDATE rule_set_versions SET status = 'superseded' WHERE status = 'active'",
            )
            .execute(&mut **tx)
            .await?;
            let next_version: i32 =
                sqlx::query_scalar("SELECT COALESCE(MAX(version), 0) + 1 FROM rule_set_versions")
                    .fetch_one(&mut **tx)
                    .await?;
            sqlx::query(concat!(
                "UPDATE rule_set_versions
                 SET status = 'active', version = $2, decided_by = $3, decided_at = $4
                 WHERE id = $1
                 RETURNING ",
                rule_set_cols!()
            ))
            .bind(id)
            .bind(next_version)
            .bind(decided_by)
            .bind(decided_at)
            .fetch_one(&mut **tx)
            .await?
        }
        ProposalDecision::AcceptGroupsOnly => {
            sqlx::query(concat!(
                "UPDATE rule_set_versions
                 SET status = 'accepted', decided_by = $2, decided_at = $3
                 WHERE id = $1
                 RETURNING ",
                rule_set_cols!()
            ))
            .bind(id)
            .bind(decided_by)
            .bind(decided_at)
            .fetch_one(&mut **tx)
            .await?
        }
        ProposalDecision::Decline => {
            sqlx::query(concat!(
                "UPDATE rule_set_versions
                 SET status = 'declined', decided_by = $2, decided_at = $3
                 WHERE id = $1
                 RETURNING ",
                rule_set_cols!()
            ))
            .bind(id)
            .bind(decided_by)
            .bind(decided_at)
            .fetch_one(&mut **tx)
            .await?
        }
    };
    row_from(&row)
}

// ── Fact Queries for Rule Evaluation & Replay ────────────────────────────────

#[derive(Debug, Clone)]
pub struct VendorRuleStats {
    pub name: String,
    pub terms_days: Option<i32>,
    pub payments_count: i64,
    pub newest_active_payee_at: Option<DateTime<Utc>>,
}

pub async fn bill_line_counts(
    tx: &mut Tx,
    bill_ids: &[Uuid],
) -> anyhow::Result<HashMap<Uuid, usize>> {
    let mut out = HashMap::new();
    if bill_ids.is_empty() {
        return Ok(out);
    }
    let rows = sqlx::query(
        "SELECT bill_id, count(*) AS cnt
         FROM bill_lines
         WHERE bill_id = ANY($1)
         GROUP BY bill_id",
    )
    .bind(bill_ids)
    .fetch_all(&mut **tx)
    .await?;
    for r in rows {
        let id: Uuid = r.get("bill_id");
        let cnt: i64 = r.get("cnt");
        out.insert(id, cnt.max(0) as usize);
    }
    Ok(out)
}

pub async fn vendor_rule_stats(
    tx: &mut Tx,
    vendor_ids: &[Uuid],
) -> anyhow::Result<HashMap<Uuid, VendorRuleStats>> {
    let mut out = HashMap::new();
    if vendor_ids.is_empty() {
        return Ok(out);
    }
    let rows = sqlx::query(
        "SELECT v.id, v.name, v.terms_days,
                (SELECT count(*) FROM bills b WHERE b.vendor_id = v.id AND b.state = 'paid') AS payments_count,
                (SELECT max(COALESCE(p.decided_at, p.created_at))
                 FROM vendor_payees p
                 WHERE p.vendor_id = v.id AND p.status = 'active') AS newest_active_payee_at
         FROM vendors v
         WHERE v.id = ANY($1)",
    )
    .bind(vendor_ids)
    .fetch_all(&mut **tx)
    .await?;
    for r in rows {
        out.insert(
            r.get("id"),
            VendorRuleStats {
                name: r.get("name"),
                terms_days: r.get("terms_days"),
                payments_count: r.get("payments_count"),
                newest_active_payee_at: r.get("newest_active_payee_at"),
            },
        );
    }
    Ok(out)
}

/// Returns `(vendor_id, bill_id, VendorPaymentFact)` for paid bills of the
/// given vendors on or after `since`. Also includes in-flight sent/pending
/// bank payments? Only paid/sent bills count as paid, matching `vendor.payments`.
pub async fn vendor_recent_payments(
    tx: &mut Tx,
    vendor_ids: &[Uuid],
    since: NaiveDate,
) -> anyhow::Result<Vec<(Uuid, Uuid, VendorPaymentFact)>> {
    if vendor_ids.is_empty() {
        return Ok(Vec::new());
    }
    let rows = sqlx::query(
        "SELECT b.vendor_id, b.id AS bill_id, b.paid_on, b.currency,
                COALESCE(
                    (SELECT p.amount_cents FROM payments p
                     WHERE p.bill_id = b.id AND p.status = 'sent'
                     ORDER BY p.created_at DESC LIMIT 1),
                    b.amount_cents
                ) AS paid_cents
         FROM bills b
         WHERE b.vendor_id = ANY($1)
           AND b.state = 'paid'
           AND b.paid_on IS NOT NULL
           AND b.paid_on >= $2",
    )
    .bind(vendor_ids)
    .bind(since)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| {
            let vendor_id: Uuid = r.get("vendor_id");
            let bill_id: Uuid = r.get("bill_id");
            let paid_on: NaiveDate = r.get("paid_on");
            let currency: String = r.get("currency");
            let amount_cents: Cents = r.get("paid_cents");
            (
                vendor_id,
                bill_id,
                VendorPaymentFact {
                    paid_on,
                    amount_cents,
                    currency,
                },
            )
        })
        .collect())
}

/// Live PO facts for a batch of bills: PO number, period_start, period_end,
/// and strongest live funding level (`full` > `held` > `partial` > `none`).
pub async fn bill_po_facts(
    tx: &mut Tx,
    bill_ids: &[Uuid],
) -> anyhow::Result<HashMap<Uuid, Vec<PoFact>>> {
    let mut out: HashMap<Uuid, Vec<PoFact>> = HashMap::new();
    if bill_ids.is_empty() {
        return Ok(out);
    }
    let rows = sqlx::query(
        "SELECT DISTINCT ON (a.bill_id, po.id)
                a.bill_id,
                po.po_number,
                po.period_start,
                po.period_end,
                COALESCE(
                    (SELECT CASE
                         WHEN bool_or(f.status = 'full') THEN 'full'
                         WHEN bool_or(f.status = 'held') THEN 'held'
                         WHEN bool_or(f.status = 'partial') THEN 'partial'
                         ELSE 'none'
                     END
                     FROM po_funding f
                     WHERE f.po_id = po.id AND f.withdrawn_at IS NULL),
                    'none'
                ) AS funding
         FROM po_allocations a
         JOIN purchase_orders po ON po.id = a.po_id
         WHERE a.bill_id = ANY($1)
           AND a.state <> 'released'
         ORDER BY a.bill_id, po.id, po.po_number ASC",
    )
    .bind(bill_ids)
    .fetch_all(&mut **tx)
    .await?;
    for r in rows {
        let bill_id: Uuid = r.get("bill_id");
        let funding_str: String = r.get("funding");
        out.entry(bill_id).or_default().push(PoFact {
            number: r.get("po_number"),
            period_start: r.get("period_start"),
            period_end: r.get("period_end"),
            funding: PoFundingLevel::parse(&funding_str),
        });
    }
    Ok(out)
}

/// Non-void bills received on or after `since` (last 90 days) for rule replay.
pub async fn recent_bills_for_replay(
    tx: &mut Tx,
    since: DateTime<Utc>,
    limit: i64,
) -> anyhow::Result<Vec<Bill>> {
    let rows = sqlx::query(concat!(
        "SELECT ",
        bill_cols!(),
        " FROM bills b
          JOIN vendors v ON v.id = b.vendor_id
          WHERE b.received_at >= $1
            AND b.state <> 'void'
          ORDER BY b.received_at DESC
          LIMIT $2"
    ))
    .bind(since)
    .bind(limit)
    .fetch_all(&mut **tx)
    .await?;
    rows.iter().map(crate::bill_from_row).collect()
}

/// Open unreleased bills that pin a rule set version (for `pay_by` Waiting on you notices).
pub async fn open_unreleased_pinned_bills(tx: &mut Tx) -> anyhow::Result<Vec<Bill>> {
    let rows = sqlx::query(concat!(
        "SELECT ",
        bill_cols!(),
        " FROM bills b
          JOIN vendors v ON v.id = b.vendor_id
          WHERE b.state = 'open'
            AND b.released_at IS NULL
            AND b.rule_set_version_id IS NOT NULL
          ORDER BY b.received_at DESC
          LIMIT 500"
    ))
    .fetch_all(&mut **tx)
    .await?;
    rows.iter().map(crate::bill_from_row).collect()
}
