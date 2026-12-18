//! Workflow rule commands (`rule.*`), batched rule evaluation, and 90-day
//! read-only proposal replay.
//!
//! Rules are company-wide CEL conditions over fixed additive actions. Proposals
//! are validated (syntax, schema types, budgets, named approvers) and replayed
//! over the last 90 days of bills without writing anything. Accepting a
//! proposal is person-only Admin and re-validates. Bills pin their rule set
//! version at creation (`bills.rule_set_version_id`), so a later change never
//! rewrites a bill in flight.

use std::collections::{HashMap, HashSet};

use chrono::{Duration, NaiveDate};
use payvy_domain::Cents;
use payvy_domain::bills::State;
use payvy_domain::permissions::{Permission, Role};
use payvy_domain::vendor_groups::{self as vg_domain, ProposedGroups};
use payvy_domain::workflow::{self, Approval, Facts, Signal, Status, Workflow};
use payvy_domain::workflow_rules::{
    self as domain, BillFact, MAX_PAID_WITHIN_DAYS, PoFact, Rule, RuleEffects, RuleFacts, RuleSet,
    VendorFact, VendorPaymentFact,
};
use payvy_store::{
    self as store, Bill,
    workflow_rules::{
        self as db, NewRuleProposal, ProposalDecision, RuleSetVersionRow, VendorRuleStats,
    },
};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use super::{CommandError, Cx, text};

const REPLAY_DAYS: i64 = 90;
const REPLAY_LIMIT: i64 = 500;

// ── Preloaded Rule Evaluation Cache ──────────────────────────────────────────

/// Batched read-only facts for evaluating workflow rules across many bills
/// (`bill.list`, `inbox.get`, proposal replay) in a fixed number of queries.
pub(super) struct RuleCache {
    pub(super) rule_sets: HashMap<Uuid, RuleSet>,
    line_counts: HashMap<Uuid, usize>,
    vendor_stats: HashMap<Uuid, VendorRuleStats>,
    vendor_groups: HashMap<Uuid, Vec<String>>,
    po_facts: HashMap<Uuid, Vec<PoFact>>,
    recent_payments: HashMap<Uuid, Vec<(Uuid, VendorPaymentFact)>>,
    admin_actors: Vec<String>,
}

impl RuleCache {
    pub(super) async fn load(
        cx: &mut Cx<'_>,
        bills: &[&Bill],
        extra_sets: &[&RuleSet],
    ) -> Result<Self, CommandError> {
        let mut set_ids: Vec<Uuid> = bills.iter().filter_map(|b| b.rule_set_version_id).collect();
        set_ids.sort_unstable();
        set_ids.dedup();
        let rule_sets = db::rule_sets_by_id(&mut cx.tx, &set_ids).await?;

        let any_rules = !rule_sets.is_empty() || !extra_sets.is_empty();
        if !any_rules || bills.is_empty() {
            return Ok(Self {
                rule_sets,
                line_counts: HashMap::new(),
                vendor_stats: HashMap::new(),
                vendor_groups: HashMap::new(),
                po_facts: HashMap::new(),
                recent_payments: HashMap::new(),
                admin_actors: Vec::new(),
            });
        }

        let bill_ids: Vec<Uuid> = bills.iter().map(|b| b.id).collect();
        let mut vendor_ids: Vec<Uuid> = bills.iter().map(|b| b.vendor_id).collect();
        vendor_ids.sort_unstable();
        vendor_ids.dedup();

        let line_counts = db::bill_line_counts(&mut cx.tx, &bill_ids).await?;
        let vendor_stats = db::vendor_rule_stats(&mut cx.tx, &vendor_ids).await?;
        let vendor_groups =
            store::vendor_groups::groups_for_vendors(&mut cx.tx, &vendor_ids).await?;
        let po_facts = db::bill_po_facts(&mut cx.tx, &bill_ids).await?;

        let needs_paid_within = rule_sets.values().any(domain::uses_vendor_paid_within)
            || extra_sets
                .iter()
                .any(|s| domain::uses_vendor_paid_within(s));
        let mut recent_payments: HashMap<Uuid, Vec<(Uuid, VendorPaymentFact)>> = HashMap::new();
        if needs_paid_within {
            // Load enough lookback even when replay evaluates bills from 90 days ago.
            let since = cx.today() - Duration::days(MAX_PAID_WITHIN_DAYS + REPLAY_DAYS);
            for (vid, bid, fact) in
                db::vendor_recent_payments(&mut cx.tx, &vendor_ids, since).await?
            {
                recent_payments.entry(vid).or_default().push((bid, fact));
            }
        }

        let admin_actors =
            store::eligible_people(&mut cx.tx, cx.org, &[Role::Admin.as_str()], true).await?;

        Ok(Self {
            rule_sets,
            line_counts,
            vendor_stats,
            vendor_groups,
            po_facts,
            recent_payments,
            admin_actors,
        })
    }

    fn evaluate(
        &self,
        cx: &Cx<'_>,
        bill: &Bill,
        payable_cents: Cents,
        today: NaiveDate,
        rule_set: &RuleSet,
    ) -> RuleEffects {
        self.evaluate_with_groups(cx, bill, payable_cents, today, rule_set, None)
    }

    fn evaluate_with_groups(
        &self,
        cx: &Cx<'_>,
        bill: &Bill,
        payable_cents: Cents,
        today: NaiveDate,
        rule_set: &RuleSet,
        vendor_groups_override: Option<&HashMap<Uuid, Vec<String>>>,
    ) -> RuleEffects {
        if rule_set.rules.is_empty() {
            return RuleEffects::default();
        }
        let stats = self.vendor_stats.get(&bill.vendor_id);
        let payee_age_days = stats
            .and_then(|s| s.newest_active_payee_at)
            .map(|at| (today - cx.date_of(at)).num_days().max(0))
            .unwrap_or(0);
        let recent: Vec<VendorPaymentFact> = self
            .recent_payments
            .get(&bill.vendor_id)
            .map(|rows| {
                rows.iter()
                    .filter(|(bid, _)| *bid != bill.id)
                    .map(|(_, f)| f.clone())
                    .collect()
            })
            .unwrap_or_default();
        let groups_map = vendor_groups_override.unwrap_or(&self.vendor_groups);
        let facts = RuleFacts {
            bill: BillFact {
                payable: payable_cents,
                currency: bill.currency.clone(),
                invoice_date: bill.invoice_date,
                due_date: bill.due_date,
                entered_by: bill.created_by.clone(),
                line_count: self.line_counts.get(&bill.id).copied().unwrap_or(0),
            },
            vendor: VendorFact {
                id: bill.vendor_id,
                name: stats
                    .map(|s| s.name.clone())
                    .unwrap_or_else(|| bill.vendor_name.clone()),
                groups: groups_map.get(&bill.vendor_id).cloned().unwrap_or_default(),
                terms_days: stats.and_then(|s| s.terms_days).unwrap_or(0),
                payments_count: stats.map(|s| s.payments_count).unwrap_or(0),
                payee_age_days,
            },
            pos: self.po_facts.get(&bill.id).cloned().unwrap_or_default(),
            today,
            vendor_recent_payments: recent,
        };
        let mut effects = domain::evaluate_rules(rule_set, &facts);
        effects.populate_role_actors(&self.admin_actors);
        effects
    }
}

/// Evaluates the pinned workflow rule set for a single bill (if pinned).
/// Uses `cx.rule_cache` when preloaded by list/inbox flows; otherwise loads
/// only this bill's facts.
pub(super) async fn evaluate_for_bill(
    cx: &mut Cx<'_>,
    bill: &Bill,
    payable_cents: Cents,
) -> Result<RuleEffects, CommandError> {
    let Some(version_id) = bill.rule_set_version_id else {
        return Ok(RuleEffects::default());
    };
    if let Some(cache) = &cx.rule_cache {
        let Some(rs) = cache.rule_sets.get(&version_id) else {
            return Ok(RuleEffects::default());
        };
        return Ok(cache.evaluate(cx, bill, payable_cents, cx.today(), rs));
    }
    let Some(row) = db::get_rule_set(&mut cx.tx, version_id).await? else {
        return Ok(RuleEffects::default());
    };
    if row.rule_set.rules.is_empty() {
        return Ok(RuleEffects::default());
    }
    let cache = RuleCache::load(cx, &[bill], &[&row.rule_set]).await?;
    Ok(cache.evaluate(cx, bill, payable_cents, cx.today(), &row.rule_set))
}

/// Re-evaluates a bill's pinned rules fresh from Postgres (never using a list
/// cache) under the payment gate advisory lock. Refuses payment if:
/// - a `wait_until` rule has not yet reached its company date,
/// - `is_auto_pay` and any `hold_for_person` (including rule eval errors) applies,
/// - any `no_transfer` rule applies.
pub(super) async fn check_payment_gate(
    cx: &mut Cx<'_>,
    bill: &Bill,
    payable_cents: Cents,
    is_auto_pay: bool,
) -> Result<(), CommandError> {
    let Some(version_id) = bill.rule_set_version_id else {
        return Ok(());
    };
    let Some(row) = db::get_rule_set(&mut cx.tx, version_id).await? else {
        return Ok(());
    };
    if row.rule_set.rules.is_empty() {
        return Ok(());
    }
    let cache = RuleCache::load(cx, &[bill], &[&row.rule_set]).await?;
    let effects = cache.evaluate(cx, bill, payable_cents, cx.today(), &row.rule_set);
    if let Some(wait) = effects.active_wait(cx.today()) {
        return Err(CommandError::Conflict(format!(
            "rule {} holds payment until {}; not payable before that date",
            wait.rule, wait.until
        )));
    }
    if let Some(nt) = effects.no_transfers.first() {
        return Err(CommandError::Conflict(format!(
            "rule {} blocks bank transfers ({}); release to pay elsewhere and mark paid",
            nt.rule, nt.reason
        )));
    }
    if is_auto_pay && let Some(hold) = effects.holds.first() {
        let why = if hold.is_error {
            hold.reason.clone()
        } else {
            format!("rule {}: {}", hold.rule, hold.reason)
        };
        return Err(CommandError::Conflict(format!(
            "{why}: a person releases this bill; it isn't paid automatically"
        )));
    }
    Ok(())
}

// ── Waiting on you: open proposals & overdue pay_by notices ──────────────────

pub(super) async fn open_proposals_for_inbox(cx: &mut Cx<'_>) -> Result<Vec<Value>, CommandError> {
    if !cx.can("rule.accept") {
        return Ok(Vec::new());
    }
    let rows = db::open_proposals(&mut cx.tx).await?;
    let refs: Vec<&RuleSetVersionRow> = rows.iter().collect();
    let vendor_names = vendor_names_for_rows(cx, &refs).await?;
    let base_versions = base_versions_for_rows(cx, &refs).await?;
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let base = row.base_version_id.and_then(|id| base_versions.get(&id));
        out.push(proposal_view_summary(&row, &vendor_names, base));
    }
    Ok(out)
}

/// Unreleased open bills whose pinned rules set a `pay_by` date on or before
/// today's company date: shown in Waiting on you as a notice (never pays
/// anything by itself).
pub(super) async fn pay_by_notices(cx: &mut Cx<'_>) -> Result<Vec<Value>, CommandError> {
    if !cx.can("bill.release") && !cx.can("bill.approve") {
        return Ok(Vec::new());
    }
    let open_bills = db::open_unreleased_pinned_bills(&mut cx.tx).await?;
    let pinned: Vec<&Bill> = open_bills.iter().collect();
    if pinned.is_empty() {
        return Ok(Vec::new());
    }
    let cache = RuleCache::load(cx, &pinned, &[]).await?;
    let today = cx.today();
    let mut notices = Vec::new();
    for bill in pinned {
        let Some(vid) = bill.rule_set_version_id else {
            continue;
        };
        let Some(rs) = cache.rule_sets.get(&vid) else {
            continue;
        };
        let payable_cents = super::bills::payable(cx, bill.id, bill.amount_cents)
            .await?
            .payable_cents;
        let effects = cache.evaluate(cx, bill, payable_cents, today, rs);
        if let Some(pb) = effects.earliest_pay_by()
            && today >= pb.date
        {
            notices.push(json!({
                "bill_id": bill.id,
                "vendor_id": bill.vendor_id,
                "vendor_name": bill.vendor_name,
                "invoice_number": bill.invoice_number,
                "amount_cents": bill.amount_cents,
                "payable_cents": payable_cents,
                "currency": bill.currency,
                "pay_by": pb.date,
                "rule": pb.rule,
                "overdue": today > pb.date,
            }));
        }
    }
    notices.sort_by(|a, b| a["pay_by"].as_str().cmp(&b["pay_by"].as_str()));
    Ok(notices)
}

// ── 90-Day Read-Only Proposal Replay ─────────────────────────────────────────

fn apply_proposed_groups(
    base: &HashMap<Uuid, Vec<String>>,
    proposed: &ProposedGroups,
) -> HashMap<Uuid, Vec<String>> {
    let mut map = base.clone();
    for entry in &proposed.add {
        for &vid in &entry.vendor_ids {
            let groups = map.entry(vid).or_default();
            if !groups.iter().any(|g| g == &entry.group) {
                groups.push(entry.group.clone());
                groups.sort();
            }
        }
    }
    map
}

/// Replays `proposed` (with any `proposed_groups` applied in memory) against
/// the company's bills from the last 90 days, comparing each bill's evaluated
/// status with the currently active rule set and live groups vs the proposal.
/// Performs ONLY reads and never writes to the database.
async fn replay_proposal(
    cx: &mut Cx<'_>,
    proposed: &RuleSet,
    proposed_groups: &ProposedGroups,
) -> Result<Value, CommandError> {
    let since = cx.now - Duration::days(REPLAY_DAYS);
    let bills = db::recent_bills_for_replay(&mut cx.tx, since, REPLAY_LIMIT).await?;
    let active = db::active_rule_set(&mut cx.tx).await?;
    let baseline_set = active
        .as_ref()
        .map(|r| r.rule_set.clone())
        .unwrap_or_default();

    if bills.is_empty() {
        return Ok(json!({
            "window_days": REPLAY_DAYS,
            "checked_bills": 0,
            "changed_count": 0,
            "would_wait_count": 0,
            "would_hold_count": 0,
            "would_require_approval_count": 0,
            "would_no_transfer_count": 0,
            "would_flag_count": 0,
            "would_pay_by_count": 0,
            "summary": "Checked 0 bills from the last 90 days: no bills to replay.",
            "changes": [],
        }));
    }

    let bill_refs: Vec<&Bill> = bills.iter().collect();
    let wf_ids: Vec<Uuid> = bills.iter().filter_map(|b| b.workflow_id).collect();
    let workflows: HashMap<Uuid, Workflow> = store::workflows_by_id(&mut cx.tx, &wf_ids)
        .await?
        .into_iter()
        .collect();
    let builtin = Workflow::builtin_default();
    let bill_ids: Vec<Uuid> = bills.iter().map(|b| b.id).collect();
    let (raw_approvals, raw_signals) = store::facts(&mut cx.tx, &bill_ids).await?;
    let mut approvals_by_bill: HashMap<Uuid, Vec<Approval>> = HashMap::new();
    for (id, a) in raw_approvals {
        approvals_by_bill.entry(id).or_default().push(a);
    }
    let mut signals_by_bill: HashMap<Uuid, Vec<Signal>> = HashMap::new();
    for (id, s) in raw_signals {
        signals_by_bill.entry(id).or_default().push(s);
    }
    let limits = store::auto_pay_limits(&mut cx.tx).await?;
    let cache = RuleCache::load(cx, &bill_refs, &[&baseline_set, proposed]).await?;
    let proposed_vendor_groups = (!proposed_groups.is_empty())
        .then(|| apply_proposed_groups(&cache.vendor_groups, proposed_groups));

    let mut changed_count = 0usize;
    let mut would_wait_count = 0usize;
    let mut would_hold_count = 0usize;
    let mut would_require_approval_count = 0usize;
    let mut would_no_transfer_count = 0usize;
    let mut would_flag_count = 0usize;
    let mut would_pay_by_count = 0usize;
    let mut changes = Vec::new();

    for bill in &bills {
        let wf = bill
            .workflow_id
            .and_then(|id| workflows.get(&id))
            .unwrap_or(&builtin);
        let approvals = approvals_by_bill
            .get(&bill.id)
            .map_or(&[][..], Vec::as_slice);
        let signals = signals_by_bill.get(&bill.id).map_or(&[][..], Vec::as_slice);
        let limit = limits.for_vendor(bill.vendor_id);
        let amounts = super::bills::payable(cx, bill.id, bill.amount_cents).await?;

        // For open unreleased bills, evaluate as of today; for historical
        // released/paid bills, evaluate as they arrived before release so the
        // replay shows what the rule set would have done to them.
        let (eval_now, eval_today) = if bill.state == State::Open && bill.released_at.is_none() {
            (cx.now, cx.today())
        } else {
            (bill.received_at, cx.date_of(bill.received_at))
        };

        let po_period_ends = super::purchase_orders::bill_po_period_ends(cx, bill.id).await?;
        let base_facts = Facts {
            amount_cents: bill.amount_cents,
            currency: bill.currency.clone(),
            received_at: bill.received_at,
            approvals,
            signals,
            released_at: None,
            release_by_person: bill.release_by_person,
            card_funding_withdrawn: None,
            payable_by_override: false,
            declared_paid_outside: None,
            card_conflict: None,
            auto_pay_bank: None,
            disputed: amounts.dispute_reason.map(|reason| {
                format!(
                    "{} of this bill is disputed: {}",
                    workflow::dollars(amounts.disputed_cents),
                    reason
                )
            }),
            credited: None,
            payable_cents: amounts.payable_cents,
            customer_funded: None,
            po_period_ends: &po_period_ends,
            auto_pay_limit: limit,
            today: eval_today,
            time_zone: cx.company.time_zone,
            now: eval_now,
            rule_effects: None,
        };

        let eff_without =
            cache.evaluate(cx, bill, amounts.payable_cents, eval_today, &baseline_set);
        let eff_with = cache.evaluate_with_groups(
            cx,
            bill,
            amounts.payable_cents,
            eval_today,
            proposed,
            proposed_vendor_groups.as_ref(),
        );

        let prog_without = workflow::evaluate(
            wf,
            &Facts {
                rule_effects: (!eff_without.is_empty()).then_some(&eff_without),
                ..base_facts.clone()
            },
        );
        let prog_with = workflow::evaluate(
            wf,
            &Facts {
                rule_effects: (!eff_with.is_empty()).then_some(&eff_with),
                ..base_facts
            },
        );

        let status_changed = prog_without.status != prog_with.status;
        let new_flags: Vec<_> = eff_with
            .flags
            .iter()
            .filter(|f| !eff_without.flags.contains(f))
            .collect();
        let new_pay_by: Vec<_> = eff_with
            .pay_by
            .iter()
            .filter(|p| !eff_without.pay_by.contains(p))
            .collect();
        let new_no_transfer: Vec<_> = eff_with
            .no_transfers
            .iter()
            .filter(|nt| !eff_without.no_transfers.contains(nt))
            .collect();
        let new_holds: Vec<_> = eff_with
            .holds
            .iter()
            .filter(|h| !eff_without.holds.contains(h))
            .collect();

        if !status_changed
            && new_flags.is_empty()
            && new_pay_by.is_empty()
            && new_no_transfer.is_empty()
            && new_holds.is_empty()
        {
            continue;
        }

        changed_count += 1;
        let mut effects_added = Vec::new();
        match &prog_with.status {
            Status::WaitingUntil {
                until,
                rule_cause: Some(rc),
                ..
            } if prog_with.status != prog_without.status => {
                would_wait_count += 1;
                effects_added.push(match until {
                    Some(d) => format!("wait_until {d} (rule {})", rc.rule),
                    None => format!("wait_until (rule {})", rc.rule),
                });
            }
            Status::AwaitingApproval {
                rule_cause: Some(rc),
                ..
            } if prog_with.status != prog_without.status => {
                would_require_approval_count += 1;
                effects_added.push(format!("require_approval (rule {})", rc.rule));
            }
            Status::AwaitingRelease {
                rule_cause: Some(rc),
                reason,
                ..
            } if prog_with.status != prog_without.status && rc.action == "hold_for_person" => {
                would_hold_count += 1;
                effects_added.push(format!(
                    "hold_for_person: {} (rule {})",
                    reason.as_deref().unwrap_or(""),
                    rc.rule
                ));
            }
            _ => {}
        }
        if !new_holds.is_empty()
            && !effects_added
                .iter()
                .any(|e| e.starts_with("hold_for_person"))
        {
            would_hold_count += 1;
            for h in &new_holds {
                effects_added.push(format!("hold_for_person: {} (rule {})", h.reason, h.rule));
            }
        }
        if !new_no_transfer.is_empty() {
            would_no_transfer_count += 1;
            for nt in &new_no_transfer {
                effects_added.push(format!("no_transfer: {} (rule {})", nt.reason, nt.rule));
            }
        }
        if !new_flags.is_empty() {
            would_flag_count += 1;
            for fl in &new_flags {
                effects_added.push(format!("flag: {} (rule {})", fl.reason, fl.rule));
            }
        }
        if !new_pay_by.is_empty() {
            would_pay_by_count += 1;
            for pb in &new_pay_by {
                effects_added.push(format!("pay_by {} (rule {})", pb.date, pb.rule));
            }
        }

        if changes.len() < 50 {
            let rule_cause = match &prog_with.status {
                Status::AwaitingApproval { rule_cause, .. }
                | Status::WaitingUntil { rule_cause, .. }
                | Status::AwaitingRelease { rule_cause, .. } => rule_cause.clone(),
                _ => None,
            };
            changes.push(json!({
                "bill_id": bill.id,
                "vendor_id": bill.vendor_id,
                "vendor_name": bill.vendor_name,
                "invoice_number": bill.invoice_number,
                "amount_cents": bill.amount_cents,
                "currency": bill.currency,
                "without_status": prog_without.status.name(),
                "with_status": prog_with.status.name(),
                "rule_cause": rule_cause,
                "effects_added": effects_added,
            }));
        }
    }

    let mut parts = Vec::new();
    let plural = |n: usize| if n == 1 { "bill" } else { "bills" };
    if would_wait_count > 0 {
        parts.push(format!(
            "would have waited {would_wait_count} {}",
            plural(would_wait_count)
        ));
    }
    if would_require_approval_count > 0 {
        parts.push(format!(
            "would have required approval on {would_require_approval_count} {}",
            plural(would_require_approval_count)
        ));
    }
    if would_hold_count > 0 {
        parts.push(format!(
            "would have held {would_hold_count} {} for a person",
            plural(would_hold_count)
        ));
    }
    if would_no_transfer_count > 0 {
        parts.push(format!(
            "would have set no transfer on {would_no_transfer_count} {}",
            plural(would_no_transfer_count)
        ));
    }
    if would_flag_count > 0 {
        parts.push(format!(
            "would have flagged {would_flag_count} {}",
            plural(would_flag_count)
        ));
    }
    if would_pay_by_count > 0 {
        parts.push(format!(
            "would have set pay-by on {would_pay_by_count} {}",
            plural(would_pay_by_count)
        ));
    }
    let summary = if changed_count == 0 {
        format!(
            "Checked {} {} from the last {REPLAY_DAYS} days: no bills would change.",
            bills.len(),
            plural(bills.len())
        )
    } else if parts.is_empty() {
        format!(
            "Checked {} {} from the last {REPLAY_DAYS} days: {changed_count} {} would change.",
            bills.len(),
            plural(bills.len()),
            plural(changed_count)
        )
    } else {
        format!(
            "Checked {} {} from the last {REPLAY_DAYS} days: {}.",
            bills.len(),
            plural(bills.len()),
            parts.join(", ")
        )
    };

    Ok(json!({
        "window_days": REPLAY_DAYS,
        "checked_bills": bills.len(),
        "changed_count": changed_count,
        "would_wait_count": would_wait_count,
        "would_hold_count": would_hold_count,
        "would_require_approval_count": would_require_approval_count,
        "would_no_transfer_count": would_no_transfer_count,
        "would_flag_count": would_flag_count,
        "would_pay_by_count": would_pay_by_count,
        "summary": summary,
        "changes": changes,
    }))
}

// ── Views & Validation Helpers ───────────────────────────────────────────────

async fn vendor_names_for_rows(
    cx: &mut Cx<'_>,
    rows: &[&RuleSetVersionRow],
) -> Result<HashMap<Uuid, String>, CommandError> {
    let mut ids = Vec::new();
    for row in rows {
        ids.extend(row.group_changes.all_vendor_ids());
    }
    ids.sort_unstable();
    ids.dedup();
    Ok(store::vendor_groups::vendor_names_by_id(&mut cx.tx, &ids).await?)
}

async fn base_versions_for_rows(
    cx: &mut Cx<'_>,
    rows: &[&RuleSetVersionRow],
) -> Result<HashMap<Uuid, RuleSetVersionRow>, CommandError> {
    let mut ids: Vec<Uuid> = rows.iter().filter_map(|r| r.base_version_id).collect();
    ids.sort_unstable();
    ids.dedup();
    Ok(db::rule_set_versions_by_id(&mut cx.tx, &ids).await?)
}

fn groups_view(groups: &ProposedGroups, vendor_names: &HashMap<Uuid, String>) -> Option<Value> {
    if groups.is_empty() {
        return None;
    }
    let define: Vec<Value> = groups
        .define
        .iter()
        .map(|d| {
            json!({
                "name": d.name,
                "description": d.description,
            })
        })
        .collect();
    let add: Vec<Value> = groups
        .add
        .iter()
        .map(|a| {
            let vendors: Vec<Value> = a
                .vendor_ids
                .iter()
                .map(|vid| {
                    let name = vendor_names
                        .get(vid)
                        .cloned()
                        .unwrap_or_else(|| vid.to_string());
                    json!({ "id": vid, "name": name })
                })
                .collect();
            json!({
                "group": a.group,
                "vendor_ids": a.vendor_ids,
                "vendors": vendors,
            })
        })
        .collect();
    Some(json!({
        "define": define,
        "add": add,
    }))
}

fn version_view(row: &RuleSetVersionRow, vendor_names: &HashMap<Uuid, String>) -> Value {
    let mut v = json!({
        "id": row.id,
        "version": row.version,
        "base_version_id": row.base_version_id,
        "status": row.status,
        "reason": row.reason,
        "proposed_by": row.proposed_by,
        "proposed_at": row.created_at,
        "decided_by": row.decided_by,
        "decided_at": row.decided_at,
        "rules": row.rule_set.rules,
        "readings": domain::describe_rule_set(&row.rule_set),
    });
    if let Some(groups) = groups_view(&row.group_changes, vendor_names) {
        v["groups"] = groups;
    }
    v
}

fn proposal_view_summary(
    row: &RuleSetVersionRow,
    vendor_names: &HashMap<Uuid, String>,
    base: Option<&RuleSetVersionRow>,
) -> Value {
    let mut v = version_view(row, vendor_names);
    v["proposal_id"] = json!(row.id);
    v["base_version"] = json!(base.and_then(|b| b.version));
    v["base_rules"] = match base {
        Some(b) => json!(b.rule_set.rules),
        None => json!([]),
    };
    v
}

/// Validates proposed vendor groups and every `vendor.groups` reference in
/// `rule_set`:
/// - live group count + proposed `define` count <= `MAX_LIVE_GROUPS` (50),
/// - no proposed `define` name collides with an already-live group,
/// - every group in `add` exists live or is defined in this proposal,
/// - every vendor in `add` exists and is visible to the caller,
/// - every group named by any rule exists live or is defined in this proposal.
async fn validate_groups_and_references(
    cx: &mut Cx<'_>,
    rule_set: &RuleSet,
    proposed_groups: &ProposedGroups,
) -> Result<(), CommandError> {
    let live_groups = store::vendor_groups::list_groups(&mut cx.tx, false).await?;
    let live_names: HashSet<String> = live_groups.into_iter().map(|g| g.group.name).collect();

    if live_names.len() + proposed_groups.define.len() > vg_domain::MAX_LIVE_GROUPS {
        return Err(CommandError::Conflict(format!(
            "a company can have at most {} live vendor groups; retire one before adding another",
            vg_domain::MAX_LIVE_GROUPS
        )));
    }
    for def in &proposed_groups.define {
        if live_names.contains(&def.name) {
            return Err(CommandError::Conflict(format!(
                "a live vendor group named {:?} already exists",
                def.name
            )));
        }
    }

    let mut effective_live: HashSet<&str> = live_names.iter().map(String::as_str).collect();
    for def in &proposed_groups.define {
        effective_live.insert(def.name.as_str());
    }

    let mut checked_vendors = HashSet::new();
    for entry in &proposed_groups.add {
        if !effective_live.contains(entry.group.as_str()) {
            return Err(CommandError::Invalid(format!(
                "vendor group {:?} does not exist and is not defined in this proposal",
                entry.group
            )));
        }
        for &vid in &entry.vendor_ids {
            if checked_vendors.insert(vid) {
                super::requests::visible_vendor(cx, vid).await?;
            }
        }
    }

    for (rule_name, group_name) in domain::referenced_vendor_groups(rule_set) {
        if !effective_live.contains(group_name.as_str()) {
            return Err(CommandError::Invalid(format!(
                "rule {rule_name:?} references vendor group {group_name:?}, which does not exist and is not defined in this proposal"
            )));
        }
    }

    Ok(())
}

/// Checks that any named `person` approver who is already a person in this
/// company has `Permission::Approve` (Approver or Admin role). Actors who
/// aren't people here yet are allowed (matching `workflows::approver_refusal`).
async fn approver_refusal(cx: &mut Cx<'_>, set: &RuleSet) -> Result<(), CommandError> {
    let named = domain::named_approvers(set);
    if named.is_empty() {
        return Ok(());
    }
    let mut roles_of = HashMap::new();
    for p in store::people(&mut cx.tx, cx.org).await? {
        roles_of.insert(
            p.actor.clone(),
            store::actor_roles(&mut cx.tx, cx.org, &p.actor).await?,
        );
    }
    let mut refused = Vec::new();
    let mut seen = HashSet::new();
    for (rule_name, actor) in named {
        if let Some(roles) = roles_of.get(actor)
            && !Permission::Approve.allows(roles)
            && seen.insert((rule_name, actor))
        {
            refused.push(format!("rule {rule_name}: {actor}"));
        }
    }
    if refused.is_empty() {
        Ok(())
    } else {
        Err(CommandError::Conflict(format!(
            "{} can't approve bills: give them the Approver (or Admin) role first, or name someone else",
            refused.join(", ")
        )))
    }
}

async fn current_view(cx: &mut Cx<'_>, include_replay: bool) -> Result<Value, CommandError> {
    let active = db::active_rule_set(&mut cx.tx).await?;
    let proposals = db::open_proposals(&mut cx.tx).await?;
    let mut all_rows: Vec<&RuleSetVersionRow> = proposals.iter().collect();
    if let Some(a) = &active {
        all_rows.push(a);
    }
    let vendor_names = vendor_names_for_rows(cx, &all_rows).await?;

    let proposal_refs: Vec<&RuleSetVersionRow> = proposals.iter().collect();
    let base_versions = base_versions_for_rows(cx, &proposal_refs).await?;
    let mut proposal_views = Vec::with_capacity(proposals.len());
    for p in &proposals {
        let base = p.base_version_id.and_then(|id| base_versions.get(&id));
        let mut view = proposal_view_summary(p, &vendor_names, base);
        if include_replay {
            view["replay"] = replay_proposal(cx, &p.rule_set, &p.group_changes).await?;
        }
        proposal_views.push(view);
    }
    let active_rules = active
        .as_ref()
        .map(|r| r.rule_set.clone())
        .unwrap_or_default();
    Ok(json!({
        "active": active.as_ref().map(|a| version_view(a, &vendor_names)),
        "rule_set_version_id": active.as_ref().map(|r| r.id),
        "version": active.as_ref().and_then(|r| r.version),
        "rules": active_rules.rules,
        "readings": domain::describe_rule_set(&active_rules),
        "proposals": proposal_views,
        "schema": domain::fact_schema(),
    }))
}

// ── Commands ─────────────────────────────────────────────────────────────────

pub async fn list(cx: &mut Cx<'_>) -> Result<Value, CommandError> {
    current_view(cx, true).await
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Get {
    id: Option<Uuid>,
    version: Option<i32>,
}

pub async fn get(cx: &mut Cx<'_>, input: Get) -> Result<Value, CommandError> {
    if input.id.is_some() && input.version.is_some() {
        return Err(CommandError::Invalid(
            "pass either id or version, not both".into(),
        ));
    }
    let row = if let Some(id) = input.id {
        db::get_rule_set(&mut cx.tx, id)
            .await?
            .ok_or(CommandError::NotFound("rule set version"))?
    } else if let Some(ver) = input.version {
        let hist = db::history(&mut cx.tx, 200).await?;
        hist.into_iter()
            .find(|r| r.version == Some(ver))
            .ok_or(CommandError::NotFound("rule set version"))?
    } else {
        return current_view(cx, true).await;
    };
    let vendor_names = vendor_names_for_rows(cx, &[&row]).await?;
    let out = if row.status == "proposed" {
        let base = match row.base_version_id {
            Some(id) => db::get_rule_set(&mut cx.tx, id).await?,
            None => None,
        };
        let mut v = proposal_view_summary(&row, &vendor_names, base.as_ref());
        v["replay"] = replay_proposal(cx, &row.rule_set, &row.group_changes).await?;
        v
    } else {
        version_view(&row, &vendor_names)
    };
    Ok(out)
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct History {
    limit: Option<i64>,
}

pub async fn history(cx: &mut Cx<'_>, input: History) -> Result<Value, CommandError> {
    let limit = input.limit.unwrap_or(50).clamp(1, 200);
    let rows = db::history(&mut cx.tx, limit).await?;
    let refs: Vec<&RuleSetVersionRow> = rows.iter().collect();
    let vendor_names = vendor_names_for_rows(cx, &refs).await?;
    Ok(json!({
        "versions": rows
            .iter()
            .map(|r| version_view(r, &vendor_names))
            .collect::<Vec<_>>(),
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Propose {
    rules: Vec<Rule>,
    reason: Option<String>,
    #[serde(default)]
    groups: Option<ProposedGroups>,
}

pub async fn propose(cx: &mut Cx<'_>, input: Propose) -> Result<Value, CommandError> {
    let rule_set = RuleSet { rules: input.rules };
    domain::validate_rule_set(&rule_set).map_err(CommandError::Invalid)?;
    approver_refusal(cx, &rule_set).await?;

    let proposed_groups = match input.groups {
        Some(raw) => vg_domain::normalize_proposed_groups(&raw).map_err(CommandError::Invalid)?,
        None => ProposedGroups::default(),
    };
    validate_groups_and_references(cx, &rule_set, &proposed_groups).await?;

    let active = db::active_rule_set(&mut cx.tx).await?;
    let base_version_id = active.as_ref().map(|r| r.id);
    let baseline_set = active
        .as_ref()
        .map(|r| r.rule_set.clone())
        .unwrap_or_default();
    let rules_unchanged = baseline_set == rule_set;
    if rules_unchanged {
        if proposed_groups.is_empty() {
            return Err(CommandError::Conflict(
                "those are already the active workflow rules".into(),
            ));
        }
        if proposed_groups.define.is_empty() {
            let vids = proposed_groups.all_vendor_ids();
            let current_memberships =
                store::vendor_groups::groups_for_vendors(&mut cx.tx, &vids).await?;
            let has_new_member = proposed_groups.add.iter().any(|entry| {
                entry.vendor_ids.iter().any(|vid| {
                    !current_memberships
                        .get(vid)
                        .is_some_and(|gs| gs.iter().any(|g| g == &entry.group))
                })
            });
            if !has_new_member {
                return Err(CommandError::Conflict(
                    "every listed vendor is already in those groups and the rules are unchanged"
                        .into(),
                ));
            }
        }
    }

    let reason = text(input.reason);
    let replay = replay_proposal(cx, &rule_set, &proposed_groups).await?;
    let row = db::insert_proposal(
        &mut cx.tx,
        NewRuleProposal {
            org_id: cx.org,
            base_version_id,
            rule_set: &rule_set,
            group_changes: &proposed_groups,
            reason: reason.as_deref(),
            proposed_by: &cx.actor.name,
            created_at: cx.now,
        },
    )
    .await?;

    let mut proposed_payload = json!({
        "proposal_id": row.id,
        "rule_count": row.rule_set.rules.len(),
        "reason": reason,
    });
    if !row.group_changes.is_empty() {
        proposed_payload["groups_defined_count"] = json!(row.group_changes.define.len());
        proposed_payload["members_added_count"] = json!(
            row.group_changes
                .add
                .iter()
                .map(|a| a.vendor_ids.len())
                .sum::<usize>()
        );
    }
    cx.emit("rule.proposed", row.id, proposed_payload).await?;

    let vendor_names = vendor_names_for_rows(cx, &[&row]).await?;
    let mut out = proposal_view_summary(&row, &vendor_names, active.as_ref());
    out["replay"] = replay;
    out["next"] = json!(
        "A person Admin reviews the reading and 90-day replay, then runs rule.accept or rule.decline."
    );
    Ok(out)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Decide {
    proposal_id: Uuid,
    reason: Option<String>,
}

pub async fn decide(cx: &mut Cx<'_>, input: Decide, accept: bool) -> Result<Value, CommandError> {
    db::lock_rule_sets(&mut cx.tx, cx.org).await?;
    let row = db::get_rule_set_for_update(&mut cx.tx, input.proposal_id)
        .await?
        .ok_or(CommandError::NotFound("rule proposal"))?;
    if row.status != "proposed" {
        return Err(CommandError::Conflict(format!(
            "this rule proposal is already {}",
            row.status
        )));
    }
    if accept {
        let active = db::active_rule_set(&mut cx.tx).await?;
        let active_id = active.as_ref().map(|r| r.id);
        if active_id != row.base_version_id {
            let base_ver = match row.base_version_id {
                Some(id) => db::get_rule_set(&mut cx.tx, id)
                    .await?
                    .and_then(|r| r.version),
                None => None,
            };
            let active_ver = active.as_ref().and_then(|r| r.version);
            let base_label = match base_ver {
                Some(n) => format!("version {n}"),
                None => "no active version".to_string(),
            };
            let active_label = match active_ver {
                Some(m) => format!("version {m}"),
                None => "no version".to_string(),
            };
            return Err(CommandError::Conflict(format!(
                "This proposal was made against {base_label}; {active_label} is now active. Ask for a new proposal."
            )));
        }

        // Lock vendor groups (strictly after lock_rule_sets) so live-group count,
        // group definitions, and referenced-group checks stay atomic against
        // concurrent vendor_group.define / vendor_group.retire.
        store::vendor_groups::lock_groups(&mut cx.tx, cx.org).await?;
        // Accepting re-validates rules, named approvers, proposed groups, and group references.
        domain::validate_rule_set(&row.rule_set).map_err(CommandError::Invalid)?;
        approver_refusal(cx, &row.rule_set).await?;
        let normalized_groups = vg_domain::normalize_proposed_groups(&row.group_changes)
            .map_err(CommandError::Invalid)?;
        validate_groups_and_references(cx, &row.rule_set, &normalized_groups).await?;

        let mut created_groups: HashMap<String, vg_domain::VendorGroup> = HashMap::new();
        let mut defined_names: Vec<String> = Vec::new();
        for def in &normalized_groups.define {
            let id = Uuid::new_v4();
            let group = store::vendor_groups::insert_group(
                &mut cx.tx,
                cx.org,
                id,
                &def.name,
                def.description.as_deref(),
                &cx.actor.name,
                cx.now,
            )
            .await?
            .ok_or_else(|| {
                CommandError::Conflict(format!(
                    "a live vendor group named {:?} already exists",
                    def.name
                ))
            })?;
            cx.emit(
                "vendor_group.defined",
                group.id,
                json!({
                    "group_id": group.id,
                    "name": group.name,
                    "description": group.description,
                    "proposal_id": row.id,
                }),
            )
            .await?;
            defined_names.push(group.name.clone());
            created_groups.insert(group.name.clone(), group);
        }

        let mut members_added_count = 0usize;
        for entry in &normalized_groups.add {
            let group = if let Some(g) = created_groups.get(&entry.group) {
                g.clone()
            } else {
                store::vendor_groups::get_live_by_name(&mut cx.tx, &entry.group)
                    .await?
                    .ok_or(CommandError::NotFound("vendor group"))?
            };
            for &vendor_id in &entry.vendor_ids {
                let inserted = store::vendor_groups::add_member(
                    &mut cx.tx,
                    cx.org,
                    vendor_id,
                    group.id,
                    &cx.actor.name,
                    cx.now,
                )
                .await?;
                if inserted {
                    members_added_count += 1;
                    cx.emit(
                        "vendor.group_added",
                        vendor_id,
                        json!({
                            "vendor_id": vendor_id,
                            "group_id": group.id,
                            "group": group.name,
                            "proposal_id": row.id,
                        }),
                    )
                    .await?;
                }
            }
        }

        let baseline_set = active
            .as_ref()
            .map(|r| r.rule_set.clone())
            .unwrap_or_default();
        let decision = if baseline_set == row.rule_set {
            ProposalDecision::AcceptGroupsOnly
        } else {
            ProposalDecision::Activate
        };
        let decided =
            db::decide_proposal(&mut cx.tx, row.id, decision, &cx.actor.name, cx.now).await?;
        let mut payload = json!({
            "proposal_id": decided.id,
            "version": decided.version,
            "rule_count": decided.rule_set.rules.len(),
            "reason": text(input.reason),
        });
        if !defined_names.is_empty() {
            payload["groups_defined"] = json!(defined_names);
        }
        if members_added_count > 0 {
            payload["members_added_count"] = json!(members_added_count);
        }
        cx.emit("rule.accepted", decided.id, payload).await?;
    } else {
        let decided = db::decide_proposal(
            &mut cx.tx,
            row.id,
            ProposalDecision::Decline,
            &cx.actor.name,
            cx.now,
        )
        .await?;
        cx.emit(
            "rule.declined",
            decided.id,
            json!({
                "proposal_id": decided.id,
                "version": decided.version,
                "rule_count": decided.rule_set.rules.len(),
                "reason": text(input.reason),
            }),
        )
        .await?;
    }
    current_view(cx, false).await
}
