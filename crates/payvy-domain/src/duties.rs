//! Separation of duties: who may give the approval a bill is waiting for.
//!
//! Two rules, on top of a step's own list of approvers:
//!
//! - **One approval per person per bill, always.** A workflow with two
//!   approval steps asks for two pairs of eyes; one person filling both
//!   would quietly make it a one-person workflow. So a person who approved
//!   any step of a bill can't approve another, and a person can't approve a
//!   step if that would leave a later step with nobody allowed to approve it.
//!   [`Workflow::validate`](crate::workflow::Workflow::validate) refuses a
//!   workflow whose named approvers can't fill every step with a different
//!   person, so no bill starts down a path it can't finish.
//! - **The submitter doesn't approve**, when the organization turns it on
//!   ([`Rules::submitter_cannot_approve`]): whoever entered the bill or
//!   uploaded its document can't approve it. Agents aren't people, so a bill
//!   an agent entered from an emailed invoice is unaffected.
//!
//! People are compared by actor name, the identity the audit trail records.
//! Approvals already given before these rules existed still count; the rules
//! decide only who may approve next.

use std::collections::{HashMap, HashSet};

use serde::Serialize;

use crate::Cents;
use crate::workflow::{Approval, Require, Status, StepKind, Workflow};
use crate::workflow_rules::{RuleApproval, RuleApprovalKind};

/// The organization's approval rules. Default: everything off.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct Rules {
    pub submitter_cannot_approve: bool,
}

/// What is known about one bill waiting for approval.
#[derive(Debug, Clone)]
pub struct Context<'a> {
    pub workflow: &'a Workflow,
    pub status: &'a Status,
    pub amount_cents: Cents,
    /// Bill currency; USD `min_amount_cents` thresholds apply only to USD.
    pub currency: &'a str,
    pub approvals: &'a [Approval],
    /// Who entered the bill (`bill.create`).
    pub entered_by: &'a str,
    /// Who uploaded the documents filed with it.
    pub uploaded_by: &'a [String],
    /// Everyone who signs in, for steps any person may approve.
    pub people: &'a [String],
    pub rules: Rules,
    /// Rule-added approvals active on this bill (empty when unpinned or none triggered).
    pub rule_approvals: &'a [RuleApproval],
}

/// Why someone can't approve the step a bill is on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "code", rename_all = "snake_case")]
pub enum Refusal {
    NotAPerson,
    MissingRole,
    NotAnApprover { approvers: Vec<String> },
    AlreadyApprovedStep,
    AlreadyApprovedBill { step_id: String },
    Entered,
    Uploaded,
    LastApprover { later_step_id: String },
}

/// Whether one actor can approve the step a bill is on, and who else can.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Turn {
    pub step_id: String,
    pub can_approve: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refusal: Option<Refusal>,
    /// A sentence for people when `can_approve` is false: why, and who else.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// Who else may approve this step now. For a step open to any person,
    /// the people who sign in, less those the rules leave out.
    pub others: Vec<String>,
    /// The step is open to any person, not a named list.
    pub anyone: bool,
}

/// One approval a workflow needs, and who could give it.
pub(crate) struct Slot<'a> {
    pub(crate) step_id: &'a str,
    pub(crate) candidates: Vec<&'a str>,
}

/// The slots an approve step adds: one for "any of", one per person for
/// "all of", none when any person may approve (there is always someone).
pub(crate) fn slots_of<'a>(
    step_id: &'a str,
    approvers: &'a [String],
    require: Require,
) -> Vec<Slot<'a>> {
    if approvers.is_empty() {
        return vec![];
    }
    match require {
        Require::Any => vec![Slot {
            step_id,
            candidates: approvers.iter().map(String::as_str).collect(),
        }],
        Require::All => approvers
            .iter()
            .map(|a| Slot {
                step_id,
                candidates: vec![a.as_str()],
            })
            .collect(),
    }
}

/// Gives each slot a different person, in order, leaving out `excluded`.
/// The step of the first slot that can't have one, if any.
pub(crate) fn first_unfilled<'a>(slots: &[Slot<'a>], excluded: &HashSet<&str>) -> Option<&'a str> {
    fn assign<'a>(
        i: usize,
        slots: &[Slot<'a>],
        excluded: &HashSet<&str>,
        owner: &mut HashMap<&'a str, usize>,
        seen: &mut HashSet<&'a str>,
    ) -> bool {
        for &p in &slots[i].candidates {
            if excluded.contains(p) || !seen.insert(p) {
                continue;
            }
            let free = match owner.get(p) {
                None => true,
                Some(&j) => assign(j, slots, excluded, owner, seen),
            };
            if free {
                owner.insert(p, i);
                return true;
            }
        }
        false
    }
    let mut owner = HashMap::new();
    for i in 0..slots.len() {
        if !assign(i, slots, excluded, &mut owner, &mut HashSet::new()) {
            return Some(slots[i].step_id);
        }
    }
    None
}

/// For [`Workflow::validate`]: the first approve step whose named approvers
/// can't be a different person from those the steps before it need.
pub(crate) fn needs_a_person_twice(workflow: &Workflow) -> Option<String> {
    let slots: Vec<Slot> = workflow
        .steps
        .iter()
        .flat_map(|s| match &s.kind {
            StepKind::Approve {
                approvers, require, ..
            } => slots_of(&s.id, approvers, *require),
            _ => vec![],
        })
        .collect();
    first_unfilled(&slots, &HashSet::new()).map(str::to_owned)
}

/// Whether `who` may approve the step the bill is on now. None unless the
/// bill is waiting for approval.
pub fn turn(cx: &Context, who: &str, is_person: bool) -> Option<Turn> {
    let Status::AwaitingApproval {
        step_id,
        waiting_on,
        ..
    } = cx.status
    else {
        return None;
    };

    // Left out for everyone: people who already approved this bill on another
    // step, and, with the rule on, whoever entered it or uploaded its document.
    let mut excluded: HashSet<&str> = cx
        .approvals
        .iter()
        .filter(|a| &a.step_id != step_id)
        .map(|a| a.actor.as_str())
        .collect();
    if cx.rules.submitter_cannot_approve {
        excluded.insert(cx.entered_by);
        excluded.extend(cx.uploaded_by.iter().map(String::as_str));
    }

    // Check workflow steps first, then rule-added approval steps.
    if let Some(index) = cx.workflow.steps.iter().position(|s| &s.id == step_id) {
        let StepKind::Approve {
            approvers, require, ..
        } = &cx.workflow.steps[index].kind
        else {
            return None;
        };
        let anyone = approvers.is_empty();
        let pool: Vec<&str> = match (anyone, require) {
            (true, _) => cx.people.iter().map(String::as_str).collect(),
            (false, Require::Any) => approvers.iter().map(String::as_str).collect(),
            (false, Require::All) => waiting_on.iter().map(String::as_str).collect(),
        };
        let others: Vec<String> = pool
            .into_iter()
            .filter(|p| *p != who && !excluded.contains(p))
            .map(str::to_owned)
            .collect();

        let refusal = refusal(cx, who, is_person, index, &excluded);
        let message = refusal
            .as_ref()
            .map(|r| format!("{}. {}", reason(r, step_id), who_else(&others, anyone)));
        return Some(Turn {
            step_id: step_id.clone(),
            can_approve: refusal.is_none(),
            refusal,
            message,
            others,
            anyone,
        });
    }

    let rule_idx = cx
        .rule_approvals
        .iter()
        .position(|ra| &ra.step_id == step_id)?;
    let ra = &cx.rule_approvals[rule_idx];
    let already_on_step: HashSet<&str> = cx
        .approvals
        .iter()
        .filter(|a| &a.step_id == step_id)
        .map(|a| a.actor.as_str())
        .collect();
    let (approvers_owned, anyone): (Vec<String>, bool) = match &ra.kind {
        RuleApprovalKind::Person { actor } => (vec![actor.clone()], false),
        RuleApprovalKind::Role { .. } => {
            if ra.role_actors.is_empty() {
                (Vec::new(), true)
            } else {
                (ra.role_actors.clone(), false)
            }
        }
    };
    let pool: Vec<&str> = if anyone {
        cx.people.iter().map(String::as_str).collect()
    } else {
        approvers_owned.iter().map(String::as_str).collect()
    };
    let others: Vec<String> = pool
        .into_iter()
        .filter(|p| *p != who && !excluded.contains(p) && !already_on_step.contains(p))
        .map(str::to_owned)
        .collect();
    let refusal = rule_refusal(cx, who, is_person, rule_idx, &approvers_owned, &excluded);
    let message = refusal
        .as_ref()
        .map(|r| format!("{}. {}", reason(r, step_id), who_else(&others, anyone)));
    Some(Turn {
        step_id: step_id.clone(),
        can_approve: refusal.is_none(),
        refusal,
        message,
        others,
        anyone,
    })
}

fn rule_approval_slots<'a>(ra: &'a RuleApproval) -> Vec<Slot<'a>> {
    match &ra.kind {
        RuleApprovalKind::Person { actor } => vec![Slot {
            step_id: &ra.step_id,
            candidates: vec![actor.as_str()],
        }],
        RuleApprovalKind::Role { count, .. } => {
            if ra.role_actors.is_empty() {
                Vec::new()
            } else {
                let cands: Vec<&str> = ra.role_actors.iter().map(String::as_str).collect();
                (0..(*count).max(1))
                    .map(|_| Slot {
                        step_id: &ra.step_id,
                        candidates: cands.clone(),
                    })
                    .collect()
            }
        }
    }
}

fn rule_refusal(
    cx: &Context,
    who: &str,
    is_person: bool,
    rule_idx: usize,
    approvers: &[String],
    excluded: &HashSet<&str>,
) -> Option<Refusal> {
    let ra = &cx.rule_approvals[rule_idx];
    if !is_person {
        return Some(Refusal::NotAPerson);
    }
    if !approvers.is_empty() && !approvers.iter().any(|a| a == who) {
        return Some(Refusal::NotAnApprover {
            approvers: approvers.to_vec(),
        });
    }
    if let Some(a) = cx.approvals.iter().find(|a| a.actor == who) {
        return Some(if a.step_id == ra.step_id {
            Refusal::AlreadyApprovedStep
        } else {
            Refusal::AlreadyApprovedBill {
                step_id: a.step_id.clone(),
            }
        });
    }
    if cx.rules.submitter_cannot_approve {
        if cx.entered_by == who {
            return Some(Refusal::Entered);
        }
        if cx.uploaded_by.iter().any(|u| u == who) {
            return Some(Refusal::Uploaded);
        }
    }
    // Look ahead to later rule approvals so one person doesn't burn the only
    // slot for a later named rule approval.
    let mut slots = Vec::new();
    for later in &cx.rule_approvals[rule_idx + 1..] {
        slots.extend(rule_approval_slots(later));
    }
    if first_unfilled(&slots, excluded).is_some() {
        return None;
    }
    let mut without_me = excluded.clone();
    without_me.insert(who);
    first_unfilled(&slots, &without_me).map(|s| Refusal::LastApprover {
        later_step_id: s.to_owned(),
    })
}

fn refusal(
    cx: &Context,
    who: &str,
    is_person: bool,
    index: usize,
    excluded: &HashSet<&str>,
) -> Option<Refusal> {
    let step = &cx.workflow.steps[index];
    let StepKind::Approve { approvers, .. } = &step.kind else {
        return None;
    };
    if !is_person {
        return Some(Refusal::NotAPerson);
    }
    if !approvers.is_empty() && !approvers.iter().any(|a| a == who) {
        return Some(Refusal::NotAnApprover {
            approvers: approvers.clone(),
        });
    }
    if let Some(a) = cx.approvals.iter().find(|a| a.actor == who) {
        return Some(if a.step_id == step.id {
            Refusal::AlreadyApprovedStep
        } else {
            Refusal::AlreadyApprovedBill {
                step_id: a.step_id.clone(),
            }
        });
    }
    if cx.rules.submitter_cannot_approve {
        if cx.entered_by == who {
            return Some(Refusal::Entered);
        }
        if cx.uploaded_by.iter().any(|u| u == who) {
            return Some(Refusal::Uploaded);
        }
    }

    // Would approving here leave a later step without anyone? Only refuse
    // when it is this approval that does it: if the bill was going to get
    // stuck anyway, that step says so when the bill reaches it.
    let mut slots = Vec::new();
    if let (
        Status::AwaitingApproval { waiting_on, .. },
        StepKind::Approve {
            require: Require::All,
            ..
        },
    ) = (cx.status, &step.kind)
    {
        // The rest of this step's signatures are still needed.
        slots.extend(waiting_on.iter().filter(|w| *w != who).map(|w| Slot {
            step_id: &step.id,
            candidates: vec![w.as_str()],
        }));
    }
    for later in &cx.workflow.steps[index + 1..] {
        if let StepKind::Approve {
            approvers,
            require,
            min_amount_cents,
        } = &later.kind
            && (cx.currency != crate::currency::USD
                || min_amount_cents.is_none_or(|m| cx.amount_cents >= m))
        {
            slots.extend(slots_of(&later.id, approvers, *require));
        }
    }
    for ra in cx.rule_approvals {
        slots.extend(rule_approval_slots(ra));
    }
    if first_unfilled(&slots, excluded).is_some() {
        return None;
    }
    let mut without_me = excluded.clone();
    without_me.insert(who);
    first_unfilled(&slots, &without_me).map(|s| Refusal::LastApprover {
        later_step_id: s.to_owned(),
    })
}

fn reason(r: &Refusal, step_id: &str) -> String {
    match r {
        Refusal::MissingRole => "You need the Approver role".into(),
        Refusal::NotAPerson => "only a person can approve a bill".into(),
        Refusal::NotAnApprover { approvers } => format!(
            "you aren't an approver on step {step_id}; it needs {}",
            approvers.join(" or ")
        ),
        Refusal::AlreadyApprovedStep => format!("you already approved step {step_id}"),
        Refusal::AlreadyApprovedBill { step_id: earlier } => format!(
            "you already approved this bill at step {earlier}, and one person gives a bill one approval"
        ),
        Refusal::Entered => "you entered this bill, and this company has someone other than \
             whoever entered or uploaded a bill approve it"
            .into(),
        Refusal::Uploaded => "you uploaded this bill's document, and this company has someone \
             other than whoever entered or uploaded a bill approve it"
            .into(),
        Refusal::LastApprover { later_step_id } => format!(
            "step {later_step_id} needs you later, and one person gives a bill one approval, \
             so someone else approves step {step_id}"
        ),
    }
}

fn who_else(others: &[String], anyone: bool) -> String {
    match (others, anyone) {
        ([], true) => "Any other person can approve it.".into(),
        (o, true) => format!("Any other person can approve it, such as {}.", list(o)),
        ([], false) => "Nobody else can approve this step, so the bill can't go further: \
             reject it, or change the workflow and enter it again."
            .into(),
        (o, false) => format!("It's waiting on {}.", list(o)),
    }
}

/// "a", "a or b", "a, b or c".
fn list(names: &[String]) -> String {
    match names {
        [] => String::new(),
        [one] => one.clone(),
        [init @ .., last] => format!("{} or {last}", init.join(", ")),
    }
}

/// Purchase-order exceptions, always on (PO Matching Spec, Q2): whoever
/// prepared a bill — entered it or uploaded its document — can't permit its
/// PO exception (`po.override`). The refusal, for people, if `who` did.
pub fn override_refusal(
    entered_by: &str,
    uploaded_by: &[String],
    who: &str,
) -> Option<&'static str> {
    (entered_by == who || uploaded_by.iter().any(|u| u == who)).then_some(
        "You prepared this bill (entered it or uploaded its document), so someone else must permit its PO exception.",
    )
}

/// Purchase-order exceptions, always on: whoever permitted the exception a
/// bill is payable only because of can't release it. `overridden_by` is
/// the author of the override that currently makes the bill payable, if any.
pub fn release_refusal(overridden_by: Option<&str>, who: &str) -> Option<&'static str> {
    (overridden_by == Some(who))
        .then_some("You permitted this bill's PO exception, so someone else must release it.")
}

/// Whoever opened a bill's dispute can't be the one who releases it:
/// the same separation as for an override.
pub fn dispute_release_refusal(opened_by: Option<&str>, who: &str) -> Option<&'static str> {
    (opened_by == Some(who))
        .then_some("You opened this bill's dispute, so someone else must release it.")
}

/// Why a caller cannot accept a payee proposal right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PayeeAcceptRefusal {
    NotAPerson,
    MissingRole,
    ProposedByCaller,
}

impl PayeeAcceptRefusal {
    /// Plain error message when `vendor.accept_payee` is refused.
    pub fn refusal_message(self) -> &'static str {
        match self {
            Self::NotAPerson => "Only a person can accept a payee.",
            Self::MissingRole => "You need the Payment releaser or Admin role to accept a payee.",
            Self::ProposedByCaller => "You proposed this payee; someone else accepts it.",
        }
    }

    /// Plain status text returned on reads when `can_accept` is false.
    pub fn read_message(self) -> &'static str {
        match self {
            Self::NotAPerson => "Only a person can accept a payee.",
            Self::MissingRole => "You need the Payment releaser or Admin role to accept a payee.",
            Self::ProposedByCaller => {
                "Waiting for someone else to accept. You proposed this payee."
            }
        }
    }
}

/// Result of checking whether a caller may accept a payee proposal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PayeeAccept {
    pub can_accept: bool,
    pub sole_approver: bool,
    pub refusal: Option<PayeeAcceptRefusal>,
}

/// Two-person rule for accepting payees, always on: whoever a payee proposal
/// came from (`origin`) cannot accept it when another sign-in person in the
/// company currently holds the permission to accept (`other_accepters_exist`).
/// When nobody else can, the origin may accept as `sole_approver`.
///
/// Agents never accept. A proposal from an agent can be accepted by any person
/// with the permission (`caller != origin`, so `sole_approver` is false).
pub fn payee_accept(
    origin: &str,
    caller: &str,
    is_person: bool,
    has_permission: bool,
    other_accepters_exist: bool,
) -> PayeeAccept {
    if !is_person {
        return PayeeAccept {
            can_accept: false,
            sole_approver: false,
            refusal: Some(PayeeAcceptRefusal::NotAPerson),
        };
    }
    if !has_permission {
        return PayeeAccept {
            can_accept: false,
            sole_approver: false,
            refusal: Some(PayeeAcceptRefusal::MissingRole),
        };
    }
    if caller == origin {
        if other_accepters_exist {
            return PayeeAccept {
                can_accept: false,
                sole_approver: false,
                refusal: Some(PayeeAcceptRefusal::ProposedByCaller),
            };
        }
        return PayeeAccept {
            can_accept: true,
            sole_approver: true,
            refusal: None,
        };
    }
    PayeeAccept {
        can_accept: true,
        sole_approver: false,
        refusal: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workflow::{Facts, evaluate};
    use chrono::{DateTime, Utc};
    use serde_json::json;

    fn wf(steps: serde_json::Value) -> Workflow {
        serde_json::from_value(json!({ "steps": steps })).unwrap()
    }

    fn at() -> DateTime<Utc> {
        DateTime::from_timestamp(1_800_000_000, 0).unwrap()
    }

    fn approval(step: &str, who: &str) -> Approval {
        Approval {
            step_id: step.into(),
            actor: who.into(),
            at: at(),
        }
    }

    struct Bill {
        workflow: Workflow,
        approvals: Vec<Approval>,
        entered_by: String,
        uploaded_by: Vec<String>,
        people: Vec<String>,
        rules: Rules,
        amount: Cents,
    }

    impl Bill {
        fn new(workflow: Workflow) -> Self {
            Self {
                workflow,
                approvals: vec![],
                entered_by: "claude-ap".into(),
                uploaded_by: vec![],
                people: vec!["ann".into(), "bob".into(), "cy".into()],
                rules: Rules::default(),
                amount: 100_000,
            }
        }

        fn turn(&self, who: &str) -> Option<Turn> {
            let status = evaluate(
                &self.workflow,
                &Facts {
                    amount_cents: self.amount,
                    currency: "USD".into(),
                    received_at: at(),
                    approvals: &self.approvals,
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
                    payable_cents: self.amount,
                    customer_funded: None,
                    po_period_ends: &[],
                    today: crate::calendar::local_date(at(), chrono_tz::UTC),
                    time_zone: chrono_tz::UTC,
                    now: at(),
                    auto_pay_limit: crate::workflow::AutoPayLimit::effective(None, None),
                    rule_effects: None,
                },
            )
            .status;
            turn(
                &Context {
                    workflow: &self.workflow,
                    status: &status,
                    amount_cents: self.amount,
                    currency: "USD",
                    approvals: &self.approvals,
                    entered_by: &self.entered_by,
                    uploaded_by: &self.uploaded_by,
                    people: &self.people,
                    rules: self.rules,
                    rule_approvals: &[],
                },
                who,
                true,
            )
        }
    }

    fn two_steps() -> Workflow {
        wf(json!([
            {"id": "first", "type": "approve"},
            {"id": "second", "type": "approve"},
            {"id": "pay", "type": "pay"}
        ]))
    }

    #[test]
    fn an_agents_bill_can_be_approved_by_anyone_even_with_the_rule_on() {
        let mut b = Bill::new(two_steps());
        b.rules.submitter_cannot_approve = true;
        let t = b.turn("ann").unwrap();
        assert!(t.can_approve, "{t:?}");
        assert_eq!(t.others, ["bob", "cy"]);
        assert!(t.anyone);
    }

    #[test]
    fn whoever_entered_or_uploaded_it_cant_approve_when_the_rule_is_on() {
        let mut b = Bill::new(two_steps());
        b.entered_by = "ann".into();
        b.uploaded_by = vec!["bob".into()];
        assert!(b.turn("ann").unwrap().can_approve, "off by default");

        b.rules.submitter_cannot_approve = true;
        let t = b.turn("ann").unwrap();
        assert_eq!(t.refusal, Some(Refusal::Entered));
        assert_eq!(t.others, ["cy"]);
        assert!(
            t.message.as_deref().unwrap().ends_with("such as cy."),
            "{t:?}"
        );
        assert_eq!(b.turn("bob").unwrap().refusal, Some(Refusal::Uploaded));
        assert!(b.turn("cy").unwrap().can_approve);
    }

    #[test]
    fn one_person_gives_one_approval_per_bill() {
        let mut b = Bill::new(two_steps());
        b.approvals.push(approval("first", "ann"));
        let t = b.turn("ann").unwrap();
        assert_eq!(t.step_id, "second");
        assert_eq!(
            t.refusal,
            Some(Refusal::AlreadyApprovedBill {
                step_id: "first".into()
            })
        );
        assert_eq!(t.others, ["bob", "cy"]);
        assert!(b.turn("bob").unwrap().can_approve);
    }

    #[test]
    fn all_of_step_lists_who_is_left() {
        let mut b = Bill::new(wf(json!([
            {"id": "both", "type": "approve", "approvers": ["ann", "bob"], "require": "all"},
            {"id": "pay", "type": "pay"}
        ])));
        b.approvals.push(approval("both", "ann"));
        assert_eq!(
            b.turn("ann").unwrap().refusal,
            Some(Refusal::AlreadyApprovedStep)
        );
        assert!(b.turn("bob").unwrap().can_approve);
    }

    #[test]
    fn named_step_with_nobody_left_says_so() {
        let mut b = Bill::new(wf(json!([
            {"id": "ok", "type": "approve", "approvers": ["ann"]},
            {"id": "pay", "type": "pay"}
        ])));
        b.entered_by = "ann".into();
        b.rules.submitter_cannot_approve = true;
        let t = b.turn("ann").unwrap();
        assert!(t.others.is_empty());
        assert!(
            t.message
                .unwrap()
                .contains("Nobody else can approve this step")
        );
        let t = b.turn("bob").unwrap();
        assert!(matches!(t.refusal, Some(Refusal::NotAnApprover { .. })));
    }

    #[test]
    fn approving_an_open_step_doesnt_use_up_someone_a_later_step_needs() {
        let mut b = Bill::new(wf(json!([
            {"id": "anyone", "type": "approve"},
            {"id": "controller", "type": "approve", "approvers": ["ann"], "min_amount_cents": 50_000},
            {"id": "pay", "type": "pay"}
        ])));
        let t = b.turn("ann").unwrap();
        assert_eq!(
            t.refusal,
            Some(Refusal::LastApprover {
                later_step_id: "controller".into()
            })
        );
        assert_eq!(t.others, ["bob", "cy"]);
        assert!(b.turn("bob").unwrap().can_approve);
        // Under the controller's threshold that step is skipped: ann may.
        b.amount = 10_000;
        assert!(b.turn("ann").unwrap().can_approve);
    }

    #[test]
    fn a_later_step_stuck_anyway_doesnt_block_someone_else() {
        // ann entered it and is the only controller: the bill will stop
        // there whoever approves first, and that step will say so.
        let mut b = Bill::new(wf(json!([
            {"id": "anyone", "type": "approve"},
            {"id": "controller", "type": "approve", "approvers": ["ann"]},
            {"id": "pay", "type": "pay"}
        ])));
        b.entered_by = "ann".into();
        b.rules.submitter_cannot_approve = true;
        assert!(b.turn("bob").unwrap().can_approve);
    }

    #[test]
    fn agents_cant_approve() {
        let b = Bill::new(two_steps());
        let status = Status::AwaitingApproval {
            step_id: "first".into(),
            waiting_on: vec![],
            rule_cause: None,
        };
        let t = turn(
            &Context {
                workflow: &b.workflow,
                status: &status,
                amount_cents: 1,
                currency: "USD",
                approvals: &[],
                entered_by: "claude-ap",
                uploaded_by: &[],
                people: &b.people,
                rules: Rules::default(),
                rule_approvals: &[],
            },
            "claude-ap",
            false,
        )
        .unwrap();
        assert_eq!(t.refusal, Some(Refusal::NotAPerson));
        assert_eq!(t.others, ["ann", "bob", "cy"]);
    }

    #[test]
    fn workflows_must_be_fillable_by_different_people() {
        let ok = wf(json!([
            {"id": "a", "type": "approve", "approvers": ["ann", "bob"]},
            {"id": "b", "type": "approve", "approvers": ["ann"]},
            {"id": "c", "type": "approve"},
            {"id": "pay", "type": "pay"}
        ]));
        assert_eq!(needs_a_person_twice(&ok), None);
        let twice = wf(json!([
            {"id": "a", "type": "approve", "approvers": ["ann"]},
            {"id": "b", "type": "approve", "approvers": ["ann", "bob"], "require": "all"},
            {"id": "pay", "type": "pay"}
        ]));
        assert_eq!(needs_a_person_twice(&twice), Some("b".into()));
    }

    #[test]
    fn lists_read_like_english() {
        let l = |v: &[&str]| list(&v.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        assert_eq!(l(&["a"]), "a");
        assert_eq!(l(&["a", "b"]), "a or b");
        assert_eq!(l(&["a", "b", "c"]), "a, b or c");
    }

    #[test]
    fn the_preparer_cannot_override_and_the_overrider_cannot_release() {
        let up = vec!["uma".to_owned()];
        assert!(override_refusal("ed", &up, "ed").is_some());
        assert!(override_refusal("ed", &up, "uma").is_some());
        assert!(override_refusal("ed", &up, "olga").is_none());
        assert!(release_refusal(Some("olga"), "olga").is_some());
        assert!(release_refusal(Some("olga"), "rita").is_none());
        assert!(release_refusal(None, "olga").is_none());
    }

    #[test]
    fn payee_origin_cannot_accept_when_someone_else_can() {
        let refused = payee_accept("ann", "ann", true, true, true);
        assert!(!refused.can_accept);
        assert!(!refused.sole_approver);
        assert_eq!(refused.refusal, Some(PayeeAcceptRefusal::ProposedByCaller));

        // Another person with permission can accept, not as sole approver.
        let other = payee_accept("ann", "bob", true, true, true);
        assert!(other.can_accept);
        assert!(!other.sole_approver);
        assert_eq!(other.refusal, None);

        // When nobody else can accept, the origin accepts as sole approver.
        let sole = payee_accept("ann", "ann", true, true, false);
        assert!(sole.can_accept);
        assert!(sole.sole_approver);
        assert_eq!(sole.refusal, None);

        // A proposal from an agent can be accepted by any permitted person.
        let from_agent = payee_accept("claude-ap", "ann", true, true, false);
        assert!(from_agent.can_accept);
        assert!(!from_agent.sole_approver);
        assert_eq!(from_agent.refusal, None);

        // Agents never accept, even if another person proposed or nobody else exists.
        let agent_caller = payee_accept("ann", "claude-ap", false, false, false);
        assert!(!agent_caller.can_accept);
        assert!(!agent_caller.sole_approver);
        assert_eq!(agent_caller.refusal, Some(PayeeAcceptRefusal::NotAPerson));

        // A person without the required role cannot accept.
        let clerk = payee_accept("ann", "carol", true, false, true);
        assert!(!clerk.can_accept);
        assert!(!clerk.sole_approver);
        assert_eq!(clerk.refusal, Some(PayeeAcceptRefusal::MissingRole));
    }
}
