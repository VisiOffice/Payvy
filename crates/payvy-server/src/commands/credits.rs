//! A person applies a vendor's memo under the same payment gate as release.
use super::{CommandError, Cx, bills, documents, payments, purchase_orders, requests, text};
use payvy_domain::bills::{State, invoice_key, validate_credit_application};
use payvy_domain::extraction::{self, PageClassification, Read};
use payvy_store::{self as store, credits as db};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Get {
    credit_id: Uuid,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct List {
    vendor_id: Option<Uuid>,
    #[serde(default)]
    open_only: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Unapply {
    application_id: Uuid,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Void {
    credit_id: Uuid,
    reason: String,
}

fn state(credit: &db::Credit) -> Value {
    let mut result = json!(credit);
    result["applied_cents"] = json!(credit.applied());
    result["remaining_cents"] = json!(credit.remaining());
    result
}

async fn read(cx: &mut Cx<'_>, id: Uuid) -> Result<db::Credit, CommandError> {
    let owner = (!requests::company_wide(cx)).then_some(cx.actor.name.as_str());
    db::read(&mut cx.tx, Some(id), None, owner)
        .await?
        .pop()
        .ok_or(CommandError::NotFound("credit"))
}

pub async fn get(cx: &mut Cx<'_>, input: Get) -> Result<Value, CommandError> {
    detail(cx, input.credit_id).await
}

async fn detail(cx: &mut Cx<'_>, id: Uuid) -> Result<Value, CommandError> {
    Ok(json!({ "credit": state(&read(cx, id).await?) }))
}

pub async fn list(cx: &mut Cx<'_>, input: List) -> Result<Value, CommandError> {
    let owner = (!requests::company_wide(cx)).then_some(cx.actor.name.as_str());
    let credits = db::read(&mut cx.tx, None, input.vendor_id, owner).await?;
    let rows: Vec<_> = credits
        .iter()
        .filter(|c| !input.open_only || (c.voided_at.is_none() && c.remaining() > 0))
        .map(state)
        .collect();
    Ok(json!({ "credits": rows }))
}

/// The document row is locked by the caller. A missing or failed reading
/// cannot establish that the file has no invoice.
async fn should_file(
    cx: &mut Cx<'_>,
    doc: &store::Document,
    new_key: &str,
) -> Result<bool, CommandError> {
    if doc.status != "inbox" {
        return Ok(false);
    }
    let Some(row) = store::latest_extractions(&mut cx.tx, &[doc.id])
        .await?
        .pop()
    else {
        return Ok(false);
    };
    if row.status != "read" {
        return Ok(false);
    }
    let (Some(answer), Some(draft)) = (row.answer, row.draft) else {
        return Ok(false);
    };
    let read: Read = serde_json::from_value(answer).map_err(anyhow::Error::from)?;
    let kinds: Vec<PageClassification> = row
        .page_kinds
        .map(serde_json::from_value)
        .transpose()
        .map_err(anyhow::Error::from)?
        .unwrap_or_default();
    let arrangement = documents::current_arrangement(cx, doc.id).await?;
    let count = documents::page_count(cx, doc).await?;
    let visible: Vec<_> = documents::arranged(arrangement.as_ref(), count)
        .unwrap_or_default()
        .into_iter()
        .filter(|p| !p.hidden)
        .map(|p| p.page)
        .collect();
    // After a merge or restore, the old reading may never have seen a visible page.
    if arrangement.as_ref().map_or(0, |a| a.version) != row.arrangement_version
        && visible
            .iter()
            .any(|page| !kinds.iter().any(|k| k.page == *page))
    {
        return Ok(false);
    }
    if extraction::has_visible_invoice(&read, &visible, &kinds) {
        return Ok(false);
    }
    let draft: extraction::Draft = serde_json::from_value(draft).map_err(anyhow::Error::from)?;
    let mut remaining: std::collections::HashSet<_> = draft
        .credit_drafts
        .iter()
        .map(|d| invoice_key(d.credit_number.as_deref().unwrap_or_default()))
        .collect();
    remaining.remove(new_key);
    if !remaining.is_empty() {
        for credit in db::for_documents(&mut cx.tx, &[doc.id]).await? {
            if credit.voided_at.is_none() {
                remaining.remove(&invoice_key(&credit.credit_number));
            }
        }
    }
    Ok(remaining.is_empty())
}

pub async fn create(cx: &mut Cx<'_>, mut input: db::NewCredit) -> Result<Value, CommandError> {
    input.currency = payvy_domain::currency::normalize(&input.currency).ok_or_else(|| {
        CommandError::Invalid(format!(
            "currency {:?} isn't an ISO 4217 code Payvy knows",
            input.currency
        ))
    })?;
    let key = invoice_key(&input.credit_number);
    if key.is_empty() || input.amount_cents <= 0 {
        return Err(CommandError::Invalid(
            "credit_number must contain letters or digits and amount_cents must be positive".into(),
        ));
    }
    // Concurrent preparations of the same vendor number must identify the
    // winning memo. Unrelated vendors can continue entering credits.
    if store::purchase_orders::lock_vendors(&mut cx.tx, &[input.vendor_id]).await? == 0 {
        return Err(CommandError::NotFound("vendor"));
    }
    if let Some((id, number)) = db::duplicate(&mut cx.tx, input.vendor_id, &key).await? {
        return Err(CommandError::Conflict(format!(
            "this vendor already has credit {number} ({id})"
        )));
    }
    let filing = if let Some(id) = input.document_id {
        let doc = store::get_document(&mut cx.tx, id)
            .await?
            .ok_or(CommandError::NotFound("document"))?;
        should_file(cx, &doc, &key).await?.then_some(id)
    } else {
        None
    };
    let id = db::insert(&mut cx.tx, cx.org, &input, &key, &cx.actor.name, cx.now).await?;
    cx.emit(
        "credit.created",
        id,
        json!({ "credit_id": id, "vendor_id": input.vendor_id,
                "credit_number": input.credit_number, "amount_cents": input.amount_cents, "currency": input.currency }),
    )
    .await?;
    if let Some(document) = filing {
        db::file_document(&mut cx.tx, document, id).await?;
        cx.emit(
            "document.filed",
            document,
            json!({"document_id": document, "credit_id": id, "credit_number": input.credit_number}),
        )
        .await?;
    }
    detail(cx, id).await
}

async fn editable_bill(cx: &mut Cx<'_>, id: Uuid) -> Result<store::Bill, CommandError> {
    let bill = store::get_bill(&mut cx.tx, id)
        .await?
        .ok_or(CommandError::NotFound("bill"))?;
    if bill.released_at.is_some() || bill.state == State::Paid {
        return Err(CommandError::Conflict(
            "this bill has already been released or paid".into(),
        ));
    }
    if store::bill_payments(&mut cx.tx, id)
        .await?
        .iter()
        .any(|p| payments::is_live(&p.status))
    {
        return Err(CommandError::Conflict(
            "this bill has a live payment".into(),
        ));
    }
    Ok(bill)
}

pub async fn apply(cx: &mut Cx<'_>, input: db::Apply) -> Result<Value, CommandError> {
    if let Some(request) = input.request_id
        && let Some(previous) = db::requested_application(&mut cx.tx, request).await?
    {
        let application = previous.application;
        let mut differences = Vec::new();
        if previous.credit_id != input.credit_id {
            differences.push("credit_id");
        }
        if application.bill_id != input.bill_id {
            differences.push("bill_id");
        }
        if application.amount_cents != input.amount_cents {
            differences.push("amount_cents");
        }
        if !differences.is_empty() {
            return Err(CommandError::Conflict(format!(
                "this request was already used with different {}",
                differences.join(", ")
            )));
        }
        if previous.removed {
            return Err(CommandError::Conflict(
                "this request was already used for an application that has since been removed"
                    .into(),
            ));
        }
        let credit = read(cx, input.credit_id).await?;
        return Ok(json!({"credit": state(&credit), "application": application}));
    }
    let credit = read(cx, input.credit_id).await?;
    if credit.voided_at.is_some() {
        return Err(CommandError::Conflict("this credit was voided".into()));
    }
    let bill = editable_bill(cx, input.bill_id).await?;
    if bill.state != State::Open {
        return Err(CommandError::Conflict(format!(
            "this bill is {}",
            bill.state.as_str()
        )));
    }
    if bill.vendor_id != credit.vendor_id {
        return Err(CommandError::Conflict(
            "the credit and bill must have the same vendor".into(),
        ));
    }
    if bill.currency != credit.currency {
        return Err(CommandError::Conflict(format!(
            "this credit is in {} and the bill is in {}; a credit only pays down bills in its own currency",
            credit.currency, bill.currency
        )));
    }
    bills::ensure_no_pending_revision(cx, &bill).await?;
    let payable = bills::payable(cx, bill.id, bill.amount_cents)
        .await?
        .payable_cents;
    validate_credit_application(input.amount_cents, credit.remaining(), payable)
        .map_err(|e| CommandError::Invalid(e.into()))?;
    let application = db::apply(&mut cx.tx, cx.org, &input, &cx.actor.name, cx.now).await?;
    let target = bills::payable(cx, bill.id, bill.amount_cents)
        .await?
        .payable_cents;
    purchase_orders::resize_allocations(cx, &bill, target, 0, "vendor credit applied").await?;
    let payload = json!({ "credit_id": credit.id, "credit_number": credit.credit_number,
        "bill_id": bill.id, "application_id": application.id,
        "amount_cents": input.amount_cents, "payable_cents": target });
    cx.emit("credit.applied", credit.id, payload.clone())
        .await?;
    cx.emit("bill.credit_applied", bill.id, payload).await?;
    let mut result = detail(cx, credit.id).await?;
    if input.request_id.is_some() {
        result["application"] = json!(application);
    }
    Ok(result)
}

pub async fn unapply(cx: &mut Cx<'_>, input: Unapply) -> Result<Value, CommandError> {
    let credit_id = remove_application(cx, input.application_id, None).await?;
    detail(cx, credit_id).await
}

/// Closing releases all PO allocations, so it needs no PO room to return a memo.
pub(super) async fn remove_for_close(
    cx: &mut Cx<'_>,
    bill: &store::Bill,
    via: &str,
) -> Result<(), CommandError> {
    for id in db::live_application_ids(&mut cx.tx, bill.id).await? {
        remove_application(cx, id, Some((bill, via))).await?;
    }
    Ok(())
}

async fn remove_application(
    cx: &mut Cx<'_>,
    id: Uuid,
    closing: Option<(&store::Bill, &str)>,
) -> Result<Uuid, CommandError> {
    let (credit_id, bill_id, amount, number) = db::remove(&mut cx.tx, id, &cx.actor.name, cx.now)
        .await?
        .ok_or(CommandError::NotFound("live credit application"))?;
    let target = if let Some((bill, _)) = closing {
        bills::payable(cx, bill.id, bill.amount_cents)
            .await?
            .payable_cents
    } else {
        let bill = editable_bill(cx, bill_id).await?;
        let target = bills::payable(cx, bill.id, bill.amount_cents)
            .await?
            .payable_cents;
        purchase_orders::resize_allocations(cx, &bill, target, amount, "vendor credit unapplied")
            .await?;
        target
    };
    let mut payload = json!({ "credit_id": credit_id, "credit_number": number,
        "bill_id": bill_id, "application_id": id, "amount_cents": amount, "payable_cents": target });
    if let Some((_, via)) = closing {
        payload["via"] = json!(via);
    }
    cx.emit("credit.unapplied", credit_id, payload.clone())
        .await?;
    cx.emit("bill.credit_removed", bill_id, payload).await?;
    Ok(credit_id)
}

pub async fn void(cx: &mut Cx<'_>, input: Void) -> Result<Value, CommandError> {
    let reason = text(Some(input.reason))
        .ok_or_else(|| CommandError::Invalid("a void reason is required".into()))?;
    let credit = read(cx, input.credit_id).await?;
    if credit.voided_at.is_some() {
        return Err(CommandError::Conflict(
            "this credit was already voided".into(),
        ));
    }
    if !credit.applications.is_empty() {
        return Err(CommandError::Conflict(
            "remove every live application before voiding the credit".into(),
        ));
    }
    db::void(&mut cx.tx, credit.id, &reason, &cx.actor.name, cx.now).await?;
    cx.emit(
        "credit.voided",
        credit.id,
        json!({"credit_id":credit.id,"reason":reason}),
    )
    .await?;
    if let Some(document) = credit.document_id
        && let Some(doc) = store::get_document(&mut cx.tx, document).await?
        && doc.credit_id == Some(credit.id)
    {
        // Source memos are ordered by creation time, then ID.
        if let Some(next) = db::for_documents(&mut cx.tx, &[document])
            .await?
            .into_iter()
            .find(|c| c.voided_at.is_none())
        {
            db::file_document(&mut cx.tx, document, next.id).await?;
            cx.emit(
                "document.filed",
                document,
                json!({"document_id": document, "credit_id": next.id, "credit_number": next.credit_number}),
            ).await?;
        } else {
            db::unfile_document(&mut cx.tx, document, credit.id).await?;
            cx.emit(
                "document.unfiled",
                document,
                json!({"document_id": document, "credit_id": credit.id}),
            )
            .await?;
        }
    }
    detail(cx, credit.id).await
}
