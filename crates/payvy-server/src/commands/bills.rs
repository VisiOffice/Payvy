//! Bills move through their workflow by facts: approvals, signals and a
//! release. Where a bill stands is always `workflow::evaluate` over those
//! facts, so every command checks the evaluated status before it acts.

use std::collections::HashMap;

use chrono::{Duration, NaiveDate};
use payvy_domain::bills::{self as rules, Line, State};
use payvy_domain::duties::{self, Refusal, Rules, Turn};
use payvy_domain::portal_invoice::{self, PaymentPhase, PublicFacts, WorkflowStage};
use payvy_domain::workflow::{
    self, Approval, AutoPayLimit, Facts, Progress, Signal, Status, Workflow,
};
use payvy_store::{self as store, ActorKind, Bill, InsertBill, NewBill, Payee};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use super::{CommandError, Cx, documents, extract, payments, text};

/// The workflow a bill follows: the version it arrived under.
pub(crate) async fn workflow_of(cx: &mut Cx<'_>, bill: &Bill) -> Result<Workflow, CommandError> {
    Ok(match bill.workflow_id {
        Some(id) => store::workflows_by_id(&mut cx.tx, &[id])
            .await?
            .pop()
            .map(|(_, w)| w)
            .ok_or_else(|| anyhow::anyhow!("bill {} points at missing workflow {id}", bill.id))?,
        None => Workflow::builtin_default(),
    })
}

async fn evaluate_with_outside(
    cx: &mut Cx<'_>,
    bill: &Bill,
    workflow: &Workflow,
    approvals: &[Approval],
    signals: &[Signal],
    auto_pay_limit: AutoPayLimit,
    declared_paid_outside: Option<String>,
) -> Result<Progress, CommandError> {
    // A bill payable only by override waits for a person even at an
    // automatic pay step, so it is never ready_to_pay.
    let needs_bank_facts = automatic_step_can_apply(workflow, bill);
    let amounts = if needs_bank_facts || bill.rule_set_version_id.is_some() {
        payable(cx, bill.id, bill.amount_cents).await?
    } else {
        store::payables::Payable::invoiced(bill.amount_cents)
    };
    let rule_effects = if bill.rule_set_version_id.is_some() {
        super::rules::evaluate_for_bill(cx, bill, amounts.payable_cents).await?
    } else {
        payvy_domain::workflow_rules::RuleEffects::default()
    };
    let (payable_by_override, card_conflict, auto_pay_bank) = if needs_bank_facts {
        (
            super::purchase_orders::payable_by_override(cx, bill).await?,
            super::cards::card_conflict(cx, bill).await?,
            auto_pay_hold(cx, bill.vendor_id).await?,
        )
    } else {
        (false, None, None)
    };
    let customer_funded = if needs_po_funding(workflow, signals) {
        super::purchase_orders::bill_customer_funded(cx, bill)
            .await?
            .mark
    } else {
        None
    };
    let card_funding_withdrawn = if bill.released_at.is_none() && bill.release_by_person {
        match &cx.bill_inputs {
            Some(f) => f
                .card_funding_recalls
                .get(&bill.id)
                .map(|r| r.reason.clone()),
            None => store::cards::funding::active_recall_for_bill(&mut cx.tx, bill.id)
                .await?
                .map(|r| r.reason),
        }
    } else {
        None
    };
    let po_period_ends = if needs_po_period_ends(workflow) {
        super::purchase_orders::bill_po_period_ends(cx, bill.id).await?
    } else {
        Vec::new()
    };
    Ok(workflow::evaluate(
        workflow,
        &Facts {
            amount_cents: bill.amount_cents,
            currency: bill.currency.clone(),
            received_at: bill.received_at,
            approvals,
            signals,
            released_at: bill.released_at,
            release_by_person: bill.release_by_person,
            card_funding_withdrawn,
            payable_by_override,
            declared_paid_outside,
            card_conflict,
            auto_pay_bank,
            disputed: amounts.dispute_reason.map(|reason| {
                format!(
                    "{} of this bill is disputed: {}",
                    workflow::dollars(amounts.disputed_cents),
                    reason
                )
            }),
            credited: amounts.credit_number.as_deref().map(credit_release_reason),
            payable_cents: amounts.payable_cents,
            customer_funded,
            po_period_ends: &po_period_ends,
            auto_pay_limit,
            today: cx.today(),
            time_zone: cx.company.time_zone,
            now: cx.now,
            rule_effects: (!rule_effects.is_empty()).then_some(&rule_effects),
        },
    ))
}

fn needs_po_funding(workflow: &Workflow, signals: &[Signal]) -> bool {
    workflow.steps.iter().any(
        |s| matches!(&s.kind,workflow::StepKind::WaitFor{signal,..} if signal=="customer_funded"),
    ) && !signals.iter().any(|s| s.key == "customer_funded")
}

fn needs_po_period_ends(workflow: &Workflow) -> bool {
    workflow
        .steps
        .iter()
        .any(|s| matches!(&s.kind, workflow::StepKind::WaitUntil { .. }))
}

fn automatic_step_can_apply(wf: &Workflow, bill: &Bill) -> bool {
    bill.released_at.is_none()
        && matches!(
            wf.steps.last().map(|s| &s.kind),
            Some(workflow::StepKind::Pay {
                release: workflow::Release::Auto,
                ..
            })
        )
}

pub(super) async fn evaluate(
    cx: &mut Cx<'_>,
    bill: &Bill,
    workflow: &Workflow,
    approvals: &[Approval],
    signals: &[Signal],
    auto_pay_limit: AutoPayLimit,
) -> Result<Progress, CommandError> {
    let declared_paid_outside = if automatic_step_can_apply(workflow, bill) {
        super::purchase_orders::bill_outside_payment_reason(cx, bill).await?
    } else {
        None
    };
    evaluate_with_outside(
        cx,
        bill,
        workflow,
        approvals,
        signals,
        auto_pay_limit,
        declared_paid_outside,
    )
    .await
}

/// What the separation-of-duties rules need besides a bill and its facts:
/// the company's rules, who signs in, and who uploaded each bill's documents.
struct Duties {
    rules: Rules,
    people: Vec<String>,
    uploaders: Vec<(Uuid, String)>,
}

async fn duties(cx: &mut Cx<'_>, bill_ids: &[Uuid]) -> Result<Duties, CommandError> {
    let rules = store::approval_rules(&mut cx.tx).await?;
    let roles: Vec<_> = payvy_domain::permissions::Permission::Approve
        .granting_roles()
        .into_iter()
        .map(|role| role.as_str())
        .collect();
    let people = store::eligible_people(&mut cx.tx, cx.org, &roles, true).await?;
    let uploaders = store::bill_uploaders(&mut cx.tx, bill_ids).await?;
    Ok(Duties {
        rules: Rules {
            submitter_cannot_approve: rules.submitter_cannot_approve,
        },
        people,
        uploaders,
    })
}

/// Whether the caller may approve the step this bill waits on, and who
/// else may. None unless it is waiting for approval.
fn turn(
    cx: &Cx<'_>,
    d: &Duties,
    bill: &Bill,
    workflow: &Workflow,
    progress: &Progress,
    approvals: &[Approval],
) -> Option<Turn> {
    let uploaded_by: Vec<String> = d
        .uploaders
        .iter()
        .filter(|(b, _)| *b == bill.id)
        .map(|(_, a)| a.clone())
        .collect();
    let mut turn = duties::turn(
        &duties::Context {
            workflow,
            status: &progress.status,
            amount_cents: bill.amount_cents,
            currency: &bill.currency,
            approvals,
            entered_by: &bill.created_by,
            uploaded_by: &uploaded_by,
            people: &d.people,
            rules: d.rules,
            rule_approvals: &progress.rule_approvals,
        },
        &cx.actor.name,
        cx.actor.kind == ActorKind::Person,
    );
    if let Some(t) = &mut turn {
        t.others.retain(|actor| d.people.contains(actor));
        if !cx.can("bill.approve") {
            t.can_approve = false;
            t.refusal = Some(Refusal::MissingRole);
            t.message = Some(
                "You need the Approver role to approve bills. Ask an admin to review your access."
                    .into(),
            );
        }
    }
    turn
}

/// A locked open bill and where it stands.
pub(super) async fn open_bill(
    cx: &mut Cx<'_>,
    bill_id: Uuid,
) -> Result<(Bill, Workflow, Progress), CommandError> {
    let bill = store::get_bill(&mut cx.tx, bill_id)
        .await?
        .ok_or(CommandError::NotFound("bill"))?;
    if bill.state != State::Open {
        return Err(CommandError::Conflict(format!(
            "this bill is {}",
            bill.state.as_str()
        )));
    }
    let wf = workflow_of(cx, &bill).await?;
    let (a, s) = store::facts(&mut cx.tx, &[bill.id]).await?;
    let a: Vec<Approval> = a.into_iter().map(|(_, a)| a).collect();
    let s: Vec<Signal> = s.into_iter().map(|(_, s)| s).collect();
    let limit = store::auto_pay_limits(&mut cx.tx)
        .await?
        .for_vendor(bill.vendor_id);
    let p = evaluate(cx, &bill, &wf, &a, &s, limit).await?;
    Ok((bill, wf, p))
}

/// Full detail: the bill, lines, progress through its workflow, the facts
/// and its history.
async fn detail(cx: &mut Cx<'_>, bill_id: Uuid) -> Result<Value, CommandError> {
    let bill = store::get_bill(&mut cx.tx, bill_id)
        .await?
        .ok_or(CommandError::NotFound("bill"))?;
    let wf = workflow_of(cx, &bill).await?;
    let (a, s) = store::facts(&mut cx.tx, &[bill.id]).await?;
    let approvals: Vec<Approval> = a.into_iter().map(|(_, a)| a).collect();
    let signals: Vec<Signal> = s.into_iter().map(|(_, s)| s).collect();
    let limit = store::auto_pay_limits(&mut cx.tx)
        .await?
        .for_vendor(bill.vendor_id);
    let outside_state = super::purchase_orders::bill_outside_payment(cx, &bill).await?;
    let progress = match bill.state {
        State::Open => Some(
            evaluate_with_outside(
                cx,
                &bill,
                &wf,
                &approvals,
                &signals,
                limit,
                super::purchase_orders::outside_payment_reason_from(&outside_state),
            )
            .await?,
        ),
        _ => None,
    };
    let approval = match &progress {
        Some(p) if matches!(p.status, Status::AwaitingApproval { .. }) => {
            let d = duties(cx, &[bill.id]).await?;
            turn(cx, &d, &bill, &wf, p, &approvals)
        }
        _ => None,
    };
    let lines = store::bill_lines(&mut cx.tx, bill.id).await?;
    let purchase_orders = super::purchase_orders::bill_po_view(cx, &bill).await?;
    // Whoever permitted any standing PO exception can't release the bill.
    let release_blocked = match &progress {
        Some(p) if can_release(cx, &p.status) => {
            super::purchase_orders::release_blocked_for(cx, &bill, &cx.actor.name).await?
        }
        _ => false,
    };
    let history = store::list_events(&mut cx.tx, Some(bill.id), 200).await?;
    let documents = store::bill_documents(&mut cx.tx, bill.id).await?;
    let arrangement = match documents.first() {
        Some(doc) => Some(documents::pinned(cx, doc, bill.arrangement_id).await?),
        None => None,
    };
    let payments = store::bill_payments(&mut cx.tx, bill.id).await?;
    // When this bill's payment is one share of a group: the group, its
    // total, and every bill in it.
    let payment_group = match payments.iter().find_map(|p| p.group_id) {
        Some(group_id) => {
            let group = store::read_payment_group(&mut cx.tx, group_id).await?;
            let members = store::payment_group_members(&mut cx.tx, group_id).await?;
            let mut member_bills = Vec::new();
            for m in &members {
                let b = store::get_bill(&mut cx.tx, m.bill_id).await?;
                member_bills.push(json!({
                    "bill_id": m.bill_id,
                    "invoice_number": b.map(|b| b.invoice_number),
                    "amount_cents": m.amount_cents,
                }));
            }
            Some(json!({
                "id": group_id,
                "total_cents": group.map(|g| g.amount_cents),
                "bills": member_bills,
            }))
        }
        None => None,
    };
    let outside_payment =
        super::purchase_orders::bill_outside_payment_view_from(&outside_state, &payments);
    let release_context = if bill.state == State::Open && bill.released_at.is_some() {
        store::bill_list::release_context(&mut cx.tx, &[bill.id])
            .await?
            .pop()
    } else {
        None
    };
    let card_funding = store::cards::funding::bill_attempt(&mut cx.tx, bill.id).await?;
    let card_funding_recall =
        store::cards::funding::active_recall_for_bill(&mut cx.tx, bill.id).await?;
    let card_charge = store::cards::charge_for_bill(&mut cx.tx, bill.id).await?;
    let card_on_file = match super::cards::resolve_bill(cx, &bill).await? {
        super::cards::Resolved::One(k) => {
            json!({ "card": super::cards::shown(&k), "ambiguous_cards": [] })
        }
        super::cards::Resolved::Ambiguous(cs) => json!({ "card": null,
            "ambiguous_cards": cs.iter().map(super::cards::shown).collect::<Vec<_>>() }),
        super::cards::Resolved::None => json!({ "card": null, "ambiguous_cards": [] }),
    };
    let arrivals = store::bill_arrivals::list_arrivals(&mut cx.tx, bill.id).await?;
    let pending_revision = arrivals
        .iter()
        .rev()
        .find(|a| a.decision == "pending")
        .map(|a| {
            json!({ "arrival_id": a.id, "amount_cents": a.amount_cents,
                    "current_amount_cents": bill.amount_cents,
                    "received_at": a.received_at, "received_by": a.received_by })
        });
    let invoice_review = store::bill_invoice_review(&mut cx.tx, bill.id).await?;
    // Versions keep this notice true even if pages were later restored to the
    // same order. The original review and posted lines are never rewritten.
    let invoice_review_pages_changed = invoice_review.as_ref().is_some_and(|r| {
        arrangement
            .as_ref()
            .and_then(|a| a["version"].as_i64())
            .is_some_and(|version| version != i64::from(r.arrangement_version))
    });
    let received_count = arrivals.len();
    let carried_draft = extract::bill_reading(cx, &bill)
        .await?
        .and_then(|(_, ex)| ex.draft)
        .and_then(|d| serde_json::from_value::<payvy_domain::extraction::Draft>(d).ok());
    let carried_balance = match carried_draft {
        Some(ref d) => {
            extract::carried_balance_notice(cx, d, bill.vendor_id, bill.invoice_date, Some(bill.id))
                .await?
        }
        None => None,
    };
    let dispute = store::current_for_bill(&mut cx.tx, bill.id).await?;
    let store::payables::Payable {
        disputed_cents,
        credited_cents,
        payable_cents,
        ..
    } = payable(cx, bill.id, bill.amount_cents).await?;
    let cf_defs = super::custom_fields::load_defs(cx).await?;
    let mut bill_json = json!(bill);
    super::custom_fields::attach_read_fields(
        &mut bill_json,
        &cf_defs,
        payvy_domain::custom_fields::EntityKind::Bill,
        &bill.custom,
        false,
    );
    // The same public status the vendor portal shows. Only the variant:
    // progress, approvals and the dispute stay on this company response.
    let mut pay_statuses: Vec<&str> = payments.iter().map(|p| p.status.as_str()).collect();
    if card_charge.as_ref().is_some_and(|c| c.status == "posted") {
        pay_statuses.push("sent");
    }
    let phase = portal_invoice::payment_phase(pay_statuses);
    let settled = bill.state == State::Paid || phase == PaymentPhase::Sent;
    let visible = portal_invoice::public_status(&PublicFacts {
        stage: progress.as_ref().map(|p| WorkflowStage::from(&p.status)),
        state: Some(bill.state),
        payment: phase,
        open_dispute: dispute.as_ref().is_some_and(|d| d.status == "open"),
        question: store::bill_messages::has_open_question(&mut cx.tx, bill.id).await?,
        paid_short: settled && disputed_cents > 0 && payable_cents < bill.amount_cents,
        duplicate: false,
    });
    let visible_to_vendor = json!({ "status": visible, "label": visible.label() });
    let mut out = json!({
        "dispute": dispute, "invoiced_cents": bill.amount_cents,
        "disputed_cents": disputed_cents, "credited_cents": credited_cents, "payable_cents": payable_cents,
        "credits": store::credits::applied_to_bill(&mut cx.tx, bill.id).await?,
        "arrivals": arrivals,
        "received_count": received_count,
        "pending_revision": pending_revision,
        "carried_balance": carried_balance,
        "payments": payments,
        "group": payment_group,
        "payment_status": release_context.as_ref().and_then(|r|r.1.as_ref()),
        "payment_bank": release_context.as_ref().and_then(|r|r.2.as_ref()),
        "released_to_card": release_context.is_some_and(|r|r.3),
        "outside_payment": outside_payment,
        "card_charge": card_charge,
        "card_funding": card_funding,
        "card_funding_recall": card_funding_recall,
        "card_on_file": card_on_file,
        "invoice_review": invoice_review,
        "invoice_review_pages_changed": invoice_review_pages_changed,
        "bill": bill_json,
        "lines": lines,
        "progress": progress,
        "approval": approval,
        "can_release": !release_blocked && progress.as_ref().is_some_and(|p| can_release(cx, &p.status)),
        "workflow": { "id": bill.workflow_id, "mermaid": wf.mermaid() },
        "auto_pay_limit": limit,
        "purchase_orders": purchase_orders,
        "approvals": approvals,
        "signals": signals,
        "supporting_documents": store::supporting_documents::list(&mut cx.tx, bill.id).await?,
        "documents": documents,
        "arrangement": arrangement,
        "history": history,
        "visible_to_vendor": visible_to_vendor,
    });
    if bill.state == State::Open && bill.released_at.is_none() {
        let available: Vec<_> = store::credits::available(&mut cx.tx, bill.vendor_id)
            .await?
            .into_iter()
            .filter(|c| c.currency == bill.currency)
            .collect();
        out["vendor_unapplied_credit_cents"] = json!(store::credits::total(&available)?);
        out["suggested_credits"] = json!(
            available
                .iter()
                .filter(|credit| credit
                    .names_invoice_number
                    .as_ref()
                    .is_some_and(|n| rules::invoice_key(n) == bill.invoice_key))
                .collect::<Vec<_>>()
        );
    }
    super::custom_fields::attach_read_fields(
        &mut out,
        &cf_defs,
        payvy_domain::custom_fields::EntityKind::Bill,
        &bill.custom,
        false,
    );
    Ok(out)
}

fn status_name(p: &Progress) -> &'static str {
    p.status.name()
}

/// Where a bill stands, as every read reports it: the evaluated status for
/// an open bill, its closed state otherwise.
pub(super) async fn evaluated_status_name(
    cx: &mut Cx<'_>,
    bill: &Bill,
) -> Result<String, CommandError> {
    if bill.state != State::Open {
        return Ok(bill.state.as_str().to_owned());
    }
    let wf = workflow_of(cx, bill).await?;
    let (a, s) = store::facts(&mut cx.tx, &[bill.id]).await?;
    let a: Vec<Approval> = a.into_iter().map(|(_, a)| a).collect();
    let s: Vec<Signal> = s.into_iter().map(|(_, s)| s).collect();
    let limit = store::auto_pay_limits(&mut cx.tx)
        .await?
        .for_vendor(bill.vendor_id);
    let p = evaluate(cx, bill, &wf, &a, &s, limit).await?;
    Ok(p.status.name().to_owned())
}

// ── Create ──────────────────────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RememberMarker {
    pub quote: String,
    pub page: Option<u32>,
    pub source: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Create {
    vendor_id: Uuid,
    invoice_number: String,
    invoice_date: NaiveDate,
    due_date: Option<NaiveDate>,
    amount_cents: i64,
    /// ISO 4217 currency of `amount_cents`; defaults to USD.
    currency: Option<String>,
    memo: Option<String>,
    external_ref: Option<String>,
    #[serde(default)]
    lines: Vec<Line>,
    #[serde(default)]
    allow_duplicate: bool,
    document_id: Option<Uuid>,
    extraction_id: Option<Uuid>,
    #[serde(default)]
    remember_account: bool,
    remember_marker: Option<RememberMarker>,
    review_id: Option<Uuid>,
    /// The PO number the invoice prints; from the extraction when left out.
    po_number: Option<String>,
    /// Where the work was done; from the extraction when left out.
    service_address: Option<String>,
    /// Only these pages of the document (the original's page numbers, in
    /// this order): they are split into a new document filed with the bill.
    pages: Option<Vec<u32>>,
    /// The document's pages.version the caller saw.
    expected_version: Option<i32>,
    /// Company-defined custom field values keyed by field key.
    custom: Option<Value>,
    /// Internal-only: skip `required` check for system-generated remainder bills
    /// created by `bill.dispute_close` so a required field never blocks dispute closure.
    #[serde(skip)]
    skip_required_custom: bool,
}

pub async fn create(cx: &mut Cx<'_>, mut input: Create) -> Result<Value, CommandError> {
    if input.remember_account {
        if cx.actor.kind != ActorKind::Person {
            return Err(CommandError::Invalid(
                "only a person can use remember_account when creating a bill".into(),
            ));
        }
        if input.extraction_id.is_none() {
            return Err(CommandError::Invalid(
                "remember_account requires extraction_id".into(),
            ));
        }
    }
    let marker_prep = if let Some(rm) = input.remember_marker.take() {
        if cx.actor.kind != ActorKind::Person {
            return Err(CommandError::Invalid(
                "only a person can use remember_marker when creating a bill".into(),
            ));
        }
        let doc_id = input
            .document_id
            .ok_or_else(|| CommandError::Invalid("remember_marker requires document_id".into()))?;
        let source = super::vendors::parse_marker_source(rm.source.as_deref())?;
        if rm.page == Some(0) {
            return Err(CommandError::Invalid("page must be >= 1".into()));
        }
        let doc = store::get_document(&mut cx.tx, doc_id)
            .await?
            .ok_or(CommandError::NotFound("document"))?;
        let (source_pages, printed_vendor_name) =
            super::vendors::load_marker_source_pages(cx, &doc, rm.page, false).await?;
        Some((doc_id, rm, source, source_pages, printed_vendor_name))
    } else {
        None
    };
    let review = match input.document_id {
        Some(doc) => {
            // Keep enrollment changes atomic with document-backed bill creation.
            // Manual bills do not participate in enrollment or take its lock.
            store::lock_invoice_settings(&mut cx.tx, cx.org).await?;
            super::invoice_reviews::for_bill(cx, doc, input.review_id, input.remember_account)
                .await?
        }
        None if input.review_id.is_some() => {
            return Err(CommandError::Invalid(
                "review_id requires document_id".into(),
            ));
        }
        None => None,
    };
    if let Some(r) = &review {
        let p = &r.payload;
        let v = payvy_domain::invoice_review::validate(p);
        if p.vendor_id.as_deref() != Some(input.vendor_id.to_string().as_str())
            || p.invoice_number.trim() != input.invoice_number.trim()
            || p.invoice_date != Some(input.invoice_date)
            || p.due_date != input.due_date
            || v.total_cents != Some(input.amount_cents)
            || input
                .currency
                .as_deref()
                .and_then(payvy_domain::currency::normalize)
                .is_some_and(|c| {
                    Some(c.as_str()) != payvy_domain::currency::normalize(&p.currency).as_deref()
                })
            || p.memo.trim() != input.memo.as_deref().unwrap_or("").trim()
        {
            return Err(CommandError::Conflict(
                "Bill details differ from the saved review. Save changes first.".into(),
            ));
        }
        let lines = if r.summary_reason.is_some() {
            Vec::new()
        } else {
            v.lines
        };
        if !input.lines.is_empty() && input.lines != lines {
            return Err(CommandError::Invalid(
                "Bill lines must match the saved review".into(),
            ));
        }
        if let Some(pages) = &input.pages {
            let doc = store::get_document(&mut cx.tx, r.document_id)
                .await?
                .ok_or(CommandError::NotFound("document"))?;
            let count = documents::page_count(cx, &doc).await?;
            let a = documents::current_arrangement(cx, doc.id).await?;
            let visible: Vec<_> = documents::arranged(a.as_ref(), count)
                .unwrap_or_default()
                .into_iter()
                .filter(|p| !p.hidden)
                .map(|p| p.page)
                .collect();
            if pages != &visible {
                return Err(CommandError::Invalid(
                    "Split selected pages into a document before reviewing its lines".into(),
                ));
            }
        }
        input.lines = lines;
        if input.remember_account && input.extraction_id != r.extraction_id {
            return Err(CommandError::Invalid(
                "remember_account requires the saved review's extraction_id".into(),
            ));
        }
        input.extraction_id = r.extraction_id;
        input.expected_version = Some(r.arrangement_version);
    }
    let vendor = store::get_vendor(&mut cx.tx, input.vendor_id)
        .await?
        .ok_or(CommandError::NotFound("vendor"))?;
    let invoice_number = input.invoice_number.trim().to_owned();
    let due_date = input.due_date.or_else(|| {
        vendor
            .terms_days
            .map(|d| input.invoice_date + Duration::days(i64::from(d)))
    });
    let currency = match &input.currency {
        Some(c) => payvy_domain::currency::normalize(c).ok_or_else(|| {
            CommandError::Invalid(format!(
                "currency {c:?} isn't an ISO 4217 code Payvy knows (USD, EUR, GBP, JPY, ...)"
            ))
        })?,
        None => review
            .as_ref()
            .and_then(|r| payvy_domain::currency::normalize(&r.payload.currency))
            .unwrap_or_else(|| "USD".to_owned()),
    };
    rules::validate(
        input.amount_cents,
        &invoice_number,
        &input.lines,
        input.invoice_date,
        due_date,
    )
    .map_err(|e| CommandError::Invalid(e.to_string()))?;
    let cf_defs = super::custom_fields::load_defs(cx).await?;
    let custom_outcome = if input.skip_required_custom {
        payvy_domain::custom_fields::validate_and_merge_write(
            &cf_defs,
            payvy_domain::custom_fields::EntityKind::Bill,
            &json!({}),
            input.custom.as_ref(),
            false,
        )
        .map_err(CommandError::Invalid)?
    } else {
        super::custom_fields::validate_write(
            cx,
            &cf_defs,
            payvy_domain::custom_fields::EntityKind::Bill,
            &json!({}),
            input.custom.as_ref(),
        )?
    };
    for line in &input.lines {
        if let Some(q) = &line.quantity
            && payvy_domain::invoice_evidence::quantity_micro(q).is_none()
        {
            return Err(CommandError::Invalid(format!(
                "line {:?} has a quantity that isn't a number: {q:?}",
                line.description
            )));
        }
    }
    let reading = match input.extraction_id {
        Some(id) => Some(
            store::get_extraction(&mut cx.tx, id)
                .await?
                .ok_or(CommandError::NotFound("extraction"))?,
        ),
        None => None,
    };
    // With an extraction and no explicit currency, keep the invoice's currency.
    let currency = if input.currency.is_none() && review.is_none() {
        reading
            .as_ref()
            .and_then(|r| r.draft.as_ref())
            .and_then(|d| d["currency"].as_str())
            .and_then(payvy_domain::currency::normalize)
            .unwrap_or(currency)
    } else {
        currency
    };
    let corrected = match &reading {
        Some(row) => {
            let entered = json!({
                "vendor_id": vendor.id,
                "invoice_number": invoice_number,
                "invoice_date": input.invoice_date,
                "due_date": input.due_date,
                "amount_cents": input.amount_cents,
                "currency": currency,
                "lines": (!input.lines.is_empty()).then_some(&input.lines),
            });
            Some(extract::corrections(row, input.document_id, &entered)?)
        }
        None => None,
    };
    // What ties the invoice to a PO, kept on the bill for automatic
    // matching now and when a PO arrives later.
    let printed = |field: &str| {
        text(
            reading
                .as_ref()
                .and_then(|r| r.draft.as_ref()?[field].as_str())
                .map(str::to_owned),
        )
    };
    let account_reading = if input.remember_account {
        let row = reading.as_ref().ok_or_else(|| {
            CommandError::Invalid("remember_account requires extraction_id".into())
        })?;
        if row.draft.as_ref().and_then(|d| d["kind"].as_str()) != Some("invoice")
            || extract::multiple_invoices(row)
        {
            return Err(CommandError::Invalid(
                "The reading must identify a single invoice to remember the account".into(),
            ));
        }
        let number = printed("account_number").ok_or_else(|| {
            CommandError::Invalid("the reading has no printed account number to remember".into())
        })?;
        Some((row.arrangement_version, number))
    } else {
        None
    };
    let mut po_reference = text(input.po_number.take()).or_else(|| printed("po_number"));
    // A PO number the vendor typed with a portal upload is only a matching
    // hint, kept when neither the invoice nor the caller gives one, and only
    // on a bill of the vendor who sent it.
    if po_reference.is_none()
        && let Some(doc) = input
            .document_id
            .or_else(|| reading.as_ref().map(|r| r.document_id))
        && let Some(origin) = store::portal_uploads::origin(&mut cx.tx, doc).await?
        && origin.vendor_id == vendor.id
    {
        po_reference = origin.po_number;
    }
    let service_address = text(input.service_address.take()).or_else(|| printed("service_address"));
    let key = rules::invoice_key(&invoice_number);
    let external_ref = text(input.external_ref);
    let memo = text(input.memo);
    let workflow_id = store::effective_workflow(&mut cx.tx, vendor.id)
        .await?
        .map(|w| w.id);
    // Pin the company's active workflow rule set version in force now, like
    // the workflow and PO policy: a later rule change never rewrites a bill
    // already in flight.
    let rule_set_version_id = store::workflow_rules::active_rule_set(&mut cx.tx)
        .await?
        .map(|r| r.id);
    // Pin the effective PO policy version in force now (vendor's own, else
    // company default), like the workflow: a later policy change never
    // rewrites a bill already in flight.
    let policy_version_id = store::purchase_orders::effective_policy(&mut cx.tx, vendor.id)
        .await?
        .map(|p| p.id);
    // Some pages of a document: they become a document of their own first,
    // in this transaction, so a refused bill leaves no split behind.
    let (document_id, split_from) = match input.document_id {
        Some(doc) => documents::for_bill(
            cx,
            doc,
            input.pages.as_deref(),
            input.expected_version,
            account_reading.as_ref().map(|(version, _)| *version),
        )
        .await
        .map(|(d, from)| (Some(d), from))?,
        None if input.pages.is_some() || input.expected_version.is_some() => {
            return Err(CommandError::Invalid(
                "pages and expected_version need document_id".into(),
            ));
        }
        None => (None, None),
    };
    let account_remembered = match account_reading {
        Some((_, number)) if super::vendors::remember_account(cx, vendor.id, &number).await? => {
            Some(number)
        }
        _ => None,
    };
    let (marker_remembered, rematched_documents) = match marker_prep {
        Some((orig_doc_id, rm, source, source_pages, printed_vendor_name)) => {
            match super::vendors::save_marker(
                cx,
                &vendor,
                orig_doc_id,
                &rm.quote,
                rm.page,
                source,
                &source_pages,
                printed_vendor_name.as_deref(),
                true,
                input.document_id,
            )
            .await?
            {
                Some((marker, rematched)) => (Some(marker), rematched),
                None => (None, Vec::new()),
            }
        }
        None => (None, Vec::new()),
    };
    // A bill from a document pins the page arrangement it was entered from.
    let arrangement_id = match document_id {
        Some(doc) => documents::current_arrangement(cx, doc).await?.map(|a| a.id),
        None => None,
    };
    let new = NewBill {
        vendor_id: vendor.id,
        workflow_id,
        rule_set_version_id,
        invoice_number: &invoice_number,
        invoice_key: &key,
        invoice_date: input.invoice_date,
        due_date,
        amount_cents: input.amount_cents,
        currency: &currency,
        memo: memo.as_deref(),
        external_ref: external_ref.as_deref(),
        lines: &input.lines,
        created_by: &cx.actor.name,
        received_at: cx.now,
        arrangement_id,
        policy_version_id,
        po_reference: po_reference.as_deref(),
        service_address: service_address.as_deref(),
    };
    let id = match store::insert_bill(&mut cx.tx, cx.org, &new, input.allow_duplicate).await? {
        InsertBill::Inserted(id) => id,
        InsertBill::Duplicate(existing) => {
            return stack_arrival(
                cx,
                existing,
                input.amount_cents,
                &currency,
                &input.lines,
                input.extraction_id,
                &invoice_number,
                document_id,
                corrected,
                account_remembered.as_deref(),
                marker_remembered.as_ref(),
                &rematched_documents,
            )
            .await;
        }
        InsertBill::ExternalRefTaken(existing) => {
            return Err(CommandError::Conflict(format!(
                "bill {existing} already has this external_ref"
            )));
        }
    };
    if let Some(r) = &review {
        store::link_invoice_review(&mut cx.tx, cx.org, id, r.id).await?;
    }
    if custom_outcome.changed {
        store::custom_fields::set_bill_custom(&mut cx.tx, id, &custom_outcome.merged).await?;
    }
    let mut created_payload = json!({ "bill_id": id, "vendor_id": vendor.id, "invoice_number": invoice_number,
                "amount_cents": input.amount_cents, "currency": currency, "workflow_id": workflow_id, "rule_set_version_id": rule_set_version_id, "duplicate_allowed": input.allow_duplicate,
                "extraction_id": input.extraction_id, "corrected": corrected, "review_id": input.review_id,
                "arrangement_id": arrangement_id, "document_id": document_id,
                "split_from": split_from });
    if let Some(number) = &account_remembered {
        created_payload["account_remembered"] = json!(number);
    }
    if let Some(marker) = &marker_remembered {
        created_payload["marker_remembered"] = json!({
            "id": marker.id,
            "quote": marker.quote,
            "source": marker.source,
        });
    }
    if !custom_outcome.after.is_empty() {
        created_payload["custom"] = Value::Object(custom_outcome.after);
    }
    cx.emit("bill.created", id, created_payload).await?;
    if let Some(doc) = document_id {
        documents::file_with_bill(cx, doc, id).await?;
    }
    store::bill_arrivals::insert_arrival(
        &mut cx.tx,
        cx.org,
        id,
        document_id,
        input.amount_cents,
        &currency,
        &invoice_number,
        &input.lines,
        &cx.actor.name,
        cx.now,
        "none",
    )
    .await?;
    let matched = super::purchase_orders::auto_match_bill(cx, id).await?;
    let mut result = detail(cx, id).await?;
    if let Some(number) = account_remembered {
        result["account_remembered"] = json!(number);
    }
    if let Some(marker) = marker_remembered {
        result["marker_remembered"] = json!(marker);
    }
    if !rematched_documents.is_empty() {
        result["rematched_documents"] = json!(rematched_documents);
    }
    if let Some(m) = matched {
        result["auto_matched"] = m;
    }
    Ok(result)
}

/// A copy of an invoice that is already a bill: it stacks on that bill
/// instead of becoming a second payable one. Same amount is a resend
/// (recorded, nothing changes), unless both the bill and the copy carry
/// quantity-bearing lines and their quantities differ — then, like a
/// different amount, it is a revision on an open bill: a person accepts
/// or rejects it before the bill can be paid, and accepting
/// quantity-checks the new lines, not the old ones. Bills with no lines,
/// or lines without quantities, always resend at the same total.
/// `allow_duplicate` never reaches here: it makes a separate bill, as
/// before, and that choice stays on its `bill.created` event.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn stack_arrival(
    cx: &mut Cx<'_>,
    existing: Uuid,
    amount_cents: i64,
    currency: &str,
    lines: &[Line],
    extraction_id: Option<Uuid>,
    invoice_number: &str,
    document_id: Option<Uuid>,
    corrected: Option<Vec<String>>,
    account_remembered: Option<&str>,
    marker_remembered: Option<&store::VendorMarker>,
    rematched_documents: &[Uuid],
) -> Result<Value, CommandError> {
    // Locks the bill, so two copies arriving at once stack in order.
    let bill = store::get_bill(&mut cx.tx, existing)
        .await?
        .ok_or(CommandError::NotFound("bill"))?;
    let current_lines = store::bill_lines(&mut cx.tx, bill.id).await?;
    let kind = if amount_cents == bill.amount_cents
        && currency == bill.currency
        && !rules::quantities_differ(&current_lines, lines)
    {
        rules::ArrivalKind::Resend
    } else {
        rules::ArrivalKind::Revision
    };
    let revised = kind == rules::ArrivalKind::Revision;
    let pending = revised && bill.state == State::Open;
    if pending {
        recall_card_release(cx, bill.id).await?;
        store::bill_arrivals::supersede_pending(&mut cx.tx, bill.id, cx.now).await?;
    }
    if let Some(doc) = document_id {
        documents::file_with_bill(cx, doc, bill.id).await?;
    }
    let arrival_id = store::bill_arrivals::insert_arrival(
        &mut cx.tx,
        cx.org,
        bill.id,
        document_id,
        amount_cents,
        currency,
        invoice_number,
        lines,
        &cx.actor.name,
        cx.now,
        if pending { "pending" } else { "none" },
    )
    .await?;
    let received_count = store::bill_arrivals::list_arrivals(&mut cx.tx, bill.id)
        .await?
        .len();
    let mut payload = json!({ "bill_id": bill.id, "invoice_number": invoice_number,
                "received_count": received_count, "arrival_id": arrival_id,
                "amount_cents": amount_cents, "currency": currency,
                "current_amount_cents": bill.amount_cents, "current_currency": bill.currency,
                "kind": if revised { "revision" } else { "resend" },
                "pending": pending, "document_id": document_id,
                "extraction_id": extraction_id, "corrected": corrected });
    if let Some(number) = account_remembered {
        payload["account_remembered"] = json!(number);
    }
    if let Some(marker) = marker_remembered {
        payload["marker_remembered"] = json!({
            "id": marker.id,
            "quote": marker.quote,
            "source": marker.source,
        });
    }
    cx.emit("bill.invoice_received", bill.id, payload).await?;
    let mut out = detail(cx, bill.id).await?;
    if let Some(number) = account_remembered {
        out["account_remembered"] = json!(number);
    }
    if let Some(marker) = marker_remembered {
        out["marker_remembered"] = json!(marker);
    }
    if !rematched_documents.is_empty() {
        out["rematched_documents"] = json!(rematched_documents);
    }
    out["arrival"] = json!({ "received_count": received_count,
        "kind": if revised { "revision" } else { "resend" }, "pending": pending });
    Ok(out)
}

// ── Read ────────────────────────────────────────────────────────────────────

mod list;
pub(super) use list::inbox_rows;
pub use list::list;

/// Whether a step is waiting on this person: named, or open to anyone.
fn waits_on(status: &Status, who: &str) -> bool {
    match status {
        Status::AwaitingApproval { waiting_on, .. } => {
            waiting_on.is_empty() || waiting_on.iter().any(|w| w == who)
        }
        Status::AwaitingRelease { by, .. } => by.is_empty() || by.iter().any(|w| w == who),
        _ => false,
    }
}

fn can_release(cx: &Cx<'_>, status: &Status) -> bool {
    cx.can("bill.release")
        && matches!(status, Status::AwaitingRelease { .. })
        && waits_on(status, &cx.actor.name)
}

async fn list_rows(
    cx: &mut Cx<'_>,
    entries: &[store::bill_list::Entry],
    evaluated: &mut HashMap<Uuid, Progress>,
) -> Result<Vec<Value>, CommandError> {
    let bills: Vec<_> = entries.iter().map(|entry| &entry.bill).collect();
    let wf_ids: Vec<Uuid> = bills.iter().filter_map(|b| b.workflow_id).collect();
    let workflows: HashMap<Uuid, Workflow> = store::workflows_by_id(&mut cx.tx, &wf_ids)
        .await?
        .into_iter()
        .collect();
    let open_ids: Vec<Uuid> = bills
        .iter()
        .filter(|b| b.state == State::Open)
        .map(|b| b.id)
        .collect();
    cx.bill_inputs =
        Some(store::purchase_orders::bill_inputs::BillInputs::load(&mut cx.tx, &bills, &[]).await?);
    let vendor_ids: Vec<Uuid> = bills.iter().map(|b| b.vendor_id).collect();
    cx.auto_pay_holds = Some(auto_pay_holds(cx, &vendor_ids).await?);
    cx.rule_cache = Some(super::rules::RuleCache::load(cx, &bills, &[]).await?);
    let (approvals, signals) = store::facts(&mut cx.tx, &open_ids).await?;
    let approvals = list::group_by_bill(approvals);
    let signals = list::group_by_bill(signals);
    let limits = store::auto_pay_limits(&mut cx.tx).await?;
    let d = duties(cx, &open_ids).await?;
    let all_ids: Vec<Uuid> = bills.iter().map(|b| b.id).collect();
    let arrivals: HashMap<Uuid, (i64, Option<i64>)> =
        store::bill_arrivals::arrival_summaries(&mut cx.tx, &all_ids)
            .await?
            .into_iter()
            .map(|(id, count, pending)| (id, (count, pending)))
            .collect();
    let po_suggestion_bills: std::collections::HashSet<Uuid> =
        store::purchase_orders::open_po_match_suggestions_for_bills(&mut cx.tx, &open_ids)
            .await?
            .into_iter()
            .map(|s| s.bill_id)
            .collect();
    let vendors: Vec<_> = bills
        .iter()
        .filter(|b| b.state == State::Open && b.released_at.is_none())
        .map(|b| b.vendor_id)
        .collect();
    let vendors_with_credit = store::credits::vendors_with_credit(&mut cx.tx, &vendors).await?;
    let builtin = Workflow::builtin_default();
    let grouped_ids: std::collections::HashSet<Uuid> =
        store::grouped_bill_ids(&mut cx.tx, &all_ids)
            .await?
            .into_iter()
            .collect();
    let contexts: HashMap<_, _> = store::bill_list::release_context(&mut cx.tx, &open_ids)
        .await?
        .into_iter()
        .map(|(id, status, bank, card)| (id, (status, bank, card)))
        .collect();
    let live: std::collections::HashSet<_> =
        store::bill_list::payment_statuses(&mut cx.tx, &open_ids)
            .await?
            .into_iter()
            .filter(|(_, status)| super::payments::is_live(status))
            .map(|(id, _)| id)
            .collect();
    let cf_defs = super::custom_fields::load_defs(cx).await?;
    let mut out = Vec::new();
    for entry in entries {
        let bill = &entry.bill;
        let mut approval = None;
        let outside_state = super::purchase_orders::bill_outside_payment(cx, bill).await?;
        let progress = if bill.state == State::Open {
            let wf = bill
                .workflow_id
                .and_then(|id| workflows.get(&id))
                .unwrap_or(&builtin);
            let a = approvals.get(&bill.id).map_or(&[][..], Vec::as_slice);
            let p = if let Some(p) = evaluated.remove(&bill.id) {
                p
            } else {
                evaluate_with_outside(
                    cx,
                    bill,
                    wf,
                    a,
                    signals.get(&bill.id).map_or(&[][..], Vec::as_slice),
                    limits.for_vendor(bill.vendor_id),
                    super::purchase_orders::outside_payment_reason_from(&outside_state),
                )
                .await?
            };
            approval = turn(cx, &d, bill, wf, &p, a);
            Some(p)
        } else {
            None
        };
        // The separation-of-duties rule in the lists: whoever permitted a
        // PO exception can't release that bill, so it never waits on them.
        let overridden_by = match &progress {
            Some(p) if matches!(p.status, Status::AwaitingRelease { .. }) => {
                super::purchase_orders::overridden_by(cx, bill).await?
            }
            _ => None,
        };
        let release_blocked = match &progress {
            Some(p) if matches!(p.status, Status::AwaitingRelease { .. }) => {
                super::purchase_orders::release_blocked_for(cx, bill, &cx.actor.name).await?
            }
            _ => false,
        };
        let releaseable = !release_blocked
            && progress
                .as_ref()
                .is_some_and(|p| can_release(cx, &p.status));
        let (received_count, pending_amount) = arrivals
            .get(&bill.id)
            .map_or((1, None), |(count, pending)| (*count, *pending));
        let outside_payment = super::purchase_orders::bill_outside_payment_summary_from(
            &outside_state,
            live.contains(&bill.id),
        );
        let amounts = payable(cx, bill.id, bill.amount_cents).await?;
        let mut bill_json = json!(bill);
        super::custom_fields::attach_read_fields(
            &mut bill_json,
            &cf_defs,
            payvy_domain::custom_fields::EntityKind::Bill,
            &bill.custom,
            false,
        );
        let funding_state = super::purchase_orders::bill_customer_funded(cx, bill)
            .await?
            .funding_state;
        let rule_flags = progress
            .as_ref()
            .map(|p| p.flags.clone())
            .unwrap_or_default();
        let rule_pay_by = progress
            .as_ref()
            .map(|p| p.pay_by.clone())
            .unwrap_or_default();
        let rule_no_transfers = progress
            .as_ref()
            .map(|p| p.no_transfers.clone())
            .unwrap_or_default();
        let mut item = json!({ "bill": bill_json, "progress": progress.map(|p| p.status),
            "flags": rule_flags, "pay_by": rule_pay_by, "no_transfers": rule_no_transfers,
            "disputed_cents": amounts.disputed_cents, "credited_cents": amounts.credited_cents, "payable_cents": amounts.payable_cents,
            "credited_dispute": amounts.credited_dispute,
            "can_release": releaseable, "overridden_by": overridden_by,
            "received_count": received_count,
            "pending_revision_amount_cents": pending_amount,
            "vendor_has_unapplied_credit": bill.state == State::Open && bill.released_at.is_none() && vendors_with_credit.contains(&bill.vendor_id),
            "has_po_suggestion": po_suggestion_bills.contains(&bill.id),
            "grouped": grouped_ids.contains(&bill.id),
            "outside_payment": outside_payment,
            "funding_state": funding_state });
        super::custom_fields::attach_read_fields(
            &mut item,
            &cf_defs,
            payvy_domain::custom_fields::EntityKind::Bill,
            &bill.custom,
            false,
        );
        if let Some(t) = approval {
            item["approval"] = json!(t);
        }
        let context = contexts.get(&bill.id);
        item["payment_status"] = json!(context.and_then(|c| c.0.as_ref()));
        item["payment_bank"] = json!(context.and_then(|c| c.1.as_ref()));
        item["released_to_card"] = json!(context.is_some_and(|c| c.2));
        out.push(item);
    }
    Ok(out)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Get {
    pub(super) bill_id: Uuid,
}

pub async fn get(cx: &mut Cx<'_>, input: Get) -> Result<Value, CommandError> {
    detail(cx, input.bill_id).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Update {
    bill_id: Uuid,
    custom: Value,
}

/// Updates company-defined custom fields on a bill. Emits `bill.custom_changed`
/// with old and new values; a no-op is refused.
pub async fn update(cx: &mut Cx<'_>, input: Update) -> Result<Value, CommandError> {
    let bill = store::get_bill(&mut cx.tx, input.bill_id)
        .await?
        .ok_or(CommandError::NotFound("bill"))?;
    if bill.state == State::Void {
        return Err(CommandError::Conflict(
            "voided bills cannot be edited".into(),
        ));
    }
    let defs = super::custom_fields::load_defs(cx).await?;
    let outcome = super::custom_fields::validate_write(
        cx,
        &defs,
        payvy_domain::custom_fields::EntityKind::Bill,
        &bill.custom,
        Some(&input.custom),
    )?;
    if !outcome.changed {
        return Err(CommandError::Conflict("no custom fields changed".into()));
    }
    store::custom_fields::set_bill_custom(&mut cx.tx, bill.id, &outcome.merged).await?;
    cx.emit(
        "bill.custom_changed",
        bill.id,
        json!({
            "bill_id": bill.id,
            "from": outcome.before,
            "to": outcome.after,
        }),
    )
    .await?;
    detail(cx, bill.id).await
}

// ── Revised invoices ────────────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RevisionDecision {
    bill_id: Uuid,
}

/// The revision a person still has to decide for this bill, if any.
async fn pending_revision(
    cx: &mut Cx<'_>,
    bill_id: Uuid,
) -> Result<Option<store::bill_arrivals::Arrival>, CommandError> {
    Ok(store::bill_arrivals::pending_revision(&mut cx.tx, bill_id).await?)
}

pub(super) async fn payable(
    cx: &mut Cx<'_>,
    id: Uuid,
    invoiced: i64,
) -> Result<store::payables::Payable, CommandError> {
    let adjusted = match &cx.bill_inputs {
        Some(inputs) => inputs.adjusted.get(&id).cloned(),
        None => store::payables::adjusted_bills(&mut cx.tx, Some(&[id]))
            .await?
            .pop()
            .map(|(_, a)| a),
    };
    Ok(adjusted.unwrap_or_else(|| store::payables::Payable::invoiced(invoiced)))
}

pub(super) fn credit_release_reason(number: &str) -> String {
    format!("vendor credit {number} is applied to this bill; a person releases it")
}

fn money_str(cents: i64, currency: &str) -> String {
    if currency == "USD" {
        workflow::dollars(cents)
    } else {
        payvy_domain::currency::format_money(cents, currency)
    }
}

pub(super) async fn ensure_no_pending_revision(
    cx: &mut Cx<'_>,
    bill: &Bill,
) -> Result<(), CommandError> {
    if let Some(a) = pending_revision(cx, bill.id).await? {
        return Err(CommandError::Conflict(format!(
            "invoice {} was revised to {} and the bill still carries {}; \
             accept or reject the revision (bill.revision_accept / bill.revision_reject) before paying",
            bill.invoice_number,
            money_str(a.amount_cents, &a.currency),
            money_str(bill.amount_cents, &bill.currency)
        )));
    }
    Ok(())
}

async fn decide_revision(
    cx: &mut Cx<'_>,
    bill_id: Uuid,
    accept: bool,
) -> Result<Value, CommandError> {
    let (bill, _, _) = open_bill(cx, bill_id).await?;
    let arrival = pending_revision(cx, bill.id).await?.ok_or_else(|| {
        CommandError::Conflict("no revised invoice is waiting for a decision".into())
    })?;
    if accept {
        if arrival.currency != bill.currency {
            let amounts0 = payable(cx, bill.id, bill.amount_cents).await?;
            let allocated0: i64 = store::purchase_orders::allocations_for_bill(&mut cx.tx, bill.id)
                .await?
                .iter()
                .map(|a| a.amount_cents)
                .sum();
            if amounts0.disputed_cents > 0 || amounts0.credited_cents > 0 || allocated0 > 0 {
                return Err(CommandError::Conflict(format!(
                    "this revision changes the currency from {} to {}; settle the dispute, remove credit applications and reverse purchase-order allocations first, so amounts in different currencies are never netted",
                    bill.currency, arrival.currency
                )));
            }
        }
        // A dispute must stay partial: accepting an amount at or below
        // what is disputed can't stand over the dispute.
        // The dispute that reduces this bill: the open one, or one
        // already closed as written off or credited.
        let open_dispute = store::counting_for_bill(&mut cx.tx, bill.id).await?;
        let amounts = payable(cx, bill.id, bill.amount_cents).await?;
        let corrected = open_dispute.is_some()
            && arrival.amount_cents
                == rules::payable_cents(bill.amount_cents, amounts.disputed_cents, 0);
        let revised_payable = rules::payable_cents(
            arrival.amount_cents,
            if corrected { 0 } else { amounts.disputed_cents },
            amounts.credited_cents,
        );
        if amounts.credited_cents > 0 && revised_payable < 1 {
            return Err(CommandError::Conflict("the revised invoice must leave at least 1 cent payable; remove credit applications or settle the dispute first".into()));
        }
        if let Some(d) = &open_dispute
            && d.disputed_cents >= arrival.amount_cents
        {
            return Err(CommandError::Conflict(if d.status == "open" {
                format!(
                    "this bill has {} disputed, at or over the revised amount {}; close the dispute first (bill.dispute_close)",
                    workflow::dollars(d.disputed_cents),
                    workflow::dollars(arrival.amount_cents)
                )
            } else {
                format!(
                    "{} of this bill is withheld by a closed dispute, at or over the revised amount {}; reject this copy, or reject the bill",
                    workflow::dollars(d.disputed_cents),
                    workflow::dollars(arrival.amount_cents)
                )
            }));
        }
        // Q8: allocations may not exceed the bill, wherever its amount
        // changes. An override voids itself on a changed amount (its
        // fingerprint no longer matches); allocations are reversed by an
        // explicit record, never silently, so acceptance waits for that.
        let allocated: i64 = store::purchase_orders::allocations_for_bill(&mut cx.tx, bill.id)
            .await?
            .iter()
            .map(|a| a.amount_cents)
            .sum();
        if allocated > revised_payable {
            return Err(CommandError::Conflict(format!(
                "{} is allocated to purchase orders, over the revised payable amount {}; \
                 reverse the excess first (po.allocation_reverse), then accept the revision",
                workflow::dollars(allocated),
                workflow::dollars(revised_payable)
            )));
        }
        store::bill_arrivals::set_bill_amount(
            &mut cx.tx,
            cx.org,
            bill.id,
            arrival.amount_cents,
            &arrival.currency,
            &arrival.lines,
        )
        .await?;
        store::bill_arrivals::decide_arrival(
            &mut cx.tx,
            arrival.id,
            "accepted",
            &cx.actor.name,
            cx.now,
        )
        .await?;
        // A revised invoice can correct the disputed charge. Separate credit
        // memos carry forward against that invoice until a person removes them.
        if let Some(d) = &open_dispute
            && corrected
        {
            // Also one already written off or credited: the bill now
            // charges the corrected amount, so nothing is withheld
            // from it any more.
            store::close_dispute(
                &mut cx.tx,
                d.id,
                "corrected",
                d.note.as_deref(),
                &cx.actor.name,
                cx.now,
            )
            .await?;
            cx.emit(
                "bill.dispute_closed",
                bill.id,
                json!({ "bill_id": bill.id, "dispute_id": d.id, "outcome": "corrected",
                        "disputed_cents": d.disputed_cents, "closed_by": cx.actor.name,
                        "via": "bill.revision_accept" }),
            )
            .await?;
        }
        cx.emit(
            "bill.revision_accepted",
            bill.id,
            json!({ "bill_id": bill.id, "arrival_id": arrival.id,
                    "old_amount_cents": bill.amount_cents, "old_currency": bill.currency,
                    "new_amount_cents": arrival.amount_cents, "new_currency": arrival.currency }),
        )
        .await?;
    } else {
        store::bill_arrivals::decide_arrival(
            &mut cx.tx,
            arrival.id,
            "rejected",
            &cx.actor.name,
            cx.now,
        )
        .await?;
        cx.emit(
            "bill.revision_rejected",
            bill.id,
            json!({ "bill_id": bill.id, "arrival_id": arrival.id,
                    "rejected_amount_cents": arrival.amount_cents,
                    "amount_cents": bill.amount_cents }),
        )
        .await?;
    }
    detail(cx, bill.id).await
}

pub async fn revision_accept(
    cx: &mut Cx<'_>,
    input: RevisionDecision,
) -> Result<Value, CommandError> {
    decide_revision(cx, input.bill_id, true).await
}

pub async fn revision_reject(
    cx: &mut Cx<'_>,
    input: RevisionDecision,
) -> Result<Value, CommandError> {
    decide_revision(cx, input.bill_id, false).await
}

// ── Disputes ────────────────────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DisputeOpen {
    bill_id: Uuid,
    disputed_cents: i64,
    reason: String,
    /// Shown to the vendor with the amount withheld. Omit it, or leave it
    /// blank, and the vendor sees only the amount. `reason` is internal.
    #[serde(default)]
    vendor_note: Option<String>,
    evidence_document_id: Option<Uuid>,
}

/// Dispute part of a bill: the bill keeps the invoiced amount and
/// Payvy pays the rest. Person-only; opening or closing uses the
/// permission bill.approve uses (the people who sign off on bills).
pub async fn dispute(cx: &mut Cx<'_>, input: DisputeOpen) -> Result<Value, CommandError> {
    let reason = text(Some(input.reason))
        .ok_or_else(|| CommandError::Invalid("a reason is required".into()))?;
    let vendor_note = text(input.vendor_note);
    if let Some(note) = &vendor_note {
        if note.contains('\0') {
            return Err(CommandError::Invalid(
                "a vendor note cannot contain a null byte".into(),
            ));
        }
        if note.chars().count() > 4000 {
            return Err(CommandError::Invalid(
                "a vendor note is at most 4000 characters".into(),
            ));
        }
    }
    let (bill, _, progress) = open_bill(cx, input.bill_id).await?;
    if (bill.released_at.is_some() || matches!(progress.status, Status::Released { .. }))
        && !recall_card_release(cx, bill.id).await?
    {
        return Err(CommandError::Conflict(
            "this bill has already been released".into(),
        ));
    }
    let payments = store::bill_payments(&mut cx.tx, bill.id).await?;
    if payments.iter().any(|p| super::payments::is_live(&p.status)) {
        return Err(CommandError::Conflict(
            "this bill has a live payment".into(),
        ));
    }
    ensure_no_pending_revision(cx, &bill).await?;
    if let Some(doc_id) = input.evidence_document_id {
        store::get_document(&mut cx.tx, doc_id)
            .await?
            .ok_or(CommandError::NotFound("evidence document"))?;
    }
    // One dispute at a time reduces a bill, so what it pays can never
    // be withheld twice over.
    if let Some(d) = store::counting_for_bill(&mut cx.tx, bill.id).await? {
        return Err(CommandError::Conflict(if d.status == "open" {
            "this bill already has an open dispute; close it as withdrawn to change it".into()
        } else {
            format!(
                "{} of this bill was already {}; it can't be disputed again",
                workflow::dollars(d.disputed_cents),
                if d.outcome.as_deref() == Some("credited") {
                    "credited"
                } else {
                    "written off"
                }
            )
        }));
    }
    let available = payable(cx, bill.id, bill.amount_cents).await?.payable_cents;
    if !rules::dispute_is_partial(available, input.disputed_cents) {
        return Err(CommandError::Invalid(format!(
            "a dispute withholds at least a cent and less than the payable amount {}; refusing the whole invoice is bill.reject",
            workflow::dollars(available)
        )));
    }
    let dispute = store::open_dispute(
        &mut cx.tx,
        cx.org,
        bill.id,
        input.disputed_cents,
        &reason,
        vendor_note.as_deref(),
        input.evidence_document_id,
        &cx.actor.name,
        cx.now,
    )
    .await?;
    let payable_now = payable(cx, bill.id, bill.amount_cents).await?.payable_cents;
    super::purchase_orders::resize_allocations(cx, &bill, payable_now, 0, "dispute opened").await?;
    cx.emit(
        "bill.dispute_opened",
        bill.id,
        json!({ "bill_id": bill.id, "dispute_id": dispute.id,
                "invoiced_cents": bill.amount_cents, "disputed_cents": input.disputed_cents,
                "payable_cents": payable_now, "reason": reason, "vendor_note": vendor_note,
                "evidence_document_id": input.evidence_document_id, "opened_by": cx.actor.name }),
    )
    .await?;
    detail(cx, bill.id).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DisputeClose {
    dispute_id: Uuid,
    outcome: String,
    note: Option<String>,
}

pub async fn dispute_close(cx: &mut Cx<'_>, input: DisputeClose) -> Result<Value, CommandError> {
    if !["withdrawn", "corrected", "credited", "written_off"].contains(&input.outcome.as_str()) {
        return Err(CommandError::Invalid(
            "outcome is withdrawn, credited or written_off".into(),
        ));
    }
    let note = text(input.note);
    if matches!(input.outcome.as_str(), "credited" | "written_off") && note.is_none() {
        return Err(CommandError::Invalid(format!(
            "a {} dispute needs a note saying what happened",
            input.outcome
        )));
    }
    let dispute = store::lock_dispute(&mut cx.tx, input.dispute_id)
        .await?
        .ok_or(CommandError::NotFound("dispute"))?;
    if dispute.status == "closed" {
        return Err(CommandError::Conflict(
            "this dispute is already closed".into(),
        ));
    }
    let bill = store::get_bill(&mut cx.tx, dispute.bill_id)
        .await?
        .ok_or(CommandError::NotFound("bill"))?;

    // Withdrawing before payment raises what is paid again: allocations
    // grow back first (or the close refuses, clearly). Approvals are
    // untouched, exactly as when bill.revision_accept raises an amount:
    // evaluation over the restored amount re-engages any amount-gated
    // step, and approvals already given on other steps stand.
    let paid_short = bill.state == State::Paid;
    // Only accepting the corrected invoice closes a dispute as
    // corrected: that is what lowers the bill's own amount. Closed by
    // hand, the bill would go back to paying the amount in dispute.
    if input.outcome == "corrected" {
        return Err(CommandError::Invalid(
            "a dispute closes as corrected when the corrected invoice is accepted on the bill (bill.revision_accept); if the vendor agreed without sending one, close it as credited or written_off".into(),
        ));
    }
    // Released and not yet paid: the reduced amount is already on its
    // way (or promised elsewhere). Raising what the bill pays now would
    // record a payment that was never sent.
    if input.outcome == "withdrawn" && !paid_short && bill.released_at.is_some() {
        return Err(CommandError::Conflict(
            "this bill has been released at the reduced amount; withdraw the dispute once it is paid, and a bill for the rest is created".into(),
        ));
    }
    let closed = store::close_dispute(
        &mut cx.tx,
        dispute.id,
        &input.outcome,
        note.as_deref(),
        &cx.actor.name,
        cx.now,
    )
    .await?
    .ok_or(CommandError::NotFound("dispute"))?;
    if input.outcome == "withdrawn" && !paid_short {
        let target = payable(cx, bill.id, bill.amount_cents).await?.payable_cents;
        super::purchase_orders::resize_allocations(
            cx,
            &bill,
            target,
            dispute.disputed_cents,
            "dispute withdrawn",
        )
        .await?;
    }

    // Withdrawn after the bill was paid short: the remainder is a new
    // bill of its own, through the vendor's workflow like any bill. No
    // second payment is ever attached to the original bill.
    let mut remainder_bill_id = None;
    if input.outcome == "withdrawn" && paid_short {
        let created = create(
            cx,
            Create {
                vendor_id: bill.vendor_id,
                invoice_number: format!("{}-BAL", bill.invoice_number),
                invoice_date: cx.today(),
                due_date: None,
                amount_cents: dispute.disputed_cents,
                currency: Some(bill.currency.clone()),
                memo: Some(format!(
                    "Balance of invoice {} after a withdrawn dispute",
                    bill.invoice_number
                )),
                external_ref: None,
                lines: vec![],
                allow_duplicate: false,
                document_id: None,
                extraction_id: None,
                remember_account: false,
                remember_marker: None,
                review_id: None,
                po_number: None,
                service_address: bill.service_address.clone(),
                pages: None,
                expected_version: None,
                custom: None,
                skip_required_custom: true,
            },
        )
        .await?;
        let new_id = created["bill"]["id"].as_str().map(str::to_owned);
        let new_uuid = new_id
            .as_deref()
            .and_then(|s| s.parse::<Uuid>().ok())
            .ok_or_else(|| anyhow::anyhow!("the balance bill was created without an id"))?;
        // The original stays paid short: the dispute keeps reducing
        // it, and the rest is the new bill.
        store::set_dispute_remainder(&mut cx.tx, dispute.id, new_uuid).await?;
        {
            cx.emit(
                "bill.balance_created",
                new_uuid,
                json!({ "bill_id": new_uuid, "original_bill_id": bill.id,
                        "dispute_id": dispute.id, "amount_cents": dispute.disputed_cents }),
            )
            .await?;
        }
        remainder_bill_id = new_id;
    }

    cx.emit(
        "bill.dispute_closed",
        bill.id,
        json!({ "bill_id": bill.id, "dispute_id": dispute.id, "outcome": input.outcome,
                "disputed_cents": dispute.disputed_cents, "note": note,
                "closed_by": cx.actor.name, "remainder_bill_id": remainder_bill_id }),
    )
    .await?;
    let _ = closed;
    detail(cx, bill.id).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DisputesIn {
    vendor_id: Option<Uuid>,
    status: Option<String>,
    limit: Option<i64>,
}

/// Disputes across bills, for the vendor page and reporting.
pub async fn disputes(cx: &mut Cx<'_>, input: DisputesIn) -> Result<Value, CommandError> {
    let limit = input.limit.unwrap_or(100).clamp(1, 500);
    let rows =
        store::list_disputes(&mut cx.tx, input.vendor_id, input.status.as_deref(), limit).await?;
    Ok(json!({ "disputes": rows }))
}

// ── Workflow facts ──────────────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Approve {
    bill_id: Uuid,
    note: Option<String>,
}

pub async fn approve(cx: &mut Cx<'_>, input: Approve) -> Result<Value, CommandError> {
    let (bill, wf, progress) = open_bill(cx, input.bill_id).await?;
    let Status::AwaitingApproval { step_id, .. } = &progress.status else {
        return Err(CommandError::Conflict(format!(
            "this bill isn't waiting for approval; it is {}",
            status_name(&progress)
        )));
    };
    // The step's approvers and the separation-of-duties rules. The bill row
    // is locked, so two approvals of one bill can't race past this.
    let (approvals, _) = store::facts(&mut cx.tx, &[bill.id]).await?;
    let approvals: Vec<Approval> = approvals.into_iter().map(|(_, a)| a).collect();
    let d = duties(cx, &[bill.id]).await?;
    if let Some(Turn {
        refusal: Some(refusal),
        message,
        ..
    }) = turn(cx, &d, &bill, &wf, &progress, &approvals)
    {
        let message = message.unwrap_or_default();
        return Err(match refusal {
            Refusal::AlreadyApprovedStep => CommandError::Conflict(message),
            _ => CommandError::Forbidden(message),
        });
    }
    let note = text(input.note);
    if !store::insert_approval(
        &mut cx.tx,
        cx.org,
        bill.id,
        step_id,
        &cx.actor.name,
        note.as_deref(),
        cx.now,
    )
    .await?
    {
        return Err(CommandError::Conflict(format!(
            "you already approved step {step_id}"
        )));
    }
    cx.emit(
        "bill.approved",
        bill.id,
        json!({ "bill_id": bill.id, "step_id": step_id, "note": note }),
    )
    .await?;
    let out = detail(cx, bill.id).await?;
    // Queue the ledger post (approval mode): the job itself waits
    // until the bill reaches its pay step, so a held bill posts when
    // its hold is released. The approval stands either way.
    super::ledger::on_bill_progressed(cx, bill.id).await?;
    Ok(out)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SignalInput {
    bill_id: Option<Uuid>,
    external_ref: Option<String>,
    signal: String,
    note: Option<String>,
}

pub async fn signal(cx: &mut Cx<'_>, input: SignalInput) -> Result<Value, CommandError> {
    if !workflow::valid_signal(&input.signal) {
        return Err(CommandError::Invalid(
            "signal must be 1-60 characters of a-z, 0-9 or _".into(),
        ));
    }
    let bill_id = match (input.bill_id, text(input.external_ref)) {
        (Some(id), None) => id,
        (None, Some(r)) => store::bill_id_by_external_ref(&mut cx.tx, &r)
            .await?
            .ok_or(CommandError::NotFound("bill"))?,
        _ => {
            return Err(CommandError::Invalid(
                "name the bill by bill_id or external_ref (one of them)".into(),
            ));
        }
    };
    let (bill, wf, progress) = open_bill(cx, bill_id).await?;
    let (_, signals) = store::facts(&mut cx.tx, &[bill.id]).await?;
    if signals.iter().any(|(_, s)| s.key == input.signal) {
        return Err(CommandError::Conflict(format!(
            "{} was already signalled for this bill",
            input.signal
        )));
    }
    let note = text(input.note);
    store::insert_signal(
        &mut cx.tx,
        cx.org,
        bill.id,
        &input.signal,
        &cx.actor.name,
        note.as_deref(),
        cx.now,
    )
    .await?;
    // Say whether anything waits for it: a typo'd signal shouldn't look like progress.
    let used_by = wf.steps.iter().find_map(|s| match &s.kind {
        workflow::StepKind::WaitFor { signal, .. } if *signal == input.signal => Some(s.id.clone()),
        _ => None,
    });
    cx.emit(
        "bill.signalled",
        bill.id,
        json!({ "bill_id": bill.id, "signal": input.signal, "note": note }),
    )
    .await?;
    // A signal can be the last thing a workflow waits on: queue the
    // ledger post the same way an approval does.
    super::ledger::on_bill_progressed(cx, bill.id).await?;
    let mut out = detail(cx, bill.id).await?;
    out["signal_used_by_step"] = json!(used_by);
    out["was"] = json!(status_name(&progress));
    Ok(out)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Release {
    bill_id: Uuid,
    /// Release without sending a payment through the connected bank: it
    /// will be paid some other way, then marked paid.
    #[serde(default)]
    pay_elsewhere: bool,
    /// The person's choice at release not to email a remittance for this
    /// payment (absent or true sends one). Honoured when a bank payment
    /// is later reported sent, when a card charge settles the bill, and
    /// when an outside-payment declaration settles it.
    send_remittance: Option<bool>,
    /// The paying bank to send it through, overriding the one Payvy
    /// chooses (the vendor's preferred bank, else the default, else any
    /// with the vendor's accepted payee). The preview lists the choices.
    connection_id: Option<Uuid>,
}

/// The pay-step check `bill.release` runs: the bill is waiting for a
/// release, by this person. Shared with `bill.release_together` and
/// `nacha.batch_create`, so a rule added here applies to all three without
/// anyone remembering.
pub(super) fn check_pay_step(cx: &Cx<'_>, progress: &Progress) -> Result<(), CommandError> {
    match &progress.status {
        Status::AwaitingRelease { by, .. } if !by.is_empty() && !by.contains(&cx.actor.name) => {
            Err(CommandError::Forbidden(format!(
                "this bill is released by {}",
                by.join(" or ")
            )))
        }
        Status::AwaitingRelease { .. } => Ok(()),
        Status::ReadyToPay => Err(CommandError::Conflict(
            "this bill pays automatically; it needs no release".into(),
        )),
        other => Err(CommandError::Conflict(format!(
            "this bill isn't at its pay step; it is {}",
            other.name()
        ))),
    }
}

/// The rest of what `bill.release` checks before money is considered:
/// no pending revision, PO exceptions permitted or absent, and the
/// separation-of-duties rules for overrides and disputes. Shared with
/// `bill.release_together` and `nacha.batch_create`.
pub(super) async fn check_release_duties(cx: &mut Cx<'_>, bill: &Bill) -> Result<(), CommandError> {
    ensure_no_pending_revision(cx, bill).await?;
    super::purchase_orders::ensure_payable(cx, bill).await?;
    super::purchase_orders::ensure_not_overrider(cx, bill).await?;
    // Whoever opened the dispute doesn't release the bill (the same
    // separation as for an override).
    if let Some(open) = store::open_for_bill(&mut cx.tx, bill.id).await?
        && let Some(why) =
            payvy_domain::duties::dispute_release_refusal(Some(&open.opened_by), &cx.actor.name)
    {
        return Err(CommandError::Forbidden(why.into()));
    }
    Ok(())
}

/// A bank payment's route: a paying connection and the vendor's accepted
/// payee there.
pub(super) type Route = (store::BankConnection, Payee);

/// Every route a bank payment to this vendor can take (#242): each live
/// paying connection that can send payments and holds the vendor's
/// accepted payee, the vendor's preferred bank first, then the default,
/// then the rest oldest first.
pub(super) async fn bank_routes(
    cx: &mut Cx<'_>,
    vendor_id: Uuid,
) -> Result<Vec<Route>, CommandError> {
    let preferred = store::vendor_preferred_connection(&mut cx.tx, vendor_id).await?;
    let mut routes = Vec::new();
    for c in store::live_paying_connections(&mut cx.tx).await? {
        if !super::provider::Provider::of(&c)?.can(super::provider::Capability::Pay) {
            continue;
        }
        if let Some(p) = store::active_payee_on(&mut cx.tx, vendor_id, c.id).await? {
            routes.push((c, p));
        }
    }
    routes.sort_by_key(|(c, _)| Some(c.id) != preferred);
    Ok(routes)
}

/// How a route looks in a release preview: the bank and who it pays.
pub(super) fn route_view(route: &Route, preferred: Option<Uuid>) -> Value {
    let (c, p) = route;
    json!({
        "connection_id": c.id, "provider": c.provider, "account_name": c.account_name,
        "provider_name": super::provider::Provider::of(c).map(|x| x.name()).unwrap_or_default(),
        "is_default": c.is_default, "is_preferred": preferred == Some(c.id),
        "payee": { "id": p.id, "recipient_name": p.recipient_name, "method": p.method,
                   "destination": p.destination },
    })
}

/// Where a bank release of this bill goes: the bank `named` (an override,
/// which must hold the vendor's accepted payee), else the first route of
/// [`bank_routes`], with every route for the preview. None when no paying
/// bank is connected at all. Shared with `bill.release_together`.
async fn bank_target(
    cx: &mut Cx<'_>,
    bill: &Bill,
    named: Option<Uuid>,
) -> Result<Option<(Route, Vec<Route>)>, CommandError> {
    let all = store::live_paying_connections(&mut cx.tx).await?;
    if all.is_empty() {
        return Ok(None);
    }
    let vendor = store::get_vendor(&mut cx.tx, bill.vendor_id)
        .await?
        .ok_or(CommandError::NotFound("vendor"))?;
    let routes = bank_routes(cx, bill.vendor_id).await?;
    if let Some(id) = named {
        let c = all.iter().find(|c| c.id == id).ok_or_else(|| {
            CommandError::Conflict(
                "that bank connection is disconnected or isn't a paying bank; bank.get lists the live ones".into(),
            )
        })?;
        super::provider::require(c, super::provider::Capability::Pay)?;
        let route = routes
            .iter()
            .find(|(r, _)| r.id == id)
            .cloned()
            .ok_or_else(|| {
                CommandError::Conflict(format!(
                    "{} has no accepted payee at {} yet: choose another bank, or propose one there with vendor.propose_payee and have a person accept it",
                    vendor.name, c.account_name
                ))
            })?;
        return Ok(Some((route, routes)));
    }
    if let Some(first) = routes.first().cloned() {
        return Ok(Some((first, routes)));
    }
    // Nowhere to send it: explain with the bank it would have gone
    // through (the preferred one, else one holding the vendor's accepted
    // payee but unable to send, such as Ramp in setup or NACHA, else the
    // default, else the oldest).
    let preferred = store::vendor_preferred_connection(&mut cx.tx, bill.vendor_id).await?;
    let holding = store::active_payees(&mut cx.tx, bill.vendor_id)
        .await?
        .first()
        .map(|p| p.connection_id);
    let target = all
        .iter()
        .find(|c| Some(c.id) == preferred)
        .or_else(|| all.iter().find(|c| Some(c.id) == holding))
        .unwrap_or(&all[0]);
    // A bank that can't send a payment (Ramp in setup, NACHA's exported
    // batches) is refused here, in the one place both bill.release and
    // bill.release_together ask where a bank payment would go.
    super::provider::require(target, super::provider::Capability::Pay)?;
    Err(CommandError::Conflict(format!(
        "{} has no payee at {} yet: propose one with vendor.propose_payee and have a person \
         accept it, or release with pay_elsewhere: true to pay outside Payvy",
        vendor.name,
        if all.len() > 1 {
            "any of the company's paying banks".to_owned()
        } else {
            target.account_name.clone()
        }
    )))
}

async fn credit_warnings(
    cx: &mut Cx<'_>,
    vendor: Uuid,
    currency: &str,
) -> Result<Vec<Value>, CommandError> {
    let available: Vec<_> = store::credits::available(&mut cx.tx, vendor)
        .await?
        .into_iter()
        .filter(|c| c.currency == currency)
        .collect();
    if available.is_empty() {
        return Ok(Vec::new());
    }
    let warning = |amount: i64, numbers: Vec<&str>| {
        json!({
            "kind": "unapplied_vendor_credit", "amount_cents": amount, "credit_numbers": numbers
        })
    };
    match store::credits::total(&available) {
        Ok(total) => Ok(vec![warning(
            total,
            available.iter().map(|c| c.credit_number.as_str()).collect(),
        )]),
        // Each individual memo fits in cents. Even an unrepresentable vendor
        // total must not prevent someone from previewing and releasing a bill.
        Err(_) => Ok(available
            .iter()
            .map(|c| warning(c.remaining_cents, vec![&c.credit_number]))
            .collect()),
    }
}

/// Where auto-pay may send a vendor's payment (#242).
pub(super) enum AutoRoute {
    /// Through this bank, to this payee.
    Go(Box<Route>),
    /// The vendor's accepted payee is only at another bank: a person
    /// releases it (the reason says why).
    Hold(String),
    /// Nowhere to pay it: why.
    Nowhere(CommandError),
}

/// Auto-pay uses the vendor's preferred bank when it holds the vendor's
/// accepted payee, else the default bank when it does, and never another
/// bank on its own: choosing a different bank is a person's call.
pub(super) async fn auto_pay_route(
    cx: &mut Cx<'_>,
    vendor_id: Uuid,
    vendor_name: &str,
) -> Result<AutoRoute, CommandError> {
    use super::provider::{Capability, Provider};
    let preferred = match store::vendor_preferred_connection(&mut cx.tx, vendor_id).await? {
        Some(id) => store::live_paying_connection_by_id(&mut cx.tx, id).await?,
        None => None,
    };
    let default = store::default_paying_connection(&mut cx.tx).await?;
    for c in preferred.iter().chain(default.iter()) {
        if Provider::of(c)?.can(Capability::Pay)
            && let Some(p) = store::active_payee_on(&mut cx.tx, vendor_id, c.id).await?
        {
            return Ok(AutoRoute::Go(Box::new((c.clone(), p))));
        }
    }
    if let Some((other, _)) = bank_routes(cx, vendor_id).await?.first() {
        return Ok(AutoRoute::Hold(format!(
            "{vendor_name}'s accepted payee is at {}, not at its preferred or the default bank; auto-pay never switches banks, so a person releases it",
            other.account_name
        )));
    }
    let all = store::live_paying_connections(&mut cx.tx).await?;
    let Some(target) = preferred.or(default).or(all.into_iter().next()) else {
        return Ok(AutoRoute::Nowhere(CommandError::Conflict(
            "no paying bank is connected: pay it outside Payvy, then record it with bill.mark_paid"
                .into(),
        )));
    };
    if let Err(e) = super::provider::require(&target, Capability::Pay) {
        return Ok(AutoRoute::Nowhere(e));
    }
    Ok(AutoRoute::Nowhere(CommandError::Conflict(format!(
        "{vendor_name} has no accepted payee at {} yet, so it can't be paid automatically",
        target.account_name
    ))))
}

/// The reason an automatic pay step waits for a person because the only
/// accepted payee is at a bank auto-pay may not use; None otherwise (also
/// with a single paying bank, where it can't happen). Lists preload it for
/// every vendor at once (`cx.auto_pay_holds`).
async fn auto_pay_hold(cx: &mut Cx<'_>, vendor_id: Uuid) -> Result<Option<String>, CommandError> {
    if let Some(reason) = cx.auto_pay_holds.as_ref().and_then(|h| h.get(&vendor_id)) {
        return Ok(reason.clone());
    }
    Ok(auto_pay_holds(cx, &[vendor_id])
        .await?
        .remove(&vendor_id)
        .flatten())
}

/// auto_pay_hold for many vendors in a fixed number of statements: the
/// paying banks, then (only with two or more) the vendors' preferred banks
/// and accepted payees. The same rule as auto_pay_route: the preferred bank,
/// then the default, when it can pay and holds the vendor's payee, else a
/// hold naming the first other bank that does.
pub(super) async fn auto_pay_holds(
    cx: &mut Cx<'_>,
    vendor_ids: &[Uuid],
) -> Result<HashMap<Uuid, Option<String>>, CommandError> {
    use super::provider::{Capability, Provider};
    let mut out: HashMap<Uuid, Option<String>> = vendor_ids.iter().map(|id| (*id, None)).collect();
    let banks = store::live_paying_connections(&mut cx.tx).await?;
    if banks.len() < 2 || vendor_ids.is_empty() {
        return Ok(out);
    }
    let mut can_pay = std::collections::HashSet::new();
    for c in &banks {
        if Provider::of(c)?.can(Capability::Pay) {
            can_pay.insert(c.id);
        }
    }
    let mut payees: HashMap<Uuid, std::collections::HashSet<Uuid>> = HashMap::new();
    for (vendor, connection) in store::active_payee_connections(&mut cx.tx, vendor_ids).await? {
        payees.entry(vendor).or_default().insert(connection);
    }
    let default = banks.iter().find(|c| c.is_default).map(|c| c.id);
    for (vendor, name, preferred) in
        store::vendors_preferred_connections(&mut cx.tx, vendor_ids).await?
    {
        let here = payees.get(&vendor);
        let usable = |id: Uuid| can_pay.contains(&id) && here.is_some_and(|p| p.contains(&id));
        let preferred = preferred.filter(|id| banks.iter().any(|c| c.id == *id));
        if preferred.into_iter().chain(default).any(usable) {
            continue;
        }
        if let Some(other) = banks.iter().find(|c| usable(c.id)) {
            out.insert(
                vendor,
                Some(format!(
                    "{name}'s accepted payee is at {}, not at its preferred or the default bank; auto-pay never switches banks, so a person releases it",
                    other.account_name
                )),
            );
        }
    }
    Ok(out)
}

pub async fn release(cx: &mut Cx<'_>, input: Release) -> Result<Value, CommandError> {
    // Acquire the outside-payment advisory lock before locking the bill row
    // so lock order is always: outside_payments lock -> declaration/PO -> bill.
    store::purchase_orders::lock_outside_payments(&mut cx.tx, cx.org).await?;
    let (bill, _, progress) = open_bill(cx, input.bill_id).await?;
    check_pay_step(cx, &progress)?;
    check_release_duties(cx, &bill).await?;
    let no_transfer_rule = progress.no_transfers.first().cloned();
    // With a paying bank connected, a release pays through it, to the payee a
    // person accepted for this vendor. With no paying bank — Rho connected
    // or none — a release records that it will be paid elsewhere, exactly
    // as it did before Rho existed. A vendor with a card on file charges it
    // itself: the release sends nothing, and the charge marks the bill paid.
    // A rule's `no_transfer` action also sends no transfer: the bill is paid
    // elsewhere and a person marks it paid.
    let connected = !store::live_paying_connections(&mut cx.tx).await?.is_empty();
    if input.connection_id.is_some() && input.pay_elsewhere {
        return Err(CommandError::Invalid(
            "connection_id chooses the bank a payment goes through; pay_elsewhere sends none"
                .into(),
        ));
    }
    if let Some(nt) = &no_transfer_rule
        && input.connection_id.is_some()
    {
        return Err(CommandError::Conflict(format!(
            "rule {} sets no_transfer ({}); no bank transfer is sent",
            nt.rule, nt.reason
        )));
    }
    let effective_pay_elsewhere = input.pay_elsewhere || no_transfer_rule.is_some();
    let card = match super::cards::resolve_bill(cx, &bill).await? {
        super::cards::Resolved::One(k) if no_transfer_rule.is_none() => Some(k),
        super::cards::Resolved::One(_) => None,
        super::cards::Resolved::Ambiguous(_) if effective_pay_elsewhere => None,
        super::cards::Resolved::Ambiguous(_) => {
            let why = super::cards::card_conflict(cx, &bill)
                .await?
                .unwrap_or_else(|| {
                    "several cards are scoped to this bill's purchase orders".into()
                });
            return Err(CommandError::Conflict(format!(
                "{why}; release it with pay_elsewhere: true to pay it another way, or scope the cards or change the bill's allocation so one card applies; nothing was sent"
            )));
        }
        super::cards::Resolved::None => None,
    };
    let (outside_decl, outside_warning) = match super::purchase_orders::bill_outside_payment(
        cx, &bill,
    )
    .await?
    {
        super::purchase_orders::BillOutsidePayment::Paired {
            po_number,
            declaration,
            effective: false,
        } => {
            return Err(CommandError::Conflict(format!(
                "this bill is paired with an unconfirmed outside-payment declaration ({}) on PO {}; confirm or withdraw the declaration before releasing",
                declaration.id, po_number
            )));
        }
        super::purchase_orders::BillOutsidePayment::Paired {
            po_number,
            declaration,
            effective: true,
        } => (Some((po_number, declaration)), None),
        super::purchase_orders::BillOutsidePayment::Ambiguous {
            po_number,
            declarations,
        } => (
            None,
            Some(super::purchase_orders::outside_payment_ambiguous_warning(
                &po_number,
                declarations.len(),
            )),
        ),
        _ => (None, None),
    };
    if let Some(k) = &card
        && !effective_pay_elsewhere
        && outside_decl.is_none()
        && k.funding == "per_bill"
    {
        super::cards::limits::release_checks(cx, &bill, false).await?;
        super::cards::refresh_for_release(cx, k.id).await?;
    }
    if !effective_pay_elsewhere && outside_decl.is_none() && (connected || card.is_some()) {
        payments::require_usd_bill(&bill)?;
    }
    let target = match (connected, effective_pay_elsewhere, &card, &outside_decl) {
        (true, false, None, None) => {
            // A new payment through the bank needs the plan; releasing to pay
            // elsewhere doesn't.
            cx.require(crate::entitlements::Need::Payments).await?;
            bank_target(cx, &bill, input.connection_id).await?
        }
        _ => None,
    };
    if input.connection_id.is_some() && target.is_none() {
        return Err(CommandError::Conflict(
            "this release sends no bank payment (a card on file or an outside-payment declaration pays it), so there is no bank to choose".into(),
        ));
    }
    let preferred = store::vendor_preferred_connection(&mut cx.tx, bill.vendor_id).await?;
    let choices: Vec<Value> = target
        .as_ref()
        .map(|(_, all)| all.iter().map(|r| route_view(r, preferred)).collect())
        .unwrap_or_default();
    let pays_through = target.as_ref().map(|(r, _)| route_view(r, preferred));
    let pay = target.map(|(r, _)| r);
    store::release_bill(&mut cx.tx, bill.id, &cx.actor.name, cx.now).await?;
    let release_payable = payable(cx, bill.id, bill.amount_cents).await?.payable_cents;
    let mut plan = pay
        .as_ref()
        .map(|(c, p)| payments::plan_for(c, p, release_payable));
    if let (Some((c, p)), Some(plan)) = (&pay, plan.as_mut())
        && let Some(checked) = payments::check_destination(cx, c, p, release_payable).await?
    {
        plan["checked"] = checked;
    }
    let card_plan = match card
        .as_ref()
        .filter(|_| !effective_pay_elsewhere && outside_decl.is_none())
    {
        Some(k) => Some(super::cards::limits::release_plan(cx, k, &bill, false).await?),
        None => None,
    };
    let outside_plan = outside_decl
        .as_ref()
        .map(|(po_number, d)| super::purchase_orders::outside_payment_plan(po_number, d, true));
    cx.emit(
        "bill.released",
        bill.id,
        json!({ "bill_id": bill.id, "amount_cents": bill.amount_cents, "payment": plan,
                "card": card_plan, "outside_declaration": outside_plan, "no_transfer": no_transfer_rule }),
    )
    .await?;
    let suppressed = match input.send_remittance {
        Some(false) if !cx.preview => Some(cx.actor.name.as_str()),
        _ => None,
    };
    if !cx.preview {
        // Kept on the bill too, for a card charge that pairs later.
        store::set_bill_remittance_suppression(&mut cx.tx, bill.id, suppressed).await?;
    }
    if let Some((c, payee)) = &pay
        && !cx.preview
    {
        // The bank is asked only on commit; the preview shows the plan.
        payments::submit(cx, &bill, c, payee, payments::Authority::Person, suppressed).await?;
    }
    // Outside-payment declaration is effective: paid now.
    if let Some((po_number, decl)) = &outside_decl
        && !settle_by_declaration(cx, bill.id, decl, suppressed).await?
    {
        return Err(CommandError::Conflict(format!(
            "outside-payment declaration ({}) on PO {} could not settle this bill; nothing was released",
            decl.id, po_number
        )));
    }
    // Charged before it was released: paid now.
    if card_plan.is_some() {
        if let Some(by) = suppressed
            && let Some(charge) = store::cards::charge_for_bill(&mut cx.tx, bill.id).await?
        {
            store::cards::set_charge_remittance_suppression(&mut cx.tx, charge.id, Some(by))
                .await?;
        }
        super::cards::settle_bill(cx, bill.id).await?;
    }
    let mut out = detail(cx, bill.id).await?;
    if cx.preview {
        out["warnings"] = json!(credit_warnings(cx, bill.vendor_id, &bill.currency).await?);
    }
    out["payment_plan"] = json!(plan);
    out["pays_through"] = json!(pays_through);
    out["bank_choices"] = json!(choices);
    out["card_plan"] = json!(card_plan);
    out["outside_declaration_plan"] = json!(outside_plan);
    out["outside_declaration_warning"] = json!(outside_warning);
    out["no_transfer"] = json!(no_transfer_rule);
    if outside_plan.is_some() {
        out["next"] =
            json!("marked paid per the outside-payment declaration; no bank transfer was sent");
    } else if let Some(nt) = &no_transfer_rule {
        out["next"] = json!(format!(
            "rule {} sends no bank transfer ({}); pay it elsewhere, then record it with bill.mark_paid",
            nt.rule, nt.reason
        ));
    } else if card_plan.is_some() {
        out["next"] = json!(
            "the vendor charges the card on file; Payvy marks the bill paid when the charge posts"
        );
    } else if pay.is_none() {
        out["next"] = json!("pay it outside Payvy, then record it with bill.mark_paid");
    }
    Ok(out)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReleaseTogether {
    bill_ids: Vec<Uuid>,
    /// The person's choice not to email a remittance for this payment
    /// (absent or true sends one), for the whole group.
    send_remittance: Option<bool>,
    /// The paying bank for the whole group, overriding the one Payvy
    /// chooses. A group always goes through one bank.
    connection_id: Option<Uuid>,
}

/// Names the bill a refusal is about, keeping the refusal's kind.
pub(super) fn named_refusal(bill: &Bill, e: CommandError) -> CommandError {
    let name = format!("bill {} ({})", bill.invoice_number, bill.id);
    match e {
        CommandError::Conflict(m) => CommandError::Conflict(format!("{name}: {m}")),
        CommandError::Forbidden(m) => CommandError::Forbidden(format!("{name}: {m}")),
        other => other,
    }
}

/// Checks shared by multi-bill bank payments (`bill.release_together` and
/// `nacha.batch_create`): release duties, no card on file, no paired or
/// ambiguous outside-payment declaration, customer funding satisfied, and
/// no live payment already in flight.
pub(super) async fn check_multi_bill_bank_release(
    cx: &mut Cx<'_>,
    bill: &Bill,
) -> Result<(), CommandError> {
    check_release_duties(cx, bill)
        .await
        .map_err(|e| named_refusal(bill, e))?;
    match super::cards::resolve_bill(cx, bill).await? {
        super::cards::Resolved::None => {}
        _ => {
            return Err(CommandError::Conflict(format!(
                "bill {} ({}) resolves to a card on file; release it on its own",
                bill.invoice_number, bill.id
            )));
        }
    }
    match super::purchase_orders::bill_outside_payment(cx, bill).await? {
        super::purchase_orders::BillOutsidePayment::Paired { po_number, .. } => {
            return Err(CommandError::Conflict(format!(
                "bill {} ({}) is paired with an outside-payment declaration on PO {po_number}; release it on its own",
                bill.invoice_number, bill.id
            )));
        }
        super::purchase_orders::BillOutsidePayment::Ambiguous { po_number, .. } => {
            return Err(CommandError::Conflict(format!(
                "bill {} ({}) may be covered by an outside-payment declaration on PO {po_number}; release it on its own",
                bill.invoice_number, bill.id
            )));
        }
        _ => {}
    }
    if let Some(reason) = super::purchase_orders::funding_block_reason(cx, bill).await? {
        return Err(named_refusal(bill, CommandError::Conflict(reason)));
    }
    let multi_payable = payable(cx, bill.id, bill.amount_cents).await?.payable_cents;
    super::rules::check_payment_gate(cx, bill, multi_payable, false)
        .await
        .map_err(|e| named_refusal(bill, e))?;
    let earlier = store::bill_payments(&mut cx.tx, bill.id).await?;
    if let Some(live) = earlier.iter().find(|p| payments::is_live(&p.status)) {
        return Err(CommandError::Conflict(format!(
            "payment {} for bill {} ({}) is already {}",
            live.id, bill.invoice_number, bill.id, live.status
        )));
    }
    Ok(())
}

/// Release several bills to one vendor as ONE bank payment for the sum
/// of their payable amounts. All or nothing: every bill runs the same
/// checks `bill.release` runs (shared, not copied — `check_pay_step`,
/// `check_release_duties`, `bank_target`), plus the grouping refusals
/// (a card on file, an outside-payment declaration paired or ambiguous,
/// a live payment). Bills are locked in sorted id order under the
/// outside-payment advisory lock, so two overlapping calls cannot
/// deadlock; the loser then sees the winner's live payment and refuses.
pub async fn release_together(
    cx: &mut Cx<'_>,
    input: ReleaseTogether,
) -> Result<Value, CommandError> {
    let mut ids = input.bill_ids.clone();
    ids.sort_unstable();
    if ids.len() < 2 || ids.len() > 50 {
        return Err(CommandError::Invalid(
            "release together takes 2 to 50 bills".into(),
        ));
    }
    if ids.windows(2).any(|w| w[0] == w[1]) {
        return Err(CommandError::Invalid("bill_ids must be distinct".into()));
    }
    // The same first lock bill.release takes.
    store::purchase_orders::lock_outside_payments(&mut cx.tx, cx.org).await?;
    // One payment needs the plan, once.
    cx.require(crate::entitlements::Need::Payments).await?;

    let mut bills: Vec<Bill> = Vec::new();
    for id in &ids {
        let (bill, _, progress) = open_bill(cx, *id).await?;
        check_pay_step(cx, &progress).map_err(|e| named_refusal(&bill, e))?;
        bills.push(bill);
    }
    let vendor_id = bills[0].vendor_id;
    for bill in &bills {
        if bill.vendor_id != vendor_id {
            return Err(CommandError::Conflict(format!(
                "bill {} ({}) is for a different vendor; pay together is one payment to one vendor",
                bill.invoice_number, bill.id
            )));
        }
    }
    if bills.iter().any(|b| b.currency != bills[0].currency) {
        return Err(CommandError::Conflict(
            "these bills are in different currencies and can't be paid as one payment; release them separately".into(),
        ));
    }
    if let Some(b) = bills.first() {
        payments::require_usd_bill(b).map_err(|e| named_refusal(b, e))?;
    }
    // One payment goes through one bank (#242). The group's bank is chosen
    // once, from the first bill (the person's override, else the vendor's
    // preferred bank, else the default, else any with its payee), and
    // every other bill is held to it: a bill that would go elsewhere is
    // refused, never split into a second payment.
    let mut target: Option<Route> = None;
    let mut choices: Vec<Route> = Vec::new();
    for bill in &bills {
        check_multi_bill_bank_release(cx, bill).await?;
        let named = input.connection_id.or(target.as_ref().map(|(c, _)| c.id));
        let this = bank_target(cx, bill, named)
            .await
            .map_err(|e| named_refusal(bill, e))?;
        match (&target, this) {
            (None, Some((route, all))) => {
                target = Some(route);
                choices = all;
            }
            (Some((c1, p1)), Some(((c2, p2), _))) if c1.id == c2.id && p1.id == p2.id => {}
            (Some((c1, _)), Some(_)) => {
                return Err(CommandError::Conflict(format!(
                    "bill {} ({}) would go to a different payee or through a bank other than {}; pay together is one payment through one bank: release it on its own",
                    bill.invoice_number, bill.id, c1.account_name
                )));
            }
            (_, None) => {
                return Err(CommandError::Conflict(format!(
                    "bill {} ({}): no paying bank is connected",
                    bill.invoice_number, bill.id
                )));
            }
        }
    }
    let Some((connection, payee)) = target else {
        return Err(CommandError::Conflict("no paying bank is connected".into()));
    };
    let preferred = store::vendor_preferred_connection(&mut cx.tx, vendor_id).await?;
    let pays_through = route_view(&(connection.clone(), payee.clone()), preferred);
    let bank_choices: Vec<Value> = choices.iter().map(|r| route_view(r, preferred)).collect();

    // Release each bill exactly as bill.release records it, with the
    // payment block showing the group's plan and the other bills.
    let mut payables: Vec<payvy_domain::Cents> = Vec::new();
    for bill in &bills {
        payables.push(payable(cx, bill.id, bill.amount_cents).await?.payable_cents);
    }
    let total: payvy_domain::Cents = payables.iter().sum();
    let mut plan = payments::plan_for(&connection, &payee, total);
    if let Some(checked) = payments::check_destination(cx, &connection, &payee, total).await? {
        plan["checked"] = checked;
    }
    let suppressed = match input.send_remittance {
        Some(false) if !cx.preview => Some(cx.actor.name.as_str()),
        _ => None,
    };
    let summaries: Vec<Value> = bills
        .iter()
        .zip(&payables)
        .map(|(b, p)| {
            json!({ "bill_id": b.id, "invoice_number": b.invoice_number, "amount_cents": p })
        })
        .collect();
    if cx.preview {
        return Ok(json!({
            "payment": plan,
            "pays_through": pays_through,
            "bank_choices": bank_choices,
            "bills": summaries,
            "group": null,
            "warnings": credit_warnings(cx, vendor_id, &bills[0].currency).await?,
            "next": "one payment for the total; the bank is asked once, on commit",
        }));
    }
    for bill in bills.iter() {
        store::release_bill(&mut cx.tx, bill.id, &cx.actor.name, cx.now).await?;
        let others: Vec<Uuid> = ids.iter().filter(|id| **id != bill.id).copied().collect();
        let mut payment = plan.clone();
        payment["together_with"] = json!(others);
        cx.emit(
            "bill.released",
            bill.id,
            json!({ "bill_id": bill.id, "amount_cents": bill.amount_cents, "payment": payment }),
        )
        .await?;
    }
    let group = payments::submit_group(cx, &bills, &connection, &payee, suppressed).await?;
    Ok(json!({
        "payment": plan,
        "pays_through": pays_through,
        "bills": summaries,
        "group": group,
        "next": "one payment for the total was sent to the bank",
    }))
}

/// Marks a released bill paid by an effective outside-payment declaration.
/// Returns whether it did. Never marks a bill paid while a bank payment is
/// live (in flight or sent).
pub(super) async fn settle_by_declaration(
    cx: &mut Cx<'_>,
    bill_id: Uuid,
    decl: &store::purchase_orders::OutsidePayment,
    suppressed_by: Option<&str>,
) -> Result<bool, CommandError> {
    if decl.bill_id.is_some() || decl.status == "withdrawn" {
        return Ok(false);
    }
    let bill = store::get_bill(&mut cx.tx, bill_id)
        .await?
        .ok_or(CommandError::NotFound("bill"))?;
    // The declaration settles what the bill will pay, not the invoice.
    let payable_now = payable(cx, bill.id, bill.amount_cents).await?.payable_cents;
    if bill.state != State::Open || payable_now != decl.amount_cents {
        return Ok(false);
    }
    if !super::purchase_orders::is_outside_payment_effective(cx, &bill, decl).await? {
        return Ok(false);
    }
    let (bill, _, progress) = open_bill(cx, bill_id).await?;
    if !matches!(progress.status, Status::Released { .. }) {
        return Ok(false);
    }
    let payments = store::bill_payments(&mut cx.tx, bill.id).await?;
    if payments.iter().any(|p| payments::is_live(&p.status)) {
        // A bank transfer is going or went too: a person sorts out which paid it.
        return Ok(false);
    }
    let paid_on = decl.paid_on.max(bill.invoice_date);
    // bill.mark_paid and ledger bank maps accept ach, check, wire, card, other;
    // map cash declarations to "other" on the bill while keeping "cash" on the declaration.
    let bill_method = if decl.method == "cash" {
        "other"
    } else {
        decl.method.as_str()
    };
    store::mark_paid(
        &mut cx.tx,
        bill.id,
        paid_on,
        bill_method,
        decl.reference.as_deref(),
    )
    .await?;
    store::purchase_orders::set_outside_payment_bill(&mut cx.tx, decl.id, bill.id).await?;
    let store::payables::Payable {
        disputed_cents,
        credited_cents,
        payable_cents,
        ..
    } = payable(cx, bill.id, bill.amount_cents).await?;
    cx.emit(
        "bill.paid",
        bill.id,
        json!({
            "bill_id": bill.id,
            "amount_cents": payable_cents,
            "invoiced_cents": bill.amount_cents,
            "disputed_cents": disputed_cents, "credited_cents": credited_cents,
            "paid_on": paid_on,
            "method": bill_method,
            "declared_method": decl.method,
            "reference": decl.reference,
            "via": "declaration",
            "declaration_id": decl.id,
        }),
    )
    .await?;
    super::ledger::on_outside_payment(
        cx,
        &bill,
        bill.id,
        bill_method,
        paid_on,
        decl.reference.as_deref(),
    )
    .await?;
    super::remittances::enqueue(cx, &bill, "outside", decl.id, None, None, suppressed_by).await?;
    Ok(true)
}

/// Marks paid every cleared bill that this posted card charge pays (one bill
/// or several), returning how many bills were marked paid in this call. Any
/// bill not yet cleared waits: the vendor charged before anyone approved it,
/// which a person sees on the charge. Once every bill on the charge is paid,
/// one remittance is queued for the whole charge.
pub(super) async fn settle_by_card(
    cx: &mut Cx<'_>,
    charge: &store::cards::CardCharge,
) -> Result<usize, CommandError> {
    if !charge.is_matched() || charge.status != "posted" {
        return Ok(0);
    }
    let card_is_per_bill = store::cards::vendor_card(&mut cx.tx, charge.vendor_card_id)
        .await?
        .is_some_and(|k| k.funding == "per_bill");
    let mut paid_count = 0;
    let mut all_paid = true;
    let mut anchor: Option<store::Bill> = None;
    for cb in &charge.bills {
        let bill = store::get_bill(&mut cx.tx, cb.bill_id)
            .await?
            .ok_or(CommandError::NotFound("bill"))?;
        if bill.state == State::Paid {
            if anchor.is_none() {
                anchor = Some(bill);
            }
            continue;
        }
        if bill.currency != "USD" || bill.state != State::Open {
            all_paid = false;
            continue;
        }
        // Matched while pending or before release and payable changed: a person looks.
        let payable_now = payable(cx, bill.id, bill.amount_cents).await?.payable_cents;
        if payable_now != cb.amount_cents {
            all_paid = false;
            continue;
        }
        let (bill, _, progress) = open_bill(cx, cb.bill_id).await?;
        if !matches!(
            progress.status,
            Status::Released { .. } | Status::ReadyToPay
        ) {
            all_paid = false;
            continue;
        }
        if bill.released_at.is_none() && card_is_per_bill {
            // Even an automatic workflow must authorize the release before a charge
            // can pay it or be added back to the card's rolling limit.
            all_paid = false;
            continue;
        }
        let payments = store::bill_payments(&mut cx.tx, bill.id).await?;
        if payments.iter().any(|p| payments::is_live(&p.status)) {
            // A transfer is going or went too: a person sorts out which paid it.
            all_paid = false;
            continue;
        }
        let paid_on = cx
            .date_of(charge.posted_at.unwrap_or(charge.charged_at))
            .max(bill.invoice_date);
        store::mark_paid(
            &mut cx.tx,
            bill.id,
            paid_on,
            "card",
            Some(&charge.transaction_id),
        )
        .await?;
        let store::payables::Payable {
            disputed_cents,
            credited_cents,
            payable_cents,
            ..
        } = payable(cx, bill.id, bill.amount_cents).await?;
        let mut paid = json!({ "bill_id": bill.id, "amount_cents": payable_cents, "invoiced_cents": bill.amount_cents,
                "disputed_cents": disputed_cents, "credited_cents": credited_cents, "paid_on": paid_on,
                "method": "card", "reference": charge.transaction_id, "via": "card",
                "charge_id": charge.id, "card": format!("••{}", charge.last_four) });
        // A corrected charge can settle this bill again, even on the same date.
        let ledger_payment_id = if credited_cents > 0 {
            let id = Uuid::new_v4();
            paid["ledger_payment_id"] = json!(id);
            id
        } else {
            bill.id
        };
        cx.emit_as(super::cards::MATCHER, "bill.paid", bill.id, paid)
            .await?;
        super::ledger::on_outside_payment(
            cx,
            &bill,
            ledger_payment_id,
            "card",
            paid_on,
            Some(&charge.transaction_id),
        )
        .await?;
        if anchor.is_none() {
            anchor = Some(bill);
        }
        paid_count += 1;
    }
    if paid_count > 0
        && all_paid
        && let Some(anchor_bill) = anchor
    {
        let suppressed =
            match store::cards::charge_remittance_suppression(&mut cx.tx, charge.id).await? {
                Some(by) => Some(by),
                None if charge.bills.len() == 1 => {
                    store::bill_remittance_suppression(&mut cx.tx, anchor_bill.id).await?
                }
                None => {
                    // For a multi-bill charge, suppress via bill-level choice only if
                    // every bill in the charge had remittances suppressed at release.
                    let mut first: Option<String> = None;
                    let mut all_suppressed = true;
                    for cb in &charge.bills {
                        match store::bill_remittance_suppression(&mut cx.tx, cb.bill_id).await? {
                            Some(by) => {
                                if first.is_none() {
                                    first = Some(by);
                                }
                            }
                            None => {
                                all_suppressed = false;
                                break;
                            }
                        }
                    }
                    if all_suppressed { first } else { None }
                }
            };
        super::remittances::enqueue(
            cx,
            &anchor_bill,
            "card",
            charge.id,
            None,
            None,
            suppressed.as_deref(),
        )
        .await?;
    }
    Ok(paid_count)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AutoPay {
    bill_id: Uuid,
}

/// Pays a bill whose workflow pays automatically, now that it has reached
/// that step. The authority is the workflow a person accepted, not the
/// caller, so anyone may run it (the payment worker does, as `workflow`);
/// it pays only through Mercury, only to the vendor's accepted payee, under
/// the same idempotency rule as a release. A payment that doesn't go sends
/// the bill to a person (`release_by_person`); it is never retried here.
/// A bill over the auto-pay limit is never ready to pay (it waits for a
/// release), and the limit is checked again, under its lock, as the payment
/// is sent.
pub async fn auto_pay(cx: &mut Cx<'_>, input: AutoPay) -> Result<Value, CommandError> {
    store::purchase_orders::lock_outside_payments(&mut cx.tx, cx.org).await?;
    let (bill, _, progress) = open_bill(cx, input.bill_id).await?;
    payments::require_usd_bill(&bill)?;
    if progress.status != Status::ReadyToPay {
        let why = match &progress.status {
            Status::AwaitingRelease {
                reason: Some(r), ..
            } => format!(" ({r}; a person releases it)"),
            _ => String::new(),
        };
        return Err(CommandError::Conflict(format!(
            "this bill doesn't pay automatically now; it is {}{why}",
            status_name(&progress)
        )));
    }
    // Re-check pinned rules under the payment advisory lock so concurrent
    // payments or clock changes are always honoured before releasing.
    let auto_payable_check = payable(cx, bill.id, bill.amount_cents).await?.payable_cents;
    super::rules::check_payment_gate(cx, &bill, auto_payable_check, true).await?;
    // A vendor with a card on file charges it itself: the pay step clears
    // the bill for that charge and sends nothing.
    if let super::cards::Resolved::One(card) = super::cards::resolve_bill(cx, &bill).await? {
        if card.funding == "per_bill" {
            let ready = async {
                super::cards::limits::release_checks(cx, &bill, true).await?;
                super::purchase_orders::ensure_payable(cx, &bill).await?;
                super::cards::refresh_for_release(cx, card.id).await?;
                Ok::<_, CommandError>(())
            }
            .await;
            if let Err(error) = ready {
                if cx.preview {
                    return Err(error);
                }
                store::unrelease_bill(&mut cx.tx, bill.id).await?;
                cx.emit(
                    "card.funding_failed",
                    bill.id,
                    json!({"reason":error.to_string()}),
                )
                .await?;
                return detail(cx, bill.id).await;
            }
        } else {
            payments::within_auto_pay_limit(cx, &bill).await?;
            ensure_no_pending_revision(cx, &bill).await?;
            super::purchase_orders::ensure_payable(cx, &bill).await?;
        }
        store::release_bill(&mut cx.tx, bill.id, "workflow", cx.now).await?;
        let plan = super::cards::limits::release_plan(cx, &card, &bill, true).await?;
        cx.emit(
            "bill.auto_released",
            bill.id,
            json!({ "bill_id": bill.id, "amount_cents": bill.amount_cents,
                    "workflow_id": bill.workflow_id, "payment": null, "card": plan }),
        )
        .await?;
        super::cards::settle_bill(cx, bill.id).await?;
        let mut out = detail(cx, bill.id).await?;
        out["card_plan"] = plan;
        return Ok(out);
    }
    cx.require(crate::entitlements::Need::Payments).await?;
    // Checked here as well as at sending, so a preview says it too.
    payments::within_auto_pay_limit(cx, &bill).await?;
    ensure_no_pending_revision(cx, &bill).await?;
    super::purchase_orders::ensure_payable(cx, &bill).await?;
    // The vendor's preferred bank, else the default: never another.
    let (c, payee) = match auto_pay_route(cx, bill.vendor_id, &bill.vendor_name).await? {
        AutoRoute::Go(route) => *route,
        AutoRoute::Hold(reason) => return Err(CommandError::Conflict(reason)),
        AutoRoute::Nowhere(e) => return Err(e),
    };
    store::release_bill(&mut cx.tx, bill.id, "workflow", cx.now).await?;
    let auto_payable = payable(cx, bill.id, bill.amount_cents).await?.payable_cents;
    let mut plan = payments::plan_for(&c, &payee, auto_payable);
    if let Some(checked) = payments::check_destination(cx, &c, &payee, auto_payable).await? {
        plan["checked"] = checked;
    }
    cx.emit(
        "bill.auto_released",
        bill.id,
        json!({ "bill_id": bill.id, "amount_cents": bill.amount_cents,
                "workflow_id": bill.workflow_id, "payment": plan }),
    )
    .await?;
    if !cx.preview {
        payments::submit(cx, &bill, &c, &payee, payments::Authority::Workflow, None).await?;
    }
    let mut out = detail(cx, bill.id).await?;
    out["payment_plan"] = plan;
    Ok(out)
}

/// Refuses while the bank is still working on a payment for this bill, or
/// while it sits in an exported NACHA batch awaiting bank settlement.
async fn no_open_payment(cx: &mut Cx<'_>, bill_id: Uuid) -> Result<(), CommandError> {
    let payments = store::bill_payments(&mut cx.tx, bill_id).await?;
    if let Some(p) = payments.iter().find(|p| payments::is_open(&p.status)) {
        if p.status == "exported" {
            return Err(CommandError::Conflict(format!(
                "payment {} for this bill is in an exported NACHA batch; mark the batch paid or cancel the batch first",
                p.id
            )));
        }
        return Err(CommandError::Conflict(format!(
            "payment {} for this bill is {} at the bank; wait for it, or cancel it in the bank",
            p.id, p.status
        )));
    }
    Ok(())
}

// ── Closing ─────────────────────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MarkPaid {
    bill_id: Uuid,
    paid_on: NaiveDate,
    method: String,
    reference: Option<String>,
    /// The person's choice not to email a remittance for this payment
    /// (absent or true sends one).
    send_remittance: Option<bool>,
}

pub async fn mark_paid(cx: &mut Cx<'_>, input: MarkPaid) -> Result<Value, CommandError> {
    // Choosing whether a remittance is emailed is a person's choice;
    // an agent may record the payment but may not suppress or force one.
    if input.send_remittance.is_some() && cx.actor.kind != ActorKind::Person {
        return Err(CommandError::Forbidden(
            "only a person may choose whether a remittance is emailed for this payment".into(),
        ));
    }
    if !["ach", "check", "wire", "card", "other"].contains(&input.method.as_str()) {
        return Err(CommandError::Invalid(
            "method is ach, check, wire, card or other".into(),
        ));
    }
    let (bill, _, progress) = open_bill(cx, input.bill_id).await?;
    no_open_payment(cx, bill.id).await?;
    if !matches!(
        progress.status,
        Status::Released { .. } | Status::ReadyToPay
    ) {
        return Err(CommandError::Conflict(format!(
            "this bill hasn't been cleared for payment; it is {}",
            status_name(&progress)
        )));
    }
    if input.paid_on < bill.invoice_date {
        return Err(CommandError::Invalid(
            "paid_on is before the invoice date".into(),
        ));
    }
    if input.paid_on > cx.today() {
        return Err(CommandError::Invalid(
            "paid_on cannot be in the future".into(),
        ));
    }
    let reference = text(input.reference);
    // mark_paid records a payment that already happened outside Payvy, so a
    // PO exception warns rather than refusing to record reality.
    let po_warning = super::purchase_orders::bill_exception(cx, &bill)
        .await?
        .map(|e| format!("paid while a PO exception stood: {} ({})", e.kind, e.detail));
    let revision_warning = pending_revision(cx, bill.id).await?.map(|a| {
        format!(
            "paid while a revised invoice ({}) was undecided; the bill carries {}",
            workflow::dollars(a.amount_cents),
            workflow::dollars(bill.amount_cents)
        )
    });
    store::mark_paid(
        &mut cx.tx,
        bill.id,
        input.paid_on,
        &input.method,
        reference.as_deref(),
    )
    .await?;
    let store::payables::Payable {
        disputed_cents,
        credited_cents,
        payable_cents,
        ..
    } = payable(cx, bill.id, bill.amount_cents).await?;
    cx.emit(
        "bill.paid",
        bill.id,
        json!({ "bill_id": bill.id, "amount_cents": payable_cents,
                "invoiced_cents": bill.amount_cents, "disputed_cents": disputed_cents, "credited_cents": credited_cents,
                "paid_on": input.paid_on,
                "method": input.method, "reference": reference }),
    )
    .await?;
    // In payment mode the ledger's bill posts now; its payment leg has
    // no Payvy payment row (see ledger::on_outside_payment).
    super::ledger::on_outside_payment(
        cx,
        &bill,
        bill.id,
        &input.method,
        input.paid_on,
        reference.as_deref(),
    )
    .await?;
    let suppressed = match input.send_remittance {
        Some(false) => Some(cx.actor.name.as_str()),
        _ => None,
    };
    super::remittances::enqueue(cx, &bill, "outside", bill.id, None, None, suppressed).await?;
    let mut out = detail(cx, bill.id).await?;
    out["po_warning"] = json!(po_warning);
    out["revision_warning"] = json!(revision_warning);
    Ok(out)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Close {
    bill_id: Uuid,
    reason: String,
}

pub async fn reject(cx: &mut Cx<'_>, input: Close) -> Result<Value, CommandError> {
    close(cx, input, State::Rejected, "bill.rejected").await
}

pub async fn void(cx: &mut Cx<'_>, input: Close) -> Result<Value, CommandError> {
    let bill = store::get_bill(&mut cx.tx, input.bill_id)
        .await?
        .ok_or(CommandError::NotFound("bill"))?;
    if bill.state == State::Rejected {
        // A rejected bill can still be voided, freeing its invoice number.
        let reason = text(Some(input.reason))
            .ok_or_else(|| CommandError::Invalid("reason can't be empty".into()))?;
        store::close_bill(&mut cx.tx, bill.id, State::Void, &reason).await?;
        super::credits::remove_for_close(cx, &bill, "bill_voided").await?;
        super::purchase_orders::release_bill_allocations(cx, bill.id, "bill voided").await?;
        cx.emit(
            "bill.voided",
            bill.id,
            json!({ "bill_id": bill.id, "reason": reason }),
        )
        .await?;
        return detail(cx, bill.id).await;
    }
    close(cx, input, State::Void, "bill.voided").await
}

async fn recall_card_release(cx: &mut Cx<'_>, bill: Uuid) -> Result<bool, CommandError> {
    if let Some(card) = store::cards::funding::card_for_release(&mut cx.tx, bill).await? {
        store::unrelease_bill(&mut cx.tx, bill).await?;
        cx.card_updates.entry(card).or_default();
        return Ok(true);
    }
    Ok(false)
}

async fn close(
    cx: &mut Cx<'_>,
    input: Close,
    state: State,
    event: &str,
) -> Result<Value, CommandError> {
    let reason = text(Some(input.reason))
        .ok_or_else(|| CommandError::Invalid("reason can't be empty".into()))?;
    let (bill, _, progress) = open_bill(cx, input.bill_id).await?;
    no_open_payment(cx, bill.id).await?;
    recall_card_release(cx, bill.id).await?;
    store::close_bill(&mut cx.tx, bill.id, state, &reason).await?;
    let (release_reason, via) = if state == State::Void {
        ("bill voided", "bill_voided")
    } else {
        ("bill rejected", "bill_rejected")
    };
    super::credits::remove_for_close(cx, &bill, via).await?;
    super::purchase_orders::release_bill_allocations(cx, bill.id, release_reason).await?;
    cx.emit(
        event,
        bill.id,
        json!({ "bill_id": bill.id, "reason": reason, "was": status_name(&progress) }),
    )
    .await?;
    detail(cx, bill.id).await
}

/// Notification candidates use the same evaluated, pinned workflow and pure
/// approval rules as an interactive approval. Never infer recipients from a role alone.
pub(super) async fn notification_targets(
    cx: &mut Cx<'_>,
    bill_id: Uuid,
) -> Result<(Bill, String, String, Vec<store::Person>), CommandError> {
    use payvy_domain::permissions::Permission;
    let bill = store::get_bill(&mut cx.tx, bill_id)
        .await?
        .ok_or(CommandError::NotFound("bill"))?;
    if bill.state != State::Open {
        return Ok((bill, String::new(), String::new(), vec![]));
    }
    let wf = workflow_of(cx, &bill).await?;
    let (a, s) = store::facts(&mut cx.tx, &[bill.id]).await?;
    let approvals: Vec<_> = a.into_iter().map(|(_, a)| a).collect();
    let signals: Vec<_> = s.into_iter().map(|(_, s)| s).collect();
    let limit = store::auto_pay_limits(&mut cx.tx)
        .await?
        .for_vendor(bill.vendor_id);
    let progress = evaluate(cx, &bill, &wf, &approvals, &signals, limit).await?;
    let action = match progress.status {
        Status::AwaitingApproval { .. } => "approve",
        Status::AwaitingRelease { .. } => "release",
        _ => return Ok((bill, String::new(), String::new(), vec![])),
    };
    let step = progress.active_step().unwrap_or_default().to_owned();
    let d = duties(cx, &[bill.id]).await?;
    let uploaded_by: Vec<_> = d.uploaders.iter().map(|(_, a)| a.clone()).collect();
    let overriders = super::purchase_orders::overriders(cx, &bill).await?;
    let mut recipients = vec![];
    for person in store::people(&mut cx.tx, cx.org).await? {
        let roles = store::actor_roles(&mut cx.tx, cx.org, &person.actor).await?;
        let eligible = match &progress.status {
            Status::AwaitingApproval { .. } => {
                Permission::Approve.allows(&roles)
                    && duties::turn(
                        &duties::Context {
                            workflow: &wf,
                            status: &progress.status,
                            amount_cents: bill.amount_cents,
                            currency: &bill.currency,
                            approvals: &approvals,
                            entered_by: &bill.created_by,
                            uploaded_by: &uploaded_by,
                            people: &d.people,
                            rules: d.rules,
                            rule_approvals: &progress.rule_approvals,
                        },
                        &person.actor,
                        true,
                    )
                    .is_some_and(|t| t.can_approve)
            }
            Status::AwaitingRelease { by, .. } => {
                Permission::Pay.allows(&roles)
                    && (by.is_empty() || by.contains(&person.actor))
                    && !overriders
                        .iter()
                        .any(|by| duties::release_refusal(Some(by), &person.actor).is_some())
            }
            _ => false,
        };
        if eligible {
            recipients.push(person);
        }
    }
    Ok((bill, step, action.to_owned(), recipients))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AttachDocument {
    bill_id: Uuid,
    document_id: Uuid,
    note: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DetachDocument {
    bill_id: Uuid,
    document_id: Uuid,
}

pub async fn attach_document(
    cx: &mut Cx<'_>,
    input: AttachDocument,
) -> Result<Value, CommandError> {
    let note = super::text(input.note);
    if note.as_ref().is_some_and(|n| n.chars().count() > 240) {
        return Err(CommandError::Invalid(
            "The note can contain up to 240 characters".into(),
        ));
    }
    let doc = store::get_document(&mut cx.tx, input.document_id)
        .await?
        .ok_or(CommandError::NotFound("document"))?;
    if doc.status != "inbox" {
        return Err(CommandError::Conflict(format!(
            "This document is {}, so it cannot be attached from the inbox",
            doc.status
        )));
    }
    let bill = store::get_bill(&mut cx.tx, input.bill_id)
        .await?
        .ok_or(CommandError::NotFound("bill"))?;
    if matches!(bill.state, State::Void | State::Rejected) {
        return Err(CommandError::Conflict(format!(
            "This bill is {}",
            bill.state.as_str()
        )));
    }
    if !store::supporting_documents::attach(
        &mut cx.tx,
        cx.org,
        bill.id,
        &doc,
        &cx.actor.name,
        cx.now,
        note.as_deref(),
    )
    .await?
    {
        return Err(CommandError::Conflict(
            "This file is already attached to this bill".into(),
        ));
    }
    if doc.page_count.is_none() {
        documents::page_count(cx, &doc).await?;
    }
    let event = json!({"document_id":doc.id,"bill_id":bill.id,"filename":doc.filename,"note":note});
    cx.emit("bill.document_attached", bill.id, event).await?;
    // bill.get already includes the bill-side event. The document's own
    // event names the relationship without duplicating it in the bill history.
    cx.emit(
        "document.attached",
        doc.id,
        json!({"document_id":doc.id,"supporting_bill_id":bill.id,"filename":doc.filename}),
    )
    .await?;
    detail(cx, bill.id).await
}

pub async fn detach_document(
    cx: &mut Cx<'_>,
    input: DetachDocument,
) -> Result<Value, CommandError> {
    let doc = store::get_document(&mut cx.tx, input.document_id)
        .await?
        .ok_or(CommandError::NotFound("document"))?;
    let bill = store::get_bill(&mut cx.tx, input.bill_id)
        .await?
        .ok_or(CommandError::NotFound("bill"))?;
    if !store::supporting_documents::detach(&mut cx.tx, bill.id, doc.id, &cx.actor.name, cx.now)
        .await?
    {
        return Err(CommandError::Conflict(
            "This document is not attached to this bill".into(),
        ));
    }
    let event = json!({"document_id":doc.id,"bill_id":bill.id,"filename":doc.filename});
    cx.emit("bill.document_detached", bill.id, event).await?;
    // bill.get already includes the bill-side event. The document's own
    // event names the relationship without duplicating it in the bill history.
    cx.emit(
        "document.detached",
        doc.id,
        json!({"document_id":doc.id,"supporting_bill_id":bill.id,"filename":doc.filename}),
    )
    .await?;
    detail(cx, bill.id).await
}
