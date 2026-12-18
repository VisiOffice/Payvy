//! Vendor workflows: the path a bill takes from arrival to payment.
//!
//! A workflow is an ordered list of steps that ends in exactly one `pay`
//! step. A bill pins the workflow version it arrived under, so editing a
//! workflow never changes a bill already in flight.
//!
//! Where a bill stands is never stored. [`evaluate`] derives it from facts
//! (approvals, signals, release) every time, the same way a balance is
//! computed from entries. That keeps the chart, the status and the audit
//! trail from disagreeing.

use std::collections::HashSet;

use chrono::{DateTime, Duration, NaiveDate, Utc};
use serde::{Deserialize, Serialize};

use crate::Cents;
use crate::workflow_rules::{
    RuleApproval, RuleApprovalKind, RuleCause, RuleEffects, RuleFlag, RuleNoTransfer, RulePayBy,
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Workflow {
    pub steps: Vec<Step>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Step {
    /// Stable within a workflow; approvals and the chart refer to it.
    pub id: String,
    #[serde(flatten)]
    pub kind: StepKind,
}

/// Maximum extra days after a purchase order's period end in `wait_until`.
pub const MAX_WAIT_UNTIL_DAYS_AFTER: u32 = 60;

/// The supported `wait_until` target.
pub const WAIT_UNTIL_PO_PERIOD_END: &str = "po_period_end";

fn is_zero_u32(v: &u32) -> bool {
    *v == 0
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum StepKind {
    /// People sign off. An empty `approvers` list means any person in the
    /// organization. With `min_amount_cents`, bills below it skip the step.
    Approve {
        #[serde(default)]
        approvers: Vec<String>,
        #[serde(default)]
        require: Require,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        min_amount_cents: Option<Cents>,
    },
    /// Wait a number of days after the previous step finished.
    Hold { days: u32 },
    /// Wait until something outside Payvy happens, reported as a signal on
    /// the bill: e.g. `customer_funded` when the invoice that pays for this
    /// cost has been paid.
    WaitFor {
        signal: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
    },
    /// Wait until a derived date has passed — currently `po_period_end`,
    /// satisfied once the current company date is after the latest `period_end`
    /// of the bill's live purchase-order allocations plus `days_after` (0–60).
    WaitUntil {
        what: String,
        #[serde(default, skip_serializing_if = "is_zero_u32")]
        days_after: u32,
    },
    /// The last step. `auto` makes the bill ready to pay as soon as it gets
    /// here; `manual` waits for a person in `by` (empty: any person) to
    /// release it.
    Pay {
        #[serde(default)]
        release: Release,
        #[serde(default)]
        by: Vec<String>,
    },
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Require {
    /// One of the approvers.
    #[default]
    Any,
    /// Every listed approver.
    All,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Release {
    #[default]
    Manual,
    Auto,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum WorkflowError {
    #[error("a workflow needs at least a pay step")]
    Empty,
    #[error("step id {0:?} is used twice")]
    DuplicateId(String),
    #[error("step id {0:?} must be 1-40 characters of a-z, 0-9, _ or -")]
    BadId(String),
    #[error("the last step must be the only pay step")]
    PayNotLast,
    #[error("step {0}: require \"all\" needs a list of approvers")]
    AllWithoutApprovers(String),
    #[error("step {0}: an approver is listed twice")]
    DuplicateApprover(String),
    #[error("step {0}: min_amount_cents can't be negative")]
    NegativeAmount(String),
    #[error("step {0}: a hold is 1 to 365 days")]
    BadHold(String),
    #[error("step {0}: signal must be 1-60 characters of a-z, 0-9 or _")]
    BadSignal(String),
    #[error("step {0}: wait_until \"what\" must be \"po_period_end\"")]
    BadWaitUntil(String),
    #[error("step {0}: days_after must be 0 to 60")]
    BadWaitUntilDays(String),
    #[error(
        "step {0}: its approvers are already needed by an earlier step, and one person gives a bill one approval; name someone else"
    )]
    SamePersonTwice(String),
}

impl Workflow {
    /// The workflow used when a vendor has none and the organization has set
    /// no default: any person releases each bill for payment.
    pub fn builtin_default() -> Self {
        Workflow {
            steps: vec![Step {
                id: "pay".into(),
                kind: StepKind::Pay {
                    release: Release::Manual,
                    by: vec![],
                },
            }],
        }
    }

    pub fn validate(&self) -> Result<(), WorkflowError> {
        let Some(last) = self.steps.last() else {
            return Err(WorkflowError::Empty);
        };
        if !matches!(last.kind, StepKind::Pay { .. })
            || self
                .steps
                .iter()
                .filter(|s| matches!(s.kind, StepKind::Pay { .. }))
                .count()
                != 1
        {
            return Err(WorkflowError::PayNotLast);
        }
        let mut ids = HashSet::new();
        for step in &self.steps {
            let id = &step.id;
            if !(1..=40).contains(&id.len())
                || !id
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
            {
                return Err(WorkflowError::BadId(id.clone()));
            }
            if !ids.insert(id.as_str()) {
                return Err(WorkflowError::DuplicateId(id.clone()));
            }
            match &step.kind {
                StepKind::Approve {
                    approvers,
                    require,
                    min_amount_cents,
                } => {
                    if *require == Require::All && approvers.is_empty() {
                        return Err(WorkflowError::AllWithoutApprovers(id.clone()));
                    }
                    if approvers.iter().collect::<HashSet<_>>().len() != approvers.len() {
                        return Err(WorkflowError::DuplicateApprover(id.clone()));
                    }
                    if min_amount_cents.is_some_and(|c| c < 0) {
                        return Err(WorkflowError::NegativeAmount(id.clone()));
                    }
                }
                StepKind::Hold { days } => {
                    if !(1..=365).contains(days) {
                        return Err(WorkflowError::BadHold(id.clone()));
                    }
                }
                StepKind::WaitFor { signal, .. } => {
                    if !valid_signal(signal) {
                        return Err(WorkflowError::BadSignal(id.clone()));
                    }
                }
                StepKind::WaitUntil { what, days_after } => {
                    if what != WAIT_UNTIL_PO_PERIOD_END {
                        return Err(WorkflowError::BadWaitUntil(id.clone()));
                    }
                    if *days_after > MAX_WAIT_UNTIL_DAYS_AFTER {
                        return Err(WorkflowError::BadWaitUntilDays(id.clone()));
                    }
                }
                StepKind::Pay { by, .. } => {
                    if by.iter().collect::<HashSet<_>>().len() != by.len() {
                        return Err(WorkflowError::DuplicateApprover(id.clone()));
                    }
                }
            }
        }
        if let Some(step) = crate::duties::needs_a_person_twice(self) {
            return Err(WorkflowError::SamePersonTwice(step));
        }
        Ok(())
    }

    pub fn step(&self, id: &str) -> Option<&Step> {
        self.steps.iter().find(|s| s.id == id)
    }

    /// A Mermaid flowchart of the workflow, for agents and docs. The web app
    /// draws its own chart from the same steps.
    pub fn mermaid(&self) -> String {
        let mut out = String::from("flowchart LR\n  received([Bill received])\n");
        let mut prev = "received".to_owned();
        for (i, step) in self.steps.iter().enumerate() {
            let node = format!("s{i}");
            let label = step.describe().replace('"', "'");
            let shape = match step.kind {
                StepKind::Pay { .. } => format!("{node}[[\"{label}\"]]"),
                StepKind::Hold { .. } | StepKind::WaitFor { .. } | StepKind::WaitUntil { .. } => {
                    format!("{node}{{{{\"{label}\"}}}}")
                }
                StepKind::Approve { .. } => format!("{node}[\"{label}\"]"),
            };
            out.push_str(&format!("  {prev} --> {shape}\n"));
            prev = node;
        }
        out
    }
}

impl Step {
    /// One line a person can read: "Approve: any of alice, bob (from $5,000.00)".
    pub fn describe(&self) -> String {
        match &self.kind {
            StepKind::Approve {
                approvers,
                require,
                min_amount_cents,
            } => {
                let who = match (approvers.is_empty(), require) {
                    (true, _) => "anyone".to_owned(),
                    (false, Require::Any) if approvers.len() == 1 => approvers[0].clone(),
                    (false, Require::Any) => format!("any of {}", approvers.join(", ")),
                    (false, Require::All) => format!("all of {}", approvers.join(", ")),
                };
                match min_amount_cents {
                    Some(c) => format!("Approve: {who} (from {})", dollars(*c)),
                    None => format!("Approve: {who}"),
                }
            }
            StepKind::Hold { days } => {
                format!("Hold {days} day{}", if *days == 1 { "" } else { "s" })
            }
            StepKind::WaitFor { signal, label } => {
                format!("Wait for {}", label.as_deref().unwrap_or(signal))
            }
            StepKind::WaitUntil { days_after, .. } => match *days_after {
                0 => "Wait until the purchase order's period has ended".to_owned(),
                1 => "Wait until the purchase order's period has ended and 1 more day".to_owned(),
                n => format!("Wait until the purchase order's period has ended and {n} more days"),
            },
            StepKind::Pay {
                release: Release::Auto,
                ..
            } => "Pay automatically".to_owned(),
            StepKind::Pay {
                release: Release::Manual,
                by,
            } if by.is_empty() => "Pay when released".to_owned(),
            StepKind::Pay {
                release: Release::Manual,
                by,
            } => format!("Pay when released by {}", by.join(" or ")),
        }
    }
}

pub fn valid_signal(s: &str) -> bool {
    (1..=60).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

pub fn dollars(cents: Cents) -> String {
    let sign = if cents < 0 { "-" } else { "" };
    let c = cents.unsigned_abs();
    let whole = (c / 100).to_string();
    let mut grouped = String::new();
    for (i, ch) in whole.chars().enumerate() {
        if i > 0 && (whole.len() - i).is_multiple_of(3) {
            grouped.push(',');
        }
        grouped.push(ch);
    }
    format!("{sign}${grouped}.{:02}", c % 100)
}

// ── Evaluation ──────────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Approval {
    pub step_id: String,
    pub actor: String,
    pub at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Signal {
    pub key: String,
    pub at: DateTime<Utc>,
}

/// Customer funding reaching a bill through its purchase orders: who
/// recorded the latest live funding row and when.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FundedMark {
    pub by: String,
    pub at: DateTime<Utc>,
}

/// Period-end fact from one live purchase order allocated to a bill.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PoPeriodEnd {
    pub po_number: String,
    pub period_end: Option<NaiveDate>,
}

/// Everything evaluation needs to know about one open bill.
#[derive(Debug, Clone)]
pub struct Facts<'a> {
    pub amount_cents: Cents,
    /// ISO 4217 currency of `amount_cents`/`payable_cents`. Approval
    /// thresholds (`min_amount_cents`) and auto-pay limits are USD amounts:
    /// they apply only to USD bills and are never applied to another
    /// currency (no rate is guessed).
    pub currency: String,
    pub received_at: DateTime<Utc>,
    pub approvals: &'a [Approval],
    pub signals: &'a [Signal],
    pub released_at: Option<DateTime<Utc>>,
    /// A payment for this bill didn't go or came back, so even an automatic
    /// pay step waits for a person to release it.
    pub release_by_person: bool,
    /// This bill was released to a per-bill card on file, then PO customer
    /// funding dropped below its pinned policy before the vendor charged, so
    /// the card room was withdrawn. Even an automatic pay step — and a manual
    /// pay step — waits for a person with this reason naming the lost funding.
    pub card_funding_withdrawn: Option<String>,
    /// The bill is payable only because a person permitted a PO exception
    /// (an override). Even an automatic pay step then waits for a person —
    /// someone other than the overrider must release it — so the bill is
    /// never ready_to_pay and no payment worker ever picks it up.
    pub payable_by_override: bool,
    /// A live "paid outside Payvy" declaration concerns (or ambiguously may
    /// concern) this bill. Even an automatic pay step then waits for a person
    /// with this reason, so the payment worker never picks it up.
    pub declared_paid_outside: Option<String>,
    /// The bill's POs carry different cards on file, so no card can be
    /// chosen for it. Even an automatic pay step then waits for a
    /// person with this reason; it is never paid by transfer either.
    pub card_conflict: Option<String>,
    /// The vendor's accepted payee is only at a bank auto-pay may not use
    /// (#242: auto-pay pays through the vendor's preferred bank, else the
    /// default, and never switches to another). Even an automatic pay step
    /// then waits for a person, with this reason.
    pub auto_pay_bank: Option<String>,
    /// Part of this bill is disputed (open, or closed as written off or
    /// credited): it never pays automatically, whatever the pay step
    /// says. The reason names the dispute.
    pub disputed: Option<String>,
    /// A live vendor memo requires manual release and identifies the credit.
    pub credited: Option<String>,
    /// The amount compared with the payment limit. Approval thresholds use the invoice.
    pub payable_cents: Cents,
    /// The customer has paid for this bill through its purchase orders
    /// (server-computed from the POs' funding rows): who recorded the
    /// latest live funding and when. Satisfies a `wait_for
    /// customer_funded` step the way the bill's own signal does.
    pub customer_funded: Option<FundedMark>,
    /// Live purchase-order allocations' `period_end` dates for this bill
    /// (empty when the bill has no live allocation). Used by `wait_until`
    /// with `what: "po_period_end"`.
    pub po_period_ends: &'a [PoPeriodEnd],
    /// The most an automatic pay step may pay without a person. A bill over
    /// it waits for a release, whatever its workflow says.
    pub auto_pay_limit: AutoPayLimit,
    /// The company date at `now` and the zone in which a wait completes.
    pub today: NaiveDate,
    pub time_zone: crate::calendar::Tz,
    pub now: DateTime<Utc>,
    /// Additive duties, waits, holds, and notices from the bill's pinned
    /// workflow rule set (None when unpinned or no rules matched).
    pub rule_effects: Option<&'a RuleEffects>,
}

// ── Auto-pay ceiling ────────────────────────────────────────────────────────

/// What a company may pay automatically until a person sets its own limit:
/// $5,000.00. Bills above it wait for a person to release them.
pub const DEFAULT_AUTO_PAY_LIMIT_CENTS: Cents = 500_000;

/// The highest limit anyone can set: $1,000,000,000.00. There is no "no
/// limit"; a ceiling is always in force.
pub const MAX_AUTO_PAY_LIMIT_CENTS: Cents = 100_000_000_000;

/// Where the limit in force for a bill comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LimitSource {
    /// The company has not set one; the default applies.
    Default,
    Company,
    Vendor,
}

/// The ceiling on what one bill may pay automatically: the vendor's own
/// limit if it has one (an override, higher or lower), else the company's
/// (or the default).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct AutoPayLimit {
    pub cents: Cents,
    pub source: LimitSource,
}

impl AutoPayLimit {
    pub fn effective(company: Option<Cents>, vendor: Option<Cents>) -> Self {
        let company = match company {
            Some(cents) => AutoPayLimit {
                cents,
                source: LimitSource::Company,
            },
            None => AutoPayLimit {
                cents: DEFAULT_AUTO_PAY_LIMIT_CENTS,
                source: LimitSource::Default,
            },
        };
        match vendor {
            Some(cents) => AutoPayLimit {
                cents,
                source: LimitSource::Vendor,
            },
            None => company,
        }
    }

    /// Whether a bill of this amount may be paid without a person. A bill
    /// exactly at the limit may.
    pub fn allows(&self, amount_cents: Cents) -> bool {
        amount_cents <= self.cents
    }

    /// Why a bill over the limit waits, in words for the inbox.
    pub fn reason(&self) -> String {
        match self.source {
            LimitSource::Vendor => {
                format!("Over this vendor's {} auto-pay limit", dollars(self.cents))
            }
            LimitSource::Default | LimitSource::Company => {
                format!("Over the company's {} auto-pay limit", dollars(self.cents))
            }
        }
    }
}

/// Checks a limit someone wants to set.
pub fn check_auto_pay_limit(cents: Cents) -> Result<(), String> {
    if !(0..=MAX_AUTO_PAY_LIMIT_CENTS).contains(&cents) {
        return Err(format!(
            "an auto-pay limit is $0.00 to {}",
            dollars(MAX_AUTO_PAY_LIMIT_CENTS)
        ));
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum StepState {
    Done {
        at: DateTime<Utc>,
    },
    Skipped {
        reason: String,
    },
    /// The step the bill is on now.
    Active,
    /// After the active step.
    Pending,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum Status {
    AwaitingApproval {
        step_id: String,
        waiting_on: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rule_cause: Option<RuleCause>,
    },
    Held {
        step_id: String,
        until: DateTime<Utc>,
    },
    WaitingFor {
        step_id: String,
        signal: String,
    },
    WaitingUntil {
        step_id: String,
        what: String,
        /// Company calendar date on which this step becomes satisfied, when
        /// known (i.e. every allocated PO has a `period_end`, or from a rule).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        until: Option<NaiveDate>,
        #[serde(default, skip_serializing_if = "is_zero_u32")]
        days_after: u32,
        reason: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rule_cause: Option<RuleCause>,
    },
    AwaitingRelease {
        by: Vec<String>,
        /// Why an automatic pay step waits for a person instead, e.g.
        /// "Over the $5,000.00 auto-pay limit".
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rule_cause: Option<RuleCause>,
    },
    ReadyToPay,
    Released {
        at: DateTime<Utc>,
    },
}

impl Status {
    pub fn name(&self) -> &'static str {
        match self {
            Status::AwaitingApproval { .. } => "awaiting_approval",
            Status::Held { .. } => "held",
            Status::WaitingFor { .. } => "waiting_for",
            Status::WaitingUntil { .. } => "waiting_until",
            Status::AwaitingRelease { .. } => "awaiting_release",
            Status::ReadyToPay => "ready_to_pay",
            Status::Released { .. } => "released",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StepProgress {
    pub id: String,
    pub describe: String,
    #[serde(flatten)]
    pub state: StepState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rule_cause: Option<RuleCause>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Progress {
    #[serde(flatten)]
    pub status: Status,
    pub steps: Vec<StepProgress>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub flags: Vec<RuleFlag>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pay_by: Vec<RulePayBy>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub no_transfers: Vec<RuleNoTransfer>,
    #[serde(skip)]
    pub rule_approvals: Vec<RuleApproval>,
}

impl Progress {
    /// The step a person can act on now, if any.
    pub fn active_step(&self) -> Option<&str> {
        self.steps
            .iter()
            .find(|s| s.state == StepState::Active)
            .map(|s| s.id.as_str())
    }
}

/// Where a bill stands in its workflow. The workflow must be valid.
///
/// Steps run in order. Each finishes at a moment, and the next starts from
/// it: a hold counts its days from when the step before it finished.
/// Approvals recorded on a later step don't count until the bill gets there,
/// but they aren't lost (the dispatcher refuses them anyway).
pub fn evaluate(workflow: &Workflow, facts: &Facts) -> Progress {
    let mut steps = Vec::with_capacity(
        workflow.steps.len()
            + facts
                .rule_effects
                .map_or(0, |r| r.approvals.len() + r.waits.len()),
    );
    let mut cursor = facts.received_at;
    let mut status = None;

    for step in &workflow.steps {
        let progress = |state, rule_cause| StepProgress {
            id: step.id.clone(),
            describe: step.describe(),
            state,
            rule_cause,
        };
        if matches!(step.kind, StepKind::Pay { .. })
            && let Some(effects) = facts.rule_effects
        {
            // Rule-added approvals run before the final pay step.
            for ra in &effects.approvals {
                let cause = RuleCause {
                    rule: ra.rule.clone(),
                    action: "require_approval".into(),
                };
                let desc = match &ra.kind {
                    RuleApprovalKind::Person { actor } => {
                        format!("Approve (rule {}): {actor}", ra.rule)
                    }
                    RuleApprovalKind::Role { role, count } if *count == 1 => {
                        format!("Approve (rule {}): 1 {role}", ra.rule)
                    }
                    RuleApprovalKind::Role { role, count } => {
                        format!("Approve (rule {}): {count} {role}s", ra.rule)
                    }
                };
                if status.is_some() {
                    steps.push(StepProgress {
                        id: ra.step_id.clone(),
                        describe: desc,
                        state: StepState::Pending,
                        rule_cause: Some(cause),
                    });
                    continue;
                }
                match &ra.kind {
                    RuleApprovalKind::Person { actor } => {
                        let done_at = facts
                            .approvals
                            .iter()
                            .filter(|a| a.step_id == ra.step_id && a.actor == *actor)
                            .map(|a| a.at)
                            .min();
                        match done_at {
                            Some(at) => {
                                cursor = cursor.max(at);
                                steps.push(StepProgress {
                                    id: ra.step_id.clone(),
                                    describe: desc,
                                    state: StepState::Done { at: cursor },
                                    rule_cause: Some(cause),
                                });
                            }
                            None => {
                                status = Some(Status::AwaitingApproval {
                                    step_id: ra.step_id.clone(),
                                    waiting_on: vec![actor.clone()],
                                    rule_cause: Some(cause.clone()),
                                });
                                steps.push(StepProgress {
                                    id: ra.step_id.clone(),
                                    describe: desc,
                                    state: StepState::Active,
                                    rule_cause: Some(cause),
                                });
                            }
                        }
                    }
                    RuleApprovalKind::Role { count, .. } => {
                        let mut by_actor: std::collections::HashMap<&str, DateTime<Utc>> =
                            std::collections::HashMap::new();
                        for a in facts.approvals.iter().filter(|a| a.step_id == ra.step_id) {
                            by_actor
                                .entry(a.actor.as_str())
                                .and_modify(|prev| {
                                    if a.at < *prev {
                                        *prev = a.at;
                                    }
                                })
                                .or_insert(a.at);
                        }
                        let mut times: Vec<DateTime<Utc>> = by_actor.values().copied().collect();
                        times.sort_unstable();
                        let needed = (*count).max(1) as usize;
                        if times.len() >= needed {
                            cursor = cursor.max(times[needed - 1]);
                            steps.push(StepProgress {
                                id: ra.step_id.clone(),
                                describe: desc,
                                state: StepState::Done { at: cursor },
                                rule_cause: Some(cause),
                            });
                        } else {
                            let waiting_on = if ra.role_actors.is_empty() {
                                Vec::new()
                            } else {
                                ra.role_actors
                                    .iter()
                                    .filter(|a| !by_actor.contains_key(a.as_str()))
                                    .cloned()
                                    .collect()
                            };
                            status = Some(Status::AwaitingApproval {
                                step_id: ra.step_id.clone(),
                                waiting_on,
                                rule_cause: Some(cause.clone()),
                            });
                            steps.push(StepProgress {
                                id: ra.step_id.clone(),
                                describe: desc,
                                state: StepState::Active,
                                rule_cause: Some(cause),
                            });
                        }
                    }
                }
            }
            // Rule-added wait_until dates run before the final pay step.
            for rw in &effects.waits {
                let cause = RuleCause {
                    rule: rw.rule.clone(),
                    action: "wait_until".into(),
                };
                let desc = format!("Wait until {} (rule {})", rw.until, rw.rule);
                if status.is_some() {
                    steps.push(StepProgress {
                        id: rw.step_id.clone(),
                        describe: desc,
                        state: StepState::Pending,
                        rule_cause: Some(cause),
                    });
                    continue;
                }
                if facts.today >= rw.until {
                    let ready_at =
                        crate::calendar::start_of_day(rw.until, facts.time_zone).unwrap_or(cursor);
                    cursor = cursor.max(ready_at);
                    steps.push(StepProgress {
                        id: rw.step_id.clone(),
                        describe: desc,
                        state: StepState::Done { at: cursor },
                        rule_cause: Some(cause),
                    });
                } else {
                    status = Some(Status::WaitingUntil {
                        step_id: rw.step_id.clone(),
                        what: "rule".into(),
                        until: Some(rw.until),
                        days_after: 0,
                        reason: format!("rule {}: waiting until {}", rw.rule, rw.until),
                        rule_cause: Some(cause.clone()),
                    });
                    steps.push(StepProgress {
                        id: rw.step_id.clone(),
                        describe: desc,
                        state: StepState::Active,
                        rule_cause: Some(cause),
                    });
                }
            }
        }
        if status.is_some() {
            steps.push(progress(StepState::Pending, None));
            continue;
        }
        match &step.kind {
            StepKind::Approve {
                approvers,
                require,
                min_amount_cents,
            } => {
                // USD thresholds never skip an approval for another currency.
                if facts.currency == crate::currency::USD
                    && let Some(min) = min_amount_cents
                    && facts.amount_cents < *min
                {
                    steps.push(progress(
                        StepState::Skipped {
                            reason: format!("under {}", dollars(*min)),
                        },
                        None,
                    ));
                    continue;
                }
                let mine: Vec<&Approval> = facts
                    .approvals
                    .iter()
                    .filter(|a| {
                        a.step_id == step.id
                            && (approvers.is_empty() || approvers.contains(&a.actor))
                    })
                    .collect();
                let done_at = match require {
                    Require::Any => mine.iter().map(|a| a.at).min(),
                    Require::All => {
                        let latest = approvers
                            .iter()
                            .map(|who| mine.iter().filter(|a| &a.actor == who).map(|a| a.at).min())
                            .collect::<Option<Vec<_>>>();
                        latest.and_then(|ats| ats.into_iter().max())
                    }
                };
                match done_at {
                    Some(at) => {
                        cursor = cursor.max(at);
                        steps.push(progress(StepState::Done { at: cursor }, None));
                    }
                    None => {
                        let waiting_on = match require {
                            Require::Any => approvers.clone(),
                            Require::All => approvers
                                .iter()
                                .filter(|who| !mine.iter().any(|a| &a.actor == *who))
                                .cloned()
                                .collect(),
                        };
                        status = Some(Status::AwaitingApproval {
                            step_id: step.id.clone(),
                            waiting_on,
                            rule_cause: None,
                        });
                        steps.push(progress(StepState::Active, None));
                    }
                }
            }
            StepKind::Hold { days } => {
                let until = cursor + Duration::days(i64::from(*days));
                if facts.now >= until {
                    cursor = until;
                    steps.push(progress(StepState::Done { at: until }, None));
                } else {
                    status = Some(Status::Held {
                        step_id: step.id.clone(),
                        until,
                    });
                    steps.push(progress(StepState::Active, None));
                }
            }
            StepKind::WaitFor { signal, .. } => {
                match facts
                    .signals
                    .iter()
                    .filter(|s| &s.key == signal)
                    .map(|s| s.at)
                    .min()
                    .or_else(|| {
                        if signal == "customer_funded" {
                            facts.customer_funded.as_ref().map(|m| m.at)
                        } else {
                            None
                        }
                    }) {
                    Some(at) => {
                        cursor = cursor.max(at);
                        steps.push(progress(StepState::Done { at: cursor }, None));
                    }
                    None => {
                        status = Some(Status::WaitingFor {
                            step_id: step.id.clone(),
                            signal: signal.clone(),
                        });
                        steps.push(progress(StepState::Active, None));
                    }
                }
            }
            StepKind::WaitUntil { what, days_after } => {
                if facts.po_period_ends.is_empty() {
                    status = Some(Status::WaitingUntil {
                        step_id: step.id.clone(),
                        what: what.clone(),
                        until: None,
                        days_after: *days_after,
                        reason: "not matched to a purchase order".into(),
                        rule_cause: None,
                    });
                    steps.push(progress(StepState::Active, None));
                } else {
                    let missing: Vec<&str> = facts
                        .po_period_ends
                        .iter()
                        .filter(|p| p.period_end.is_none())
                        .map(|p| p.po_number.as_str())
                        .collect();
                    if !missing.is_empty() {
                        let reason = if missing.len() == 1 {
                            format!("PO {} has no period end", missing[0])
                        } else {
                            format!("POs {} have no period end", missing.join(", "))
                        };
                        status = Some(Status::WaitingUntil {
                            step_id: step.id.clone(),
                            what: what.clone(),
                            until: None,
                            days_after: *days_after,
                            reason,
                            rule_cause: None,
                        });
                        steps.push(progress(StepState::Active, None));
                    } else {
                        let latest_end = facts
                            .po_period_ends
                            .iter()
                            .filter_map(|p| p.period_end)
                            .max()
                            .expect("non-empty allocations all have period_end");
                        let target = latest_end + Duration::days(i64::from(*days_after));
                        let ready_on = target + Duration::days(1);
                        if facts.today > target {
                            let ready_at = crate::calendar::start_of_day(ready_on, facts.time_zone)
                                .expect("a past company date has a start");
                            cursor = cursor.max(ready_at);
                            steps.push(progress(StepState::Done { at: cursor }, None));
                        } else {
                            let reason = match *days_after {
                                0 => format!("waiting until {ready_on}, after the period ends"),
                                1 => format!(
                                    "waiting until {ready_on} (1 day after the period ends)"
                                ),
                                n => format!(
                                    "waiting until {ready_on} ({n} days after the period ends)"
                                ),
                            };
                            status = Some(Status::WaitingUntil {
                                step_id: step.id.clone(),
                                what: what.clone(),
                                until: Some(ready_on),
                                days_after: *days_after,
                                reason,
                                rule_cause: None,
                            });
                            steps.push(progress(StepState::Active, None));
                        }
                    }
                }
            }
            StepKind::Pay { release, by } => match facts.released_at {
                Some(at) => {
                    status = Some(Status::Released { at });
                    steps.push(progress(StepState::Done { at: cursor.max(at) }, None));
                }
                None => {
                    let rule_hold = facts.rule_effects.and_then(|e| e.holds.first()).map(|h| {
                        let msg = if h.is_error {
                            h.reason.clone()
                        } else {
                            format!("rule {}: {}", h.rule, h.reason)
                        };
                        (
                            msg,
                            RuleCause {
                                rule: h.rule.clone(),
                                action: "hold_for_person".into(),
                            },
                        )
                    });
                    let rule_no_transfer = facts
                        .rule_effects
                        .and_then(|e| e.no_transfers.first())
                        .map(|nt| {
                            (
                                format!("rule {}: no transfer ({})", nt.rule, nt.reason),
                                RuleCause {
                                    rule: nt.rule.clone(),
                                    action: "no_transfer".into(),
                                },
                            )
                        });
                    let mut pay_rule_cause = None;
                    status = Some(match release {
                        Release::Auto if facts.currency != crate::currency::USD => {
                            Status::AwaitingRelease {
                                by: by.clone(),
                                reason: Some(format!(
                                    "Paying in {} is not supported yet; a person releases it to pay outside Payvy",
                                    facts.currency
                                )),
                                rule_cause: None,
                            }
                        }
                        Release::Auto if facts.credited.is_some() => Status::AwaitingRelease {
                            by: by.clone(),
                            reason: facts.credited.clone(),
                            rule_cause: None,
                        },
                        Release::Auto if facts.disputed.is_some() => Status::AwaitingRelease {
                            by: by.clone(),
                            reason: facts.disputed.clone(),
                            rule_cause: None,
                        },
                        Release::Auto if facts.card_funding_withdrawn.is_some() => {
                            Status::AwaitingRelease {
                                by: by.clone(),
                                reason: facts.card_funding_withdrawn.clone(),
                                rule_cause: None,
                            }
                        }
                        Release::Auto if facts.release_by_person => Status::AwaitingRelease {
                            by: by.clone(),
                            reason: None,
                            rule_cause: None,
                        },
                        Release::Auto if facts.payable_by_override => Status::AwaitingRelease {
                            by: by.clone(),
                            reason: Some(
                                "a PO exception was overridden; someone other than the overrider releases it"
                                    .into(),
                            ),
                            rule_cause: None,
                        },
                        Release::Auto if facts.declared_paid_outside.is_some() => {
                            Status::AwaitingRelease {
                                by: by.clone(),
                                reason: facts.declared_paid_outside.clone(),
                                rule_cause: None,
                            }
                        }
                        Release::Auto if facts.card_conflict.is_some() => {
                            Status::AwaitingRelease {
                                by: by.clone(),
                                reason: facts.card_conflict.clone(),
                                rule_cause: None,
                            }
                        }
                        Release::Auto if facts.auto_pay_bank.is_some() => {
                            Status::AwaitingRelease {
                                by: by.clone(),
                                reason: facts.auto_pay_bank.clone(),
                                rule_cause: None,
                            }
                        }
                        Release::Auto if rule_hold.is_some() => {
                            let (reason, cause) = rule_hold.unwrap();
                            pay_rule_cause = Some(cause.clone());
                            Status::AwaitingRelease {
                                by: by.clone(),
                                reason: Some(reason),
                                rule_cause: Some(cause),
                            }
                        }
                        Release::Auto if rule_no_transfer.is_some() => {
                            let (reason, cause) = rule_no_transfer.unwrap();
                            pay_rule_cause = Some(cause.clone());
                            Status::AwaitingRelease {
                                by: by.clone(),
                                reason: Some(reason),
                                rule_cause: Some(cause),
                            }
                        }
                        Release::Auto if !facts.auto_pay_limit.allows(facts.payable_cents) => {
                            Status::AwaitingRelease {
                                by: by.clone(),
                                reason: Some(facts.auto_pay_limit.reason()),
                                rule_cause: None,
                            }
                        }
                        Release::Auto => Status::ReadyToPay,
                        Release::Manual => {
                            if facts.card_funding_withdrawn.is_some() {
                                Status::AwaitingRelease {
                                    by: by.clone(),
                                    reason: facts.card_funding_withdrawn.clone(),
                                    rule_cause: None,
                                }
                            } else if let Some((reason, cause)) = rule_hold {
                                pay_rule_cause = Some(cause.clone());
                                Status::AwaitingRelease {
                                    by: by.clone(),
                                    reason: Some(reason),
                                    rule_cause: Some(cause),
                                }
                            } else if let Some((reason, cause)) = rule_no_transfer {
                                pay_rule_cause = Some(cause.clone());
                                Status::AwaitingRelease {
                                    by: by.clone(),
                                    reason: Some(reason),
                                    rule_cause: Some(cause),
                                }
                            } else {
                                Status::AwaitingRelease {
                                    by: by.clone(),
                                    reason: None,
                                    rule_cause: None,
                                }
                            }
                        }
                    });
                    steps.push(progress(StepState::Active, pay_rule_cause));
                }
            },
        }
    }
    Progress {
        status: status.expect("a valid workflow ends in a pay step"),
        steps,
        flags: facts
            .rule_effects
            .map(|e| e.flags.clone())
            .unwrap_or_default(),
        pay_by: facts
            .rule_effects
            .map(|e| e.pay_by.clone())
            .unwrap_or_default(),
        no_transfers: facts
            .rule_effects
            .map(|e| e.no_transfers.clone())
            .unwrap_or_default(),
        rule_approvals: facts
            .rule_effects
            .map(|e| e.approvals.clone())
            .unwrap_or_default(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn wf(v: serde_json::Value) -> Workflow {
        let w: Workflow = serde_json::from_value(v).unwrap();
        w.validate().unwrap();
        w
    }

    fn t(day: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(1_800_000_000, 0).unwrap() + Duration::days(day)
    }

    fn approval(step: &str, who: &str, day: i64) -> Approval {
        Approval {
            step_id: step.into(),
            actor: who.into(),
            at: t(day),
        }
    }

    fn facts<'a>(
        amount: Cents,
        approvals: &'a [Approval],
        signals: &'a [Signal],
        now: i64,
    ) -> Facts<'a> {
        Facts {
            amount_cents: amount,
            currency: "USD".into(),
            payable_cents: amount,
            received_at: t(0),
            approvals,
            signals,
            released_at: None,
            release_by_person: false,
            card_funding_withdrawn: None,
            payable_by_override: false,
            declared_paid_outside: None,
            card_conflict: None,
            auto_pay_bank: None,
            disputed: None,
            credited: None,
            customer_funded: None,
            po_period_ends: &[],
            auto_pay_limit: AutoPayLimit::effective(None, None),
            today: crate::calendar::local_date(t(now), chrono_tz::UTC),
            time_zone: chrono_tz::UTC,
            now: t(now),
            rule_effects: None,
        }
    }

    /// A typical setup: controller approves bills from $5,000, the bill waits
    /// until the customer has paid, then a 3-day hold, then auto-pay.
    fn quarry() -> Workflow {
        wf(json!({"steps": [
            {"id": "controller", "type": "approve", "approvers": ["robert"], "min_amount_cents": 500_000},
            {"id": "funded", "type": "wait_for", "signal": "customer_funded", "label": "the customer's payment"},
            {"id": "cooling", "type": "hold", "days": 3},
            {"id": "pay", "type": "pay", "release": "auto"}
        ]}))
    }

    #[test]
    fn small_bill_skips_approval_and_waits_for_funding() {
        let p = evaluate(&quarry(), &facts(10_000, &[], &[], 1));
        assert_eq!(
            p.status,
            Status::WaitingFor {
                step_id: "funded".into(),
                signal: "customer_funded".into()
            }
        );
        assert!(matches!(p.steps[0].state, StepState::Skipped { .. }));
        assert_eq!(p.active_step(), Some("funded"));
    }

    #[test]
    fn hold_counts_from_the_signal_then_pays_automatically() {
        let signals = [Signal {
            key: "customer_funded".into(),
            at: t(5),
        }];
        let held = evaluate(&quarry(), &facts(10_000, &[], &signals, 6));
        assert_eq!(
            held.status,
            Status::Held {
                step_id: "cooling".into(),
                until: t(8)
            }
        );
        let ready = evaluate(&quarry(), &facts(10_000, &[], &signals, 8));
        assert_eq!(ready.status, Status::ReadyToPay);
        // Payable only by an override: it waits for a person instead, and
        // is never ready to pay (no payment worker picks it up).
        let overridden = Facts {
            payable_by_override: true,
            ..facts(10_000, &[], &signals, 8)
        };
        assert_eq!(
            evaluate(&quarry(), &overridden).status,
            Status::AwaitingRelease {
                by: vec![],
                reason: Some(
                    "a PO exception was overridden; someone other than the overrider releases it"
                        .into()
                ),
                rule_cause: None,
            }
        );
        // After a payment that didn't go, a person releases it instead.
        let failed = Facts {
            release_by_person: true,
            ..facts(10_000, &[], &signals, 8)
        };
        assert_eq!(
            evaluate(&quarry(), &failed).status,
            Status::AwaitingRelease {
                by: vec![],
                reason: None,
                rule_cause: None,
            }
        );
        // After a per-bill card release had its room withdrawn because PO
        // funding was lost, both auto and manual pay steps wait for a person
        // with the lost-funding reason.
        let lost = Facts {
            release_by_person: true,
            card_funding_withdrawn: Some(
                "Card room withdrawn: customer funding on PO PO-1 was withdrawn (card declined)"
                    .into(),
            ),
            ..facts(10_000, &[], &signals, 8)
        };
        assert_eq!(
            evaluate(&quarry(), &lost).status,
            Status::AwaitingRelease {
                by: vec![],
                reason: Some(
                    "Card room withdrawn: customer funding on PO PO-1 was withdrawn (card declined)"
                        .into()
                ),
                rule_cause: None,
            }
        );
        assert_eq!(
            evaluate(&Workflow::builtin_default(), &lost).status,
            Status::AwaitingRelease {
                by: vec![],
                reason: Some(
                    "Card room withdrawn: customer funding on PO PO-1 was withdrawn (card declined)"
                        .into()
                ),
                rule_cause: None,
            }
        );
        // The vendor's payee is only at a bank auto-pay may not use: a
        // person releases it, told why (#242).
        let elsewhere = Facts {
            auto_pay_bank: Some("payee only at Airwallex".into()),
            ..facts(10_000, &[], &signals, 8)
        };
        assert_eq!(
            evaluate(&quarry(), &elsewhere).status,
            Status::AwaitingRelease {
                by: vec![],
                reason: Some("payee only at Airwallex".into()),
                rule_cause: None,
            }
        );
    }

    #[test]
    fn large_bill_needs_the_named_approver() {
        let stranger = [approval("controller", "mallory", 1)];
        let p = evaluate(&quarry(), &facts(600_000, &stranger, &[], 2));
        assert_eq!(
            p.status,
            Status::AwaitingApproval {
                step_id: "controller".into(),
                waiting_on: vec!["robert".into()],
                rule_cause: None,
            }
        );
        let ok = [approval("controller", "robert", 1)];
        let p = evaluate(&quarry(), &facts(600_000, &ok, &[], 2));
        assert_eq!(p.active_step(), Some("funded"));
    }

    #[test]
    fn require_all_lists_who_is_left_and_finishes_at_the_last_signature() {
        let w = wf(json!({"steps": [
            {"id": "two", "type": "approve", "approvers": ["ann", "bob"], "require": "all"},
            {"id": "wait", "type": "hold", "days": 2},
            {"id": "pay", "type": "pay"}
        ]}));
        let one = [approval("two", "ann", 1)];
        let p = evaluate(&w, &facts(100, &one, &[], 9));
        assert_eq!(
            p.status,
            Status::AwaitingApproval {
                step_id: "two".into(),
                waiting_on: vec!["bob".into()],
                rule_cause: None,
            }
        );
        let both = [approval("two", "ann", 1), approval("two", "bob", 4)];
        assert_eq!(
            evaluate(&w, &facts(100, &both, &[], 5)).status,
            Status::Held {
                step_id: "wait".into(),
                until: t(6)
            }
        );
        assert_eq!(
            evaluate(&w, &facts(100, &both, &[], 6)).status,
            Status::AwaitingRelease {
                by: vec![],
                reason: None,
                rule_cause: None,
            }
        );
    }

    #[test]
    fn released_bill_is_released() {
        let w = Workflow::builtin_default();
        let mut f = facts(100, &[], &[], 1);
        f.released_at = Some(t(1));
        assert_eq!(evaluate(&w, &f).status, Status::Released { at: t(1) });
    }

    #[test]
    fn validation_catches_shape_errors() {
        let bad = |v: serde_json::Value| {
            serde_json::from_value::<Workflow>(v)
                .unwrap()
                .validate()
                .unwrap_err()
        };
        assert_eq!(bad(json!({"steps": []})), WorkflowError::Empty);
        assert_eq!(
            bad(json!({"steps": [{"id": "a", "type": "hold", "days": 1}]})),
            WorkflowError::PayNotLast
        );
        assert_eq!(
            bad(json!({"steps": [{"id": "p", "type": "pay"}, {"id": "q", "type": "pay"}]})),
            WorkflowError::PayNotLast
        );
        assert_eq!(
            bad(
                json!({"steps": [{"id": "a", "type": "hold", "days": 1}, {"id": "a", "type": "pay"}]})
            ),
            WorkflowError::DuplicateId("a".into())
        );
        assert_eq!(
            bad(
                json!({"steps": [{"id": "x", "type": "approve", "require": "all"}, {"id": "p", "type": "pay"}]})
            ),
            WorkflowError::AllWithoutApprovers("x".into())
        );
        assert_eq!(
            bad(json!({"steps": [{"id": "Bad Id", "type": "pay"}]})),
            WorkflowError::BadId("Bad Id".into())
        );
        assert!(
            serde_json::from_value::<Workflow>(
                json!({"steps": [{"id": "p", "type": "pay", "colour": 1}]})
            )
            .is_err()
        );
    }

    #[test]
    fn describes_and_charts() {
        let w = quarry();
        assert_eq!(w.steps[0].describe(), "Approve: robert (from $5,000.00)");
        assert_eq!(w.steps[1].describe(), "Wait for the customer's payment");
        let m = w.mermaid();
        assert!(m.starts_with("flowchart LR"));
        assert!(m.contains("s3[[\"Pay automatically\"]]"), "{m}");
        assert_eq!(dollars(123_456_789), "$1,234,567.89");
        assert_eq!(dollars(5), "$0.05");
    }

    #[test]
    fn an_automatic_bill_over_the_limit_waits_for_a_person() {
        let w = wf(json!({"steps": [{"id": "pay", "type": "pay", "release": "auto"}]}));
        // At the default limit exactly: pays automatically.
        let at = facts(DEFAULT_AUTO_PAY_LIMIT_CENTS, &[], &[], 0);
        assert_eq!(evaluate(&w, &at).status, Status::ReadyToPay);
        // A cent over: a person releases it, and says why.
        let over = facts(DEFAULT_AUTO_PAY_LIMIT_CENTS + 1, &[], &[], 0);
        assert_eq!(
            evaluate(&w, &over).status,
            Status::AwaitingRelease {
                by: vec![],
                reason: Some("Over the company's $5,000.00 auto-pay limit".into()),
                rule_cause: None,
            }
        );
        // A vendor's own limit overrides the company's, lower or higher.
        let vendor = Facts {
            auto_pay_limit: AutoPayLimit::effective(Some(1_000_000), Some(10_000)),
            ..facts(10_001, &[], &[], 0)
        };
        assert_eq!(
            evaluate(&w, &vendor).status,
            Status::AwaitingRelease {
                by: vec![],
                reason: Some("Over this vendor's $100.00 auto-pay limit".into()),
                rule_cause: None,
            }
        );
        let higher = Facts {
            auto_pay_limit: AutoPayLimit::effective(Some(10_000), Some(2_000_000)),
            ..facts(1_500_000, &[], &[], 0)
        };
        assert_eq!(evaluate(&w, &higher).status, Status::ReadyToPay);
        assert_eq!(
            AutoPayLimit::effective(Some(10_000), None),
            AutoPayLimit {
                cents: 10_000,
                source: LimitSource::Company
            }
        );
        // A zero limit pays nothing automatically.
        let zero = Facts {
            auto_pay_limit: AutoPayLimit::effective(Some(0), None),
            ..facts(1, &[], &[], 0)
        };
        assert!(matches!(
            evaluate(&w, &zero).status,
            Status::AwaitingRelease {
                reason: Some(_),
                ..
            }
        ));
        // Manual steps don't mention the limit.
        let manual = Workflow::builtin_default();
        assert_eq!(
            evaluate(&manual, &over).status,
            Status::AwaitingRelease {
                by: vec![],
                reason: None,
                rule_cause: None,
            }
        );
        assert!(check_auto_pay_limit(-1).is_err());
        assert!(check_auto_pay_limit(MAX_AUTO_PAY_LIMIT_CENTS + 1).is_err());
        assert!(check_auto_pay_limit(0).is_ok());
    }

    #[test]
    fn wait_until_po_period_end_boundaries_days_after_and_multiple_pos() {
        let auto_wf = |days_after: u32| {
            wf(json!({"steps": [
                {"id": "period", "type": "wait_until", "what": "po_period_end", "days_after": days_after},
                {"id": "pay", "type": "pay", "release": "auto"}
            ]}))
        };
        fn at_date(y: i32, m: u32, d: u32) -> DateTime<Utc> {
            NaiveDate::from_ymd_opt(y, m, d)
                .unwrap()
                .and_hms_opt(12, 0, 0)
                .unwrap()
                .and_utc()
        }
        fn make_facts(pos: &[PoPeriodEnd], now: DateTime<Utc>) -> Facts<'_> {
            Facts {
                amount_cents: 10_000,
                currency: "USD".into(),
                payable_cents: 10_000,
                received_at: at_date(2026, 12, 1),
                approvals: &[],
                signals: &[],
                released_at: None,
                release_by_person: false,
                card_funding_withdrawn: None,
                payable_by_override: false,
                declared_paid_outside: None,
                card_conflict: None,
                auto_pay_bank: None,
                disputed: None,
                credited: None,
                customer_funded: None,
                po_period_ends: pos,
                auto_pay_limit: AutoPayLimit::effective(None, None),
                today: crate::calendar::local_date(now, chrono_tz::UTC),
                time_zone: chrono_tz::UTC,
                now,
                rule_effects: None,
            }
        }

        let w0 = auto_wf(0);
        // 1. No allocation -> not matched to a purchase order.
        let p = evaluate(&w0, &make_facts(&[], at_date(2026, 12, 31)));
        assert_eq!(
            p.status,
            Status::WaitingUntil {
                step_id: "period".into(),
                what: "po_period_end".into(),
                until: None,
                days_after: 0,
                reason: "not matched to a purchase order".into(),
                rule_cause: None,
            }
        );

        // 2. PO with no period_end -> names the PO.
        let missing_po = [PoPeriodEnd {
            po_number: "PO-404".into(),
            period_end: None,
        }];
        let p = evaluate(&w0, &make_facts(&missing_po, at_date(2026, 12, 31)));
        assert_eq!(
            p.status,
            Status::WaitingUntil {
                step_id: "period".into(),
                what: "po_period_end".into(),
                until: None,
                days_after: 0,
                reason: "PO PO-404 has no period end".into(),
                rule_cause: None,
            }
        );

        // 3. Single PO ending Dec 27: before (Dec 26), on (Dec 27), after (Dec 28).
        let dec27 = [PoPeriodEnd {
            po_number: "PO-1".into(),
            period_end: NaiveDate::from_ymd_opt(2026, 12, 27),
        }];
        for (y, m, d) in [(2026, 12, 26), (2026, 12, 27)] {
            let p = evaluate(&w0, &make_facts(&dec27, at_date(y, m, d)));
            assert_eq!(
                p.status,
                Status::WaitingUntil {
                    step_id: "period".into(),
                    what: "po_period_end".into(),
                    until: NaiveDate::from_ymd_opt(2026, 12, 28),
                    days_after: 0,
                    reason: "waiting until 2026-12-28, after the period ends".into(),
                    rule_cause: None,
                }
            );
        }
        let ready = evaluate(&w0, &make_facts(&dec27, at_date(2026, 12, 28)));
        assert_eq!(ready.status, Status::ReadyToPay);
        assert!(matches!(ready.steps[0].state, StepState::Done { .. }));

        // A following hold measures elapsed time from local midnight.
        let with_hold = wf(json!({"steps": [
            {"id":"period","type":"wait_until","what":"po_period_end"},
            {"id":"hold","type":"hold","days":1},
            {"id":"pay","type":"pay","release":"auto"}
        ]}));
        let now = "2026-12-29T02:00:00Z".parse().unwrap();
        let time_zone = chrono_tz::America::Los_Angeles;
        let facts = Facts {
            time_zone,
            today: crate::calendar::local_date(now, time_zone),
            ..make_facts(&dec27, now)
        };
        assert_eq!(
            evaluate(&with_hold, &facts).status,
            Status::Held {
                step_id: "hold".into(),
                until: "2026-12-29T08:00:00Z".parse().unwrap()
            }
        );

        // 4. days_after = 5 on Dec 27 -> target Jan 1 -> still waiting on Jan 1, ready Jan 2.
        let w5 = auto_wf(5);
        let p = evaluate(&w5, &make_facts(&dec27, at_date(2027, 1, 1)));
        assert_eq!(
            p.status,
            Status::WaitingUntil {
                step_id: "period".into(),
                what: "po_period_end".into(),
                until: NaiveDate::from_ymd_opt(2027, 1, 2),
                days_after: 5,
                reason: "waiting until 2027-01-02 (5 days after the period ends)".into(),
                rule_cause: None,
            }
        );
        assert_eq!(
            evaluate(&w5, &make_facts(&dec27, at_date(2027, 1, 2))).status,
            Status::ReadyToPay
        );

        // 5. Several POs with different ends: the latest governs; if any has no period_end, wait and name it.
        let two_pos = [
            PoPeriodEnd {
                po_number: "PO-EARLY".into(),
                period_end: NaiveDate::from_ymd_opt(2026, 12, 15),
            },
            PoPeriodEnd {
                po_number: "PO-LATE".into(),
                period_end: NaiveDate::from_ymd_opt(2026, 12, 31),
            },
        ];
        assert!(matches!(
            evaluate(&w0, &make_facts(&two_pos, at_date(2026, 12, 31))).status,
            Status::WaitingUntil {
                until: Some(d),
                ..
            } if d == NaiveDate::from_ymd_opt(2027, 1, 1).unwrap()
        ));
        assert_eq!(
            evaluate(&w0, &make_facts(&two_pos, at_date(2027, 1, 1))).status,
            Status::ReadyToPay
        );

        let mixed = [
            PoPeriodEnd {
                po_number: "PO-HAS-END".into(),
                period_end: NaiveDate::from_ymd_opt(2026, 12, 10),
            },
            PoPeriodEnd {
                po_number: "PO-OPEN".into(),
                period_end: None,
            },
        ];
        assert_eq!(
            evaluate(&w0, &make_facts(&mixed, at_date(2027, 1, 10))).status,
            Status::WaitingUntil {
                step_id: "period".into(),
                what: "po_period_end".into(),
                until: None,
                days_after: 0,
                reason: "PO PO-OPEN has no period end".into(),
                rule_cause: None,
            }
        );

        // 6. Describe & mermaid.
        assert_eq!(
            w0.steps[0].describe(),
            "Wait until the purchase order's period has ended"
        );
        assert_eq!(
            auto_wf(1).steps[0].describe(),
            "Wait until the purchase order's period has ended and 1 more day"
        );
        assert_eq!(
            w5.steps[0].describe(),
            "Wait until the purchase order's period has ended and 5 more days"
        );
        assert!(w0.mermaid().contains("s0{{\"Wait until"));
    }

    #[test]
    fn wait_until_validation_rules() {
        let bad = |v: serde_json::Value| {
            serde_json::from_value::<Workflow>(v)
                .unwrap()
                .validate()
                .unwrap_err()
        };
        assert_eq!(
            bad(json!({"steps": [
                {"id": "w", "type": "wait_until", "what": "due_date"},
                {"id": "pay", "type": "pay"}
            ]})),
            WorkflowError::BadWaitUntil("w".into())
        );
        assert_eq!(
            bad(json!({"steps": [
                {"id": "w", "type": "wait_until", "what": "po_period_end", "days_after": 61},
                {"id": "pay", "type": "pay"}
            ]})),
            WorkflowError::BadWaitUntilDays("w".into())
        );
        assert_eq!(
            bad(json!({"steps": [
                {"id": "pay", "type": "pay"},
                {"id": "w", "type": "wait_until", "what": "po_period_end"}
            ]})),
            WorkflowError::PayNotLast
        );
        // 0 and 60 are valid; omitting days_after defaults to 0.
        for days in [0, 60] {
            wf(json!({"steps": [
                {"id": "w", "type": "wait_until", "what": "po_period_end", "days_after": days},
                {"id": "pay", "type": "pay"}
            ]}));
        }
        let omitted = wf(json!({"steps": [
            {"id": "w", "type": "wait_until", "what": "po_period_end"},
            {"id": "pay", "type": "pay"}
        ]}));
        assert_eq!(
            omitted.steps[0].kind,
            StepKind::WaitUntil {
                what: "po_period_end".into(),
                days_after: 0
            }
        );
    }
}
