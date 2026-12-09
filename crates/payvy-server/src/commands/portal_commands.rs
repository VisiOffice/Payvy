//! `portal.*`: what a signed-in vendor contact runs. Only a vendor
//! contact's portal session reaches these (`permissions::allowed`), and
//! every read starts at [`enter`], the store's one door
//! (`payvy_store::portal::scope`) for `(org, vendor)`: the contact is checked
//! again inside this command's transaction, and each read binds both the
//! company and the vendor.

use std::collections::{HashMap, HashSet};

use base64::Engine;
use chrono::{DateTime, Utc};
use payvy_domain::bills::{self, State};
use payvy_domain::portal_invoice::{self, PaymentPhase, PublicFacts, PublicStatus, WorkflowStage};
use payvy_domain::portal_payment;
use payvy_domain::workflow::{Approval, Signal};
use payvy_store::portal::{
    self, InvoiceSearch, PortalCard, PortalPayment, PortalScope, VendorDispute,
};
use payvy_store::{self as store, Bill};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use super::{CommandError, Cx, Empty};

/// The vendor contact's scope, checked now: live, allowed in, its vendor's,
/// and the company's portal on.
pub(super) async fn enter(cx: &mut Cx<'_>) -> Result<PortalScope, CommandError> {
    // A person previewing this vendor's portal. They are checked like the
    // vendor's page: a vendor they can't see is not found, the same as
    // another company's. No contact, and the portal may be off.
    if let Some(vendor) = cx.actor.preview_vendor() {
        let vendor = super::requests::visible_vendor(cx, vendor).await?;
        return portal::scope_for_preview(&mut cx.tx, cx.org, vendor.id)
            .await?
            .ok_or(CommandError::NotFound("vendor"));
    }
    let Some(access) = cx.actor.portal else {
        return Err(CommandError::Forbidden(
            "only a vendor contact's portal session runs portal commands".into(),
        ));
    };
    if let Some(key_id) = cx.actor.vendor_key_id {
        return portal::scope_for_key(
            &mut cx.tx,
            cx.org,
            access.vendor_id,
            access.contact_id,
            key_id,
            cx.now,
        )
        .await?
        .ok_or_else(|| {
            CommandError::Forbidden("this vendor API key is revoked or has expired".into())
        });
    }
    portal::scope(&mut cx.tx, cx.org, access.vendor_id, access.contact_id)
        .await?
        .ok_or_else(|| CommandError::Forbidden("portal access has ended; sign in again".into()))
}

/// The signed-in contact behind a portal session, for key management. A
/// vendor API key itself never manages keys.
pub(super) async fn enter_contact(cx: &mut Cx<'_>) -> Result<PortalScope, CommandError> {
    if cx.actor.vendor_key_id.is_some() {
        return Err(CommandError::Forbidden(
            "a vendor API key cannot manage API keys; sign in to the portal".into(),
        ));
    }
    enter(cx).await
}

pub async fn whoami(cx: &mut Cx<'_>, _: Empty) -> Result<Value, CommandError> {
    let scope = enter(cx).await?;
    if scope.is_preview() {
        return super::portal_preview::whoami(cx, &scope).await;
    }
    let me = scope
        .whoami(&mut cx.tx)
        .await?
        .ok_or(CommandError::NotFound("vendor"))?;
    Ok(json!({
        "company": { "name": me.company },
        "vendor": { "name": me.vendor },
        "contact": { "name": me.contact_name, "email": me.contact_email },
        "office_converter_available": cx.office_converter.is_some(),
    }))
}

const PAGE: i64 = 200;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct InvoiceList {
    #[serde(default)]
    q: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct InvoiceId {
    id: Uuid,
}

struct Search {
    text: String,
    like: String,
    key: String,
    amount_cents: Option<i64>,
}

fn search_of(raw: Option<String>) -> Result<Search, CommandError> {
    let text = raw.unwrap_or_default();
    let text = text.trim().to_owned();
    if text.chars().count() > 80 {
        return Err(CommandError::Invalid(
            "search is at most 80 characters".into(),
        ));
    }
    let (key, amount_cents) = if text.is_empty() {
        (String::new(), None)
    } else {
        (
            bills::invoice_key(&text),
            portal_invoice::parse_amount(&text),
        )
    };
    let like = portal_invoice::like_literal(&text);
    Ok(Search {
        text,
        like,
        key,
        amount_cents,
    })
}

impl Search {
    fn as_query(&self) -> InvoiceSearch<'_> {
        InvoiceSearch {
            text: &self.text,
            like: &self.like,
            key: &self.key,
            amount_cents: self.amount_cents,
        }
    }
}

/// This vendor's invoices, newest first. Bills and inbox readings share
/// one list, capped at the newest 200 after the search.
pub async fn invoices(cx: &mut Cx<'_>, input: InvoiceList) -> Result<Value, CommandError> {
    let scope = enter(cx).await?;
    let search = search_of(input.q)?;
    let bills = scope.bills(&mut cx.tx, &search.as_query(), PAGE).await?;
    let unread = scope.unbilled(&mut cx.tx, None).await?;
    let decor = decorate(cx, &scope, &bills).await?;
    let mut ranked = Vec::new();
    for bill in &bills {
        ranked.push(rank(
            bill.received_at,
            bill.id,
            bill_invoice(cx, bill, &decor)?,
        ));
    }
    for doc in &unread {
        if !portal_invoice::matches(&doc.invoice_number, doc.amount_cents, &search.text) {
            continue;
        }
        ranked.push(rank(doc.received_at, doc.id, unread_invoice(doc, &decor)?));
    }
    ranked.sort_by(|a, b| b.at.cmp(&a.at).then(b.id.cmp(&a.id)));
    ranked.truncate(PAGE as usize);
    let invoices = ranked
        .into_iter()
        .map(|row| serde_json::to_value(row.invoice).map_err(anyhow::Error::from))
        .collect::<anyhow::Result<Vec<_>>>()?;
    Ok(json!({ "invoices": invoices }))
}

/// One invoice of this vendor. Another vendor's id, another company's id,
/// and an id that does not exist are the same answer.
pub async fn invoice(cx: &mut Cx<'_>, input: InvoiceId) -> Result<Value, CommandError> {
    let scope = enter(cx).await?;
    if let Some(bill) = scope.bill(&mut cx.tx, input.id).await? {
        let decor = decorate(cx, &scope, std::slice::from_ref(&bill)).await?;
        let body = bill_invoice(cx, &bill, &decor)?;
        return Ok(json!({ "invoice": serde_json::to_value(body).map_err(anyhow::Error::from)? }));
    }
    if let Some(doc) = scope
        .unbilled(&mut cx.tx, Some(input.id))
        .await?
        .into_iter()
        .next()
    {
        let decor = decorate(cx, &scope, &[]).await?;
        let body = unread_invoice(&doc, &decor)?;
        return Ok(json!({ "invoice": serde_json::to_value(body).map_err(anyhow::Error::from)? }));
    }
    Err(CommandError::NotFound("invoice"))
}

struct Ranked {
    at: DateTime<Utc>,
    id: Uuid,
    invoice: PublicInvoice,
}

fn rank(at: DateTime<Utc>, id: Uuid, invoice: PublicInvoice) -> Ranked {
    Ranked { at, id, invoice }
}

struct Decor {
    payments: HashMap<Uuid, Vec<PortalPayment>>,
    cards: HashMap<Uuid, Vec<PortalCard>>,
    disputes: HashMap<Uuid, VendorDispute>,
    questions: HashSet<Uuid>,
    adjustments: HashMap<Uuid, store::payables::Payable>,
    sites: HashMap<Uuid, String>,
    account: Option<String>,
    fields: Vec<portal::VisibleField>,
    keys: HashMap<String, Uuid>,
    show_due: bool,
    stages: HashMap<Uuid, WorkflowStage>,
}

async fn decorate(
    cx: &mut Cx<'_>,
    scope: &PortalScope,
    bills: &[Bill],
) -> Result<Decor, CommandError> {
    let ids: Vec<Uuid> = bills.iter().map(|bill| bill.id).collect();
    let mut payments: HashMap<Uuid, Vec<PortalPayment>> = HashMap::new();
    for payment in scope.bill_payments(&mut cx.tx, &ids).await? {
        payments.entry(payment.bill_id).or_default().push(payment);
    }
    let mut cards: HashMap<Uuid, Vec<PortalCard>> = HashMap::new();
    for card in scope.cards(&mut cx.tx, &ids).await? {
        cards.entry(card.bill_id).or_default().push(card);
    }
    let disputes = scope
        .vendor_disputes(&mut cx.tx, &ids)
        .await?
        .into_iter()
        .map(|dispute| (dispute.bill_id, dispute))
        .collect();
    let questions = scope
        .open_questions(&mut cx.tx, &ids)
        .await?
        .into_iter()
        .collect();
    Ok(Decor {
        payments,
        cards,
        disputes,
        questions,
        adjustments: scope.adjustments(&mut cx.tx, &ids).await?,
        sites: scope.sites(&mut cx.tx, &ids).await?,
        account: scope.account(&mut cx.tx).await?,
        fields: scope.visible_fields(&mut cx.tx).await?,
        keys: scope.invoice_bills(&mut cx.tx).await?,
        show_due: scope.show_due_dates(&mut cx.tx).await?,
        stages: stages(cx, bills).await?,
    })
}

async fn stages(
    cx: &mut Cx<'_>,
    bills: &[Bill],
) -> Result<HashMap<Uuid, WorkflowStage>, CommandError> {
    let open: Vec<usize> = bills
        .iter()
        .enumerate()
        .filter(|(_, bill)| bill.state == State::Open)
        .map(|(index, _)| index)
        .collect();
    if open.is_empty() {
        return Ok(HashMap::new());
    }
    let ids: Vec<Uuid> = open.iter().map(|index| bills[*index].id).collect();
    let (approval_rows, signal_rows) = store::facts(&mut cx.tx, &ids).await?;
    let mut approvals: HashMap<Uuid, Vec<Approval>> = HashMap::new();
    for (id, approval) in approval_rows {
        approvals.entry(id).or_default().push(approval);
    }
    let mut signals: HashMap<Uuid, Vec<Signal>> = HashMap::new();
    for (id, signal) in signal_rows {
        signals.entry(id).or_default().push(signal);
    }
    let limits = store::auto_pay_limits(&mut cx.tx).await?;
    let mut stages = HashMap::new();
    for index in open {
        let bill = &bills[index];
        let workflow = super::bills::workflow_of(cx, bill).await?;
        let approval = approvals.remove(&bill.id).unwrap_or_default();
        let signal = signals.remove(&bill.id).unwrap_or_default();
        let progress = super::bills::evaluate(
            cx,
            bill,
            &workflow,
            &approval,
            &signal,
            limits.for_vendor(bill.vendor_id),
        )
        .await?;
        // The variant only. The payload (who, which step, why) is not kept.
        stages.insert(bill.id, WorkflowStage::from(&progress.status));
    }
    Ok(stages)
}

#[derive(Serialize)]
struct PublicCustom {
    label: String,
    value: String,
}

/// The portal's invoice. Serialized on its own, never as a `Bill`: a bill
/// carries memos, actors, workflow ids and other fields a vendor does not see.
#[derive(Serialize)]
struct PublicInvoice {
    id: Uuid,
    invoice_number: String,
    invoice_date: chrono::NaiveDate,
    amount_cents: i64,
    currency: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    payable_cents: Option<i64>,
    status: PublicStatus,
    label: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    due: Option<chrono::NaiveDate>,
    #[serde(skip_serializing_if = "Option::is_none")]
    site: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    account: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    paid_on: Option<chrono::NaiveDate>,
    #[serde(skip_serializing_if = "Option::is_none")]
    method: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    account_mask: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    duplicate_of: Option<Uuid>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    custom: Vec<PublicCustom>,
    /// Cents withheld by a dispute that still counts. Absent when nothing is withheld.
    #[serde(skip_serializing_if = "Option::is_none")]
    withheld_cents: Option<i64>,
    /// The note a person wrote for the vendor. Absent when they left it blank.
    /// The dispute's internal reason is not a field.
    #[serde(skip_serializing_if = "Option::is_none")]
    vendor_note: Option<String>,
}

fn bill_invoice(cx: &Cx<'_>, bill: &Bill, decor: &Decor) -> Result<PublicInvoice, CommandError> {
    let payments = decor
        .payments
        .get(&bill.id)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let cards = decor.cards.get(&bill.id).map(Vec::as_slice).unwrap_or(&[]);
    let phase = phase_of(payments, cards);
    let adjustment = decor.adjustments.get(&bill.id);
    let payable = adjustment
        .map(|row| row.payable_cents)
        .unwrap_or(bill.amount_cents);
    let disputed = adjustment.map(|row| row.disputed_cents).unwrap_or(0);
    let settled = bill.state == State::Paid || phase == PaymentPhase::Sent;
    let paid_short = settled && disputed > 0 && payable < bill.amount_cents;
    let dispute = decor.disputes.get(&bill.id);
    let facts = PublicFacts {
        stage: decor.stages.get(&bill.id).copied(),
        state: Some(bill.state),
        payment: phase,
        open_dispute: dispute.is_some_and(|row| row.open),
        question: decor.questions.contains(&bill.id),
        paid_short,
        duplicate: false,
    };
    let status = portal_invoice::public_status(&facts);
    let show_money = matches!(status, PublicStatus::Paid | PublicStatus::PartlyPaid);
    Ok(PublicInvoice {
        id: bill.id,
        invoice_number: bill.invoice_number.clone(),
        invoice_date: bill.invoice_date,
        amount_cents: bill.amount_cents,
        currency: bill.currency.clone(),
        payable_cents: (payable < bill.amount_cents).then_some(payable),
        status,
        label: status.label(),
        due: decor.show_due.then_some(bill.due_date).flatten(),
        site: decor.sites.get(&bill.id).cloned(),
        account: decor.account.clone(),
        paid_on: show_money
            .then(|| paid_on(cx, Some(bill), payments, cards))
            .flatten(),
        method: show_money
            .then(|| method_of(Some(bill), payments, cards))
            .flatten(),
        account_mask: show_money.then(|| mask_of(payments, cards)).flatten(),
        duplicate_of: None,
        custom: custom_of(&decor.fields, &bill.custom),
        withheld_cents: dispute.map(|row| row.disputed_cents),
        vendor_note: dispute.and_then(|row| row.vendor_note.clone()),
    })
}

fn unread_invoice(
    doc: &portal::UnbilledInvoice,
    decor: &Decor,
) -> Result<PublicInvoice, CommandError> {
    let duplicate_of = decor
        .keys
        .get(&bills::invoice_key(&doc.invoice_number))
        .copied();
    let facts = PublicFacts {
        stage: None,
        state: None,
        payment: PaymentPhase::None,
        open_dispute: false,
        question: false,
        paid_short: false,
        duplicate: duplicate_of.is_some(),
    };
    let status = portal_invoice::public_status(&facts);
    Ok(PublicInvoice {
        id: doc.id,
        invoice_number: doc.invoice_number.clone(),
        invoice_date: doc.invoice_date,
        amount_cents: doc.amount_cents,
        currency: "USD".into(),
        payable_cents: None,
        status,
        label: status.label(),
        due: decor.show_due.then_some(doc.due_date).flatten(),
        site: None,
        account: decor.account.clone(),
        paid_on: None,
        method: None,
        account_mask: None,
        duplicate_of: if status == PublicStatus::Duplicate {
            duplicate_of
        } else {
            None
        },
        custom: Vec::new(),
        withheld_cents: None,
        vendor_note: None,
    })
}

fn phase_of(payments: &[PortalPayment], cards: &[PortalCard]) -> PaymentPhase {
    let mut statuses: Vec<&str> = payments
        .iter()
        .map(|payment| payment.status.as_str())
        .collect();
    if cards.iter().any(|card| card.status == "posted") {
        statuses.push("sent");
    }
    portal_invoice::payment_phase(statuses)
}

fn sent_payment(payments: &[PortalPayment]) -> Option<&PortalPayment> {
    payments.iter().find(|payment| payment.status == "sent")
}

fn method_of(
    bill: Option<&Bill>,
    payments: &[PortalPayment],
    cards: &[PortalCard],
) -> Option<&'static str> {
    if let Some(method) =
        sent_payment(payments).and_then(|payment| portal_invoice::public_method(&payment.method))
    {
        return Some(method);
    }
    if let Some(method) = bill
        .and_then(|bill| bill.paid_method.as_deref())
        .and_then(portal_invoice::public_method)
    {
        return Some(method);
    }
    cards
        .iter()
        .any(|card| card.status == "posted")
        .then_some("Card")
}

fn mask_of(payments: &[PortalPayment], cards: &[PortalCard]) -> Option<String> {
    if let Some(mask) = sent_payment(payments)
        .and_then(|payment| portal_invoice::account_mask(&payment.destination))
    {
        return Some(mask);
    }
    cards
        .iter()
        .find(|card| card.status == "posted")
        .and_then(|card| portal_invoice::account_mask(&card.last_four))
}

fn paid_on(
    cx: &Cx<'_>,
    bill: Option<&Bill>,
    payments: &[PortalPayment],
    cards: &[PortalCard],
) -> Option<chrono::NaiveDate> {
    if let Some(date) = bill.and_then(|bill| bill.paid_on) {
        return Some(date);
    }
    if let Some(payment) = sent_payment(payments) {
        return Some(cx.date_of(payment.updated_at));
    }
    cards
        .iter()
        .find(|card| card.status == "posted")
        .and_then(|card| card.posted_at)
        .map(|at| cx.date_of(at))
}

fn custom_of(fields: &[portal::VisibleField], custom: &Value) -> Vec<PublicCustom> {
    let Some(object) = custom.as_object() else {
        return Vec::new();
    };
    fields
        .iter()
        .filter_map(|field| {
            let value = portal_invoice::public_custom_value(object.get(&field.key)?)?;
            Some(PublicCustom {
                label: field.label.clone(),
                value,
            })
        })
        .collect()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct PaymentId {
    id: Uuid,
}

/// Payments this vendor has been sent, newest date first. Submitting and
/// pending payments are not here; the invoice stays Scheduled.
pub async fn payments(cx: &mut Cx<'_>, _: Empty) -> Result<Value, CommandError> {
    let scope = enter(cx).await?;
    let rows = scope.payments(&mut cx.tx, None, PAGE).await?;
    let mut shown = Vec::with_capacity(rows.len());
    for row in &rows {
        shown.push(settle(cx, &scope, row).await?);
    }
    shown.sort_by(|a, b| b.date.cmp(&a.date).then(b.id.cmp(&a.id)));
    shown.truncate(PAGE as usize);
    let payments = shown
        .into_iter()
        .map(|payment| serde_json::to_value(payment).map_err(anyhow::Error::from))
        .collect::<anyhow::Result<Vec<_>>>()?;
    Ok(json!({ "payments": payments }))
}

/// One payment of this vendor. Another vendor's id, another company's id,
/// a payment the bank has not sent, and an id that does not exist are the
/// same answer.
pub async fn payment(cx: &mut Cx<'_>, input: PaymentId) -> Result<Value, CommandError> {
    let scope = enter(cx).await?;
    let body = one(cx, &scope, input.id).await?;
    Ok(json!({ "payment": serde_json::to_value(body).map_err(anyhow::Error::from)? }))
}

/// A one-page PDF of that payment. Built only from the public payment and
/// the company and vendor names `portal.whoami` already returns.
pub async fn payment_pdf(cx: &mut Cx<'_>, input: PaymentId) -> Result<Value, CommandError> {
    let scope = enter(cx).await?;
    let body = one(cx, &scope, input.id).await?;
    let me = scope
        .whoami(&mut cx.tx)
        .await?
        .ok_or(CommandError::NotFound("vendor"))?;
    let lines = portal_payment::advice_lines(&me.company, &me.vendor, &body);
    let pdf_base64 = base64::engine::general_purpose::STANDARD.encode(portal_payment::pdf(&lines));
    Ok(json!({
        "filename": format!("remittance-{}.pdf", body.date),
        "pdf_base64": pdf_base64,
    }))
}

async fn one(
    cx: &mut Cx<'_>,
    scope: &portal::PortalScope,
    id: Uuid,
) -> Result<portal_payment::PublicPayment, CommandError> {
    let row = scope
        .payments(&mut cx.tx, Some(id), 1)
        .await?
        .into_iter()
        .next()
        .ok_or(CommandError::NotFound("payment"))?;
    settle(cx, scope, &row).await
}

/// Narrows a scoped row to the public payment. An outside payment's amount
/// is the current payable, the same figure the remittance email uses. A
/// dispute's reason is never copied across.
async fn settle(
    cx: &mut Cx<'_>,
    scope: &portal::PortalScope,
    row: &portal::ScopedPayment,
) -> Result<portal_payment::PublicPayment, CommandError> {
    let ids: Vec<Uuid> = row.invoices.iter().map(|invoice| invoice.id).collect();
    let adjustments = scope.adjustments(&mut cx.tx, &ids).await?;
    let applied = scope.applied_credits(&mut cx.tx, &ids).await?;
    let mut credits: HashMap<Uuid, Vec<(String, i64)>> = HashMap::new();
    for credit in applied {
        credits
            .entry(credit.bill_id)
            .or_default()
            .push((credit.number, credit.amount_cents));
    }
    let date = row
        .paid_on
        .or_else(|| row.advised_at.map(|at| cx.date_of(at)))
        .unwrap_or_else(|| cx.date_of(row.updated_at));
    let mut amount_cents = row.amount_cents;
    let mut invoices = Vec::with_capacity(row.invoices.len());
    for invoice in &row.invoices {
        let mut paid_cents = invoice.paid_cents;
        if row.kind == "outside"
            && let Some(adj) = adjustments.get(&invoice.id)
        {
            paid_cents = adj.payable_cents;
            amount_cents = adj.payable_cents;
        }
        let withheld_cents = adjustments
            .get(&invoice.id)
            .and_then(|adj| (adj.disputed_cents > 0).then_some(adj.disputed_cents));
        invoices.push(portal_payment::InvoiceFact {
            id: invoice.id,
            number: invoice.number.clone(),
            date: invoice.date,
            invoiced_cents: invoice.invoiced_cents,
            paid_cents,
            credits: credits.remove(&invoice.id).unwrap_or_default(),
            withheld_cents,
        });
    }
    Ok(portal_payment::publish(&portal_payment::PaymentFact {
        id: row.id,
        kind: row.kind.clone(),
        method: row.method.clone(),
        amount_cents,
        date,
        returned: row.returned,
        destination: row.destination.clone(),
        bank_memo: row.bank_memo.clone(),
        reference: row.reference.clone(),
        invoices,
    }))
}
