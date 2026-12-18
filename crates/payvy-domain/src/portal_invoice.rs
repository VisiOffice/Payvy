//! What a vendor may see of an invoice.
//!
//! Where a bill stands is still `workflow::evaluate`. This module maps that
//! derived status onto a fixed public vocabulary and drops every payload:
//! approver names, step ids, hold reasons, and the rest never enter the
//! value this returns. "Received" and "Duplicate" are not workflow statuses;
//! they describe an invoice the company has not turned into a bill yet.
//!
//! The priority, first match wins:
//!
//! 1. No bill yet: Duplicate when it matches an earlier non-void bill of
//!    this vendor, otherwise Received.
//! 2. Rejected or void: Not payable. Neither reason is shown: what a
//!    person writes on `bill.reject`, `bill.void` or a dispute's `reason`
//!    is internal. The vendor sees a dispute's amount and, when a person
//!    wrote one, its `vendor_note`.
//! 3. Paid, or a payment the bank has sent, and a dispute left it short:
//!    Partly paid.
//! 4. Paid, or a payment the bank has sent (a posted card charge counts as
//!    sent): Paid.
//! 5. An open dispute, or a question the company asked: Needs your attention.
//!    This beats in review, approved, and a payment that is only submitted.
//! 6. A payment submitted and not yet sent: Scheduled. Released, but not
//!    yet submitted, stays Approved.
//! 7. Awaiting release, ready to pay, released with nothing submitted, or
//!    no stage at all: Approved.
//! 8. Awaiting approval, held, waiting for something, or waiting until a
//!    date: In review. That includes purchase-order matching and holds.
//!    The step and its reason are not part of the result.
//!
//! A question is an open message to the vendor: the latest `bill_messages`
//! row on the bill has direction `to_vendor`. Callers set `question` from
//! that. A vendor's reply makes the latest row `from_vendor` and clears it.
//! An open dispute still reads as "Needs your attention" on its own.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::bills::{self, State};
use crate::workflow;

/// The vendor-facing status. Serialized in snake case for the portal and
/// for the company's "visible to vendor" line, which uses the same words.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PublicStatus {
    Received,
    InReview,
    Approved,
    Scheduled,
    Paid,
    PartlyPaid,
    NeedsAttention,
    NotPayable,
    Duplicate,
}

impl PublicStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            PublicStatus::Received => "received",
            PublicStatus::InReview => "in_review",
            PublicStatus::Approved => "approved",
            PublicStatus::Scheduled => "scheduled",
            PublicStatus::Paid => "paid",
            PublicStatus::PartlyPaid => "partly_paid",
            PublicStatus::NeedsAttention => "needs_attention",
            PublicStatus::NotPayable => "not_payable",
            PublicStatus::Duplicate => "duplicate",
        }
    }

    /// The words the portal and the company bill page show. One list, so
    /// the two screens cannot drift.
    pub fn label(self) -> &'static str {
        match self {
            PublicStatus::Received => "Received",
            PublicStatus::InReview => "In review",
            PublicStatus::Approved => "Approved",
            PublicStatus::Scheduled => "Scheduled",
            PublicStatus::Paid => "Paid",
            PublicStatus::PartlyPaid => "Partly paid",
            PublicStatus::NeedsAttention => "Needs your attention",
            PublicStatus::NotPayable => "Not payable",
            PublicStatus::Duplicate => "Duplicate",
        }
    }
}

/// `workflow::Status` with every field discarded. Construct it only with
/// [`From`], so a new workflow status has to be mapped on purpose.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkflowStage {
    AwaitingApproval,
    Held,
    WaitingFor,
    WaitingUntil,
    AwaitingRelease,
    ReadyToPay,
    Released,
}

impl From<&workflow::Status> for WorkflowStage {
    fn from(status: &workflow::Status) -> Self {
        match status {
            workflow::Status::AwaitingApproval { .. } => WorkflowStage::AwaitingApproval,
            workflow::Status::Held { .. } => WorkflowStage::Held,
            workflow::Status::WaitingFor { .. } => WorkflowStage::WaitingFor,
            workflow::Status::WaitingUntil { .. } => WorkflowStage::WaitingUntil,
            workflow::Status::AwaitingRelease { .. } => WorkflowStage::AwaitingRelease,
            workflow::Status::ReadyToPay => WorkflowStage::ReadyToPay,
            workflow::Status::Released { .. } => WorkflowStage::Released,
        }
    }
}

/// How far a payment has got, from status strings only.
///
/// Submitted is what `payments::is_open` treats as still with the bank,
/// including a NACHA file that has been exported. Sent is the bank
/// reporting the money gone. Anything else (failed, returned, cancelled,
/// rejected) is none: the bill reads as it stands in the workflow, and the
/// failure text is never public.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaymentPhase {
    None,
    Submitted,
    Sent,
}

pub fn payment_phase<'a>(statuses: impl IntoIterator<Item = &'a str>) -> PaymentPhase {
    let mut submitted = false;
    for status in statuses {
        if status == "sent" {
            return PaymentPhase::Sent;
        }
        if matches!(
            status,
            "submitting" | "awaiting_bank_approval" | "pending" | "exported"
        ) {
            submitted = true;
        }
    }
    if submitted {
        PaymentPhase::Submitted
    } else {
        PaymentPhase::None
    }
}

/// Facts the public status is allowed to see. Money, names, and reasons
/// stay with the caller, which decides what of them is vendor-facing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PublicFacts {
    /// None when the invoice is not a bill yet, or the bill is closed and
    /// its workflow no longer applies.
    pub stage: Option<WorkflowStage>,
    /// None when the company has not made a bill.
    pub state: Option<State>,
    pub payment: PaymentPhase,
    /// A dispute with status open. A written-off or credited dispute
    /// reduces what is payable and does not by itself change the status.
    pub open_dispute: bool,
    /// The latest message on the bill was written to the vendor.
    pub question: bool,
    /// Paid (or a sent payment) for less than the invoiced amount because a
    /// counting dispute withheld the rest. A credit alone is not this.
    pub paid_short: bool,
    /// An unbilled invoice whose number matches a non-void bill of this vendor.
    pub duplicate: bool,
}

pub fn public_status(facts: &PublicFacts) -> PublicStatus {
    if facts.state.is_none() {
        return if facts.duplicate {
            PublicStatus::Duplicate
        } else {
            PublicStatus::Received
        };
    }
    if matches!(facts.state, Some(State::Rejected | State::Void)) {
        return PublicStatus::NotPayable;
    }
    let settled = matches!(facts.state, Some(State::Paid)) || facts.payment == PaymentPhase::Sent;
    if settled && facts.paid_short {
        return PublicStatus::PartlyPaid;
    }
    if settled {
        return PublicStatus::Paid;
    }
    if facts.open_dispute || facts.question {
        return PublicStatus::NeedsAttention;
    }
    if facts.payment == PaymentPhase::Submitted {
        return PublicStatus::Scheduled;
    }
    match facts.stage {
        Some(
            WorkflowStage::AwaitingApproval
            | WorkflowStage::Held
            | WorkflowStage::WaitingFor
            | WorkflowStage::WaitingUntil,
        ) => PublicStatus::InReview,
        Some(
            WorkflowStage::AwaitingRelease | WorkflowStage::ReadyToPay | WorkflowStage::Released,
        )
        | None => PublicStatus::Approved,
    }
}

/// A masked account, or nothing. Only a destination that is exactly four
/// digits, or those four digits with mask characters (`•`, `*`, `·`,
/// space) around them. A check address is not an account mask, and a
/// longer run of digits is never trimmed down to look like one.
pub fn account_mask(destination: &str) -> Option<String> {
    let trimmed = destination.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut digits = String::new();
    for c in trimmed.chars() {
        if c.is_ascii_digit() {
            digits.push(c);
        } else if !matches!(c, '•' | '*' | '·' | ' ') {
            return None;
        }
    }
    if digits.len() == 4 {
        Some(format!("••{digits}"))
    } else {
        None
    }
}

/// A payment method a vendor may read. Unknown methods are left out rather
/// than passed through: a new rail should be named here on purpose.
pub fn public_method(raw: &str) -> Option<&'static str> {
    match raw {
        "ach" => Some("ACH"),
        "check" => Some("Check"),
        "wire" | "domestic_wire" => Some("Wire"),
        "real_time_payment" => Some("Real-time payment"),
        "fednow" => Some("FedNow instant payment"),
        "card" => Some("Card"),
        "cash" => Some("Cash"),
        "other" => Some("Other"),
        _ => None,
    }
}

/// The whole query as a dollar amount, in cents. "459" is $459.00, not 459
/// cents. More than two decimal places, or any character that is not a
/// digit, a thousands comma, or one decimal point, is not an amount.
/// An optional leading `$` is allowed.
pub fn parse_amount(query: &str) -> Option<i64> {
    let body = query.trim();
    let body = body.strip_prefix('$').unwrap_or(body).trim();
    if body.is_empty() {
        return None;
    }
    let mut dollars: i64 = 0;
    let mut cents: i64 = 0;
    let mut frac: Option<u32> = None;
    let mut saw_digit = false;
    for c in body.chars() {
        match c {
            '0'..='9' => {
                saw_digit = true;
                let digit = i64::from(c as u8 - b'0');
                if let Some(n) = frac.as_mut() {
                    if *n >= 2 {
                        return None;
                    }
                    cents = cents * 10 + digit;
                    *n += 1;
                } else {
                    dollars = dollars.checked_mul(10)?.checked_add(digit)?;
                }
            }
            ',' => {
                if frac.is_some() {
                    return None;
                }
            }
            '.' => {
                if frac.is_some() {
                    return None;
                }
                frac = Some(0);
            }
            _ => return None,
        }
    }
    if !saw_digit {
        return None;
    }
    if frac == Some(1) {
        cents *= 10;
    }
    dollars.checked_mul(100)?.checked_add(cents)
}

/// Whether a search hits this invoice number or its invoiced amount.
/// Empty matches everything. The number test is a case-insensitive
/// substring, and also the duplicate key (`invoice_key`) so "INV-00042"
/// finds "inv 42". The amount test is [`parse_amount`] against the
/// invoiced cents.
pub fn matches(invoice_number: &str, amount_cents: i64, query: &str) -> bool {
    let query = query.trim();
    if query.is_empty() {
        return true;
    }
    if invoice_number
        .to_lowercase()
        .contains(&query.to_lowercase())
    {
        return true;
    }
    let key = bills::invoice_key(query);
    if !key.is_empty() && bills::invoice_key(invoice_number).contains(&key) {
        return true;
    }
    parse_amount(query) == Some(amount_cents)
}

/// Escape `\`, `%` and `_` so a bound ILIKE pattern treats the query as
/// literal text. The value is still passed as a parameter.
pub fn like_literal(query: &str) -> String {
    let mut out = String::with_capacity(query.len());
    for c in query.chars() {
        if matches!(c, '\\' | '%' | '_') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// A custom-field value a vendor may read: a string, a number as text, or
/// yes/no. Nothing nested, and nothing blank. The field's key is not part
/// of this; the caller shows the label.
pub fn public_custom_value(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_owned())
            }
        }
        Value::Number(number) => Some(number.to_string()),
        Value::Bool(true) => Some("yes".to_owned()),
        Value::Bool(false) => Some("no".to_owned()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn facts(stage: Option<WorkflowStage>, state: Option<State>) -> PublicFacts {
        PublicFacts {
            stage,
            state,
            payment: PaymentPhase::None,
            open_dispute: false,
            question: false,
            paid_short: false,
            duplicate: false,
        }
    }

    fn open(stage: WorkflowStage) -> PublicFacts {
        facts(Some(stage), Some(State::Open))
    }

    #[test]
    fn every_stage_maps_onto_the_public_vocabulary() {
        use PublicStatus::*;
        use WorkflowStage::*;
        let cases = [
            (open(AwaitingApproval), InReview, "In review"),
            (open(Held), InReview, "In review"),
            (open(WaitingFor), InReview, "In review"),
            (open(WaitingUntil), InReview, "In review"),
            (open(AwaitingRelease), Approved, "Approved"),
            (open(ReadyToPay), Approved, "Approved"),
            (open(Released), Approved, "Approved"),
            (facts(None, Some(State::Open)), Approved, "Approved"),
            (facts(None, None), Received, "Received"),
            (
                facts(None, Some(State::Rejected)),
                NotPayable,
                "Not payable",
            ),
            (facts(None, Some(State::Void)), NotPayable, "Not payable"),
            (facts(None, Some(State::Paid)), Paid, "Paid"),
        ];
        for (facts, status, label) in cases {
            let got = public_status(&facts);
            assert_eq!(got, status, "{facts:?}");
            assert_eq!(got.label(), label);
            assert_eq!(got.as_str(), {
                let value = serde_json::to_value(got).unwrap();
                value.as_str().unwrap().to_owned()
            });
        }
    }

    #[test]
    fn a_workflow_payload_cannot_ride_along() {
        let at = chrono::Utc.with_ymd_and_hms(2027, 1, 20, 8, 0, 0).unwrap();
        let status = workflow::Status::AwaitingApproval {
            step_id: "cooling-step".into(),
            waiting_on: vec!["Ada Approver".into()],
            rule_cause: None,
        };
        assert_eq!(
            WorkflowStage::from(&status),
            WorkflowStage::AwaitingApproval
        );
        // The stage value has nowhere to put the step or the name.
        assert_eq!(
            public_status(&open(WorkflowStage::from(&status))),
            PublicStatus::InReview
        );
        let held = workflow::Status::Held {
            step_id: "cooling-step".into(),
            until: at,
        };
        assert_eq!(WorkflowStage::from(&held), WorkflowStage::Held);
        let waiting = workflow::Status::WaitingUntil {
            step_id: "pay-when-paid".into(),
            what: "customer_funded".into(),
            until: None,
            days_after: 14,
            reason: "the customer has not paid".into(),
            rule_cause: None,
        };
        assert_eq!(WorkflowStage::from(&waiting), WorkflowStage::WaitingUntil);
    }

    #[test]
    fn payment_and_dispute_beat_the_workflow_in_that_order() {
        let mut approved = open(WorkflowStage::AwaitingRelease);
        approved.payment = PaymentPhase::Submitted;
        assert_eq!(public_status(&approved), PublicStatus::Scheduled);

        approved.payment = PaymentPhase::Sent;
        assert_eq!(public_status(&approved), PublicStatus::Paid);

        approved.open_dispute = true;
        assert_eq!(
            public_status(&approved),
            PublicStatus::Paid,
            "a sent payment is paid, even while a dispute is open"
        );
        approved.paid_short = true;
        assert_eq!(public_status(&approved), PublicStatus::PartlyPaid);

        let mut in_review = open(WorkflowStage::Held);
        in_review.open_dispute = true;
        assert_eq!(public_status(&in_review), PublicStatus::NeedsAttention);
        in_review.open_dispute = false;
        in_review.payment = PaymentPhase::Submitted;
        in_review.question = true;
        assert_eq!(
            public_status(&in_review),
            PublicStatus::NeedsAttention,
            "a question beats a payment that has only been submitted"
        );

        let mut paid = facts(None, Some(State::Paid));
        paid.paid_short = true;
        paid.open_dispute = true;
        assert_eq!(public_status(&paid), PublicStatus::PartlyPaid);

        let mut unread = facts(None, None);
        unread.duplicate = true;
        unread.open_dispute = true;
        assert_eq!(
            public_status(&unread),
            PublicStatus::Duplicate,
            "an unbilled copy is a duplicate, not a dispute"
        );
        let mut billed = open(WorkflowStage::AwaitingRelease);
        billed.duplicate = true;
        assert_eq!(
            public_status(&billed),
            PublicStatus::Approved,
            "duplicate applies only before there is a bill"
        );
    }

    #[test]
    fn a_failed_payment_is_not_a_public_status() {
        assert_eq!(
            payment_phase(["failed", "returned", "cancelled", "rejected"]),
            PaymentPhase::None
        );
        assert_eq!(
            payment_phase([
                "pending",
                "exported",
                "submitting",
                "awaiting_bank_approval"
            ]),
            PaymentPhase::Submitted
        );
        assert_eq!(
            payment_phase(["pending", "sent", "failed"]),
            PaymentPhase::Sent
        );
        assert_eq!(payment_phase(std::iter::empty()), PaymentPhase::None);
        // A posted card is reported by the caller as sent. A pending card
        // is not a status here, so it cannot become Scheduled.
        assert_eq!(payment_phase(["pending"]), PaymentPhase::Submitted);
    }

    #[test]
    fn account_masks_are_four_digits_and_nothing_else() {
        assert_eq!(account_mask("4821").as_deref(), Some("••4821"));
        assert_eq!(account_mask("••4821").as_deref(), Some("••4821"));
        assert_eq!(account_mask("****4821").as_deref(), Some("••4821"));
        assert_eq!(account_mask("· 4821").as_deref(), Some("••4821"));
        assert_eq!(account_mask("  4821  ").as_deref(), Some("••4821"));
        assert_eq!(account_mask("123 Main Street"), None);
        assert_eq!(account_mask("acct 4821"), None);
        assert_eq!(account_mask("48211"), None);
        assert_eq!(account_mask("482"), None);
        assert_eq!(account_mask(""), None);
        assert_eq!(account_mask("••••"), None);
    }

    #[test]
    fn methods_are_a_fixed_list() {
        assert_eq!(public_method("ach"), Some("ACH"));
        assert_eq!(public_method("check"), Some("Check"));
        assert_eq!(public_method("wire"), Some("Wire"));
        assert_eq!(public_method("domestic_wire"), Some("Wire"));
        assert_eq!(
            public_method("real_time_payment"),
            Some("Real-time payment")
        );
        assert_eq!(public_method("fednow"), Some("FedNow instant payment"));
        assert_eq!(public_method("card"), Some("Card"));
        assert_eq!(public_method("cash"), Some("Cash"));
        assert_eq!(public_method("other"), Some("Other"));
        assert_eq!(public_method("sepa"), None);
        assert_eq!(public_method("ACH"), None);
    }

    #[test]
    fn search_parses_dollars_and_invoice_numbers() {
        assert_eq!(parse_amount("459"), Some(45_900));
        assert_eq!(parse_amount("$459.00"), Some(45_900));
        assert_eq!(parse_amount("459.5"), Some(45_950));
        assert_eq!(parse_amount("1,234.56"), Some(123_456));
        assert_eq!(parse_amount(".50"), Some(50));
        assert_eq!(parse_amount("459.501"), None);
        assert_eq!(parse_amount("INV-42"), None);
        assert_eq!(parse_amount(""), None);
        assert_eq!(parse_amount("$"), None);
        assert_eq!(parse_amount("459 cents"), None);

        assert!(matches("QX-189727", 45_900, ""));
        assert!(matches("QX-189727", 45_900, "   "));
        assert!(matches("QX-189727", 45_900, "qx-189727"));
        assert!(matches("QX-189727", 45_900, "189727"));
        assert!(matches("INV-00042", 100, "inv 42"));
        assert!(matches("QX-189727", 45_900, "459"));
        assert!(matches("QX-189727", 45_900, "$459.00"));
        assert!(!matches("QX-189727", 45_900, "999"));
        assert!(
            !matches("QX-189727", 459, "459"),
            "459 is $459.00, not 459 cents"
        );
        assert_eq!(like_literal("100%_off\\"), "100\\%\\_off\\\\");
    }

    #[test]
    fn custom_values_are_flat_text() {
        assert_eq!(
            public_custom_value(&serde_json::json!("  JOB-44  ")).as_deref(),
            Some("JOB-44")
        );
        assert_eq!(public_custom_value(&serde_json::json!("")), None);
        assert_eq!(public_custom_value(&serde_json::json!("   ")), None);
        assert_eq!(
            public_custom_value(&serde_json::json!(12.5)).as_deref(),
            Some("12.5")
        );
        assert_eq!(
            public_custom_value(&serde_json::json!(true)).as_deref(),
            Some("yes")
        );
        assert_eq!(
            public_custom_value(&serde_json::json!(false)).as_deref(),
            Some("no")
        );
        assert_eq!(public_custom_value(&serde_json::json!(null)), None);
        assert_eq!(public_custom_value(&serde_json::json!([])), None);
        assert_eq!(public_custom_value(&serde_json::json!({"a": 1})), None);
    }
}
