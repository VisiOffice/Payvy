//! Purchase orders and the allocation ledger (PO Matching Spec v2, step 1:
//! lifecycle + amounts; matching UI and the payment gate are step 2).
//! Matching here is preparation only: reserving or accepting an allocation
//! never approves a bill. A person activates, closes or cancels a PO.
//! `po.upsert` may also activate one, when the caller is the agent key bound
//! by id on a standing authorization a person granted with `po.source_authorize`.

use std::collections::BTreeMap;

use chrono::{DateTime, NaiveDate, Utc};
use payvy_domain::Cents;
use payvy_domain::purchase_orders::{allowance_cents, reference_key, street_key};
use payvy_store as store;
use serde::{Deserialize, Deserializer};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use store::purchase_orders as po_store;
use uuid::Uuid;

use super::{CommandError, Cx, text};

pub(super) fn some<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    d: D,
) -> Result<Option<Option<T>>, D::Error> {
    Option::<T>::deserialize(d).map(Some)
}

#[derive(Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct LineIn {
    description: String,
    quantity: Option<f64>,
    unit: Option<String>,
    unit_price_cents: Option<Cents>,
    amount_cents: Cents,
    account: Option<String>,
}

fn lines(input: &[LineIn]) -> Result<Vec<po_store::NewLine>, CommandError> {
    let mut out = Vec::new();
    for l in input {
        let description = l.description.trim().to_owned();
        if description.is_empty() || l.amount_cents <= 0 {
            return Err(CommandError::Invalid(
                "each PO line needs a description and an amount over 0".into(),
            ));
        }
        out.push(po_store::NewLine {
            description,
            quantity: l.quantity,
            unit: text(l.unit.clone()),
            unit_price_cents: l.unit_price_cents,
            amount_cents: l.amount_cents,
            account: text(l.account.clone()),
        });
    }
    Ok(out)
}

async fn make_revision(
    cx: &mut Cx<'_>,
    po: &po_store::PurchaseOrder,
    authorized: Cents,
    new_lines: Option<Vec<po_store::NewLine>>,
    reason: Option<String>,
) -> Result<Uuid, CommandError> {
    if authorized <= 0 {
        return Err(CommandError::Invalid(
            "authorized_cents must be over 0".into(),
        ));
    }
    let settings = po_store::vendor_settings(&mut cx.tx, po.vendor_id).await?;
    let allowance = allowance_cents(
        authorized,
        settings.overage_cents_cap,
        settings.overage_percent_bp.map(i64::from),
    );
    let lines = match new_lines {
        Some(l) => l,
        None => match &po.revision {
            Some(r) => po_store::lines_for(&mut cx.tx, r.id)
                .await?
                .into_iter()
                .map(|l| po_store::NewLine {
                    description: l.description,
                    quantity: l.quantity,
                    unit: l.unit,
                    unit_price_cents: l.unit_price_cents,
                    amount_cents: l.amount_cents,
                    account: l.account,
                })
                .collect(),
            None => Vec::new(),
        },
    };
    let rev_no = po.revision.as_ref().map_or(1, |r| r.revision + 1);
    Ok(po_store::insert_revision(
        &mut cx.tx,
        cx.org,
        po.id,
        rev_no,
        authorized,
        settings.overage_cents_cap,
        settings.overage_percent_bp,
        allowance,
        reason.as_deref(),
        &lines,
        &cx.actor.name,
        cx.now,
    )
    .await?)
}

async fn view(cx: &mut Cx<'_>, po: &po_store::PurchaseOrder) -> Result<Value, CommandError> {
    let amounts = po_store::amounts(&mut cx.tx, po).await?;
    let lines = match &po.revision {
        Some(r) => po_store::lines_for(&mut cx.tx, r.id).await?,
        None => Vec::new(),
    };
    let allocations = po_store::allocations_for(&mut cx.tx, po.id).await?;
    let outside_payments = po_store::outside_payments_for_po(&mut cx.tx, po.id).await?;
    let funding = funding_for_view(cx, po.id, po.vendor_id).await?;
    let cf_defs = super::custom_fields::load_defs(cx).await?;
    let site_name = match po.site_id {
        Some(id) => store::sites::get(&mut cx.tx, id).await?.map(|s| s.name),
        None => None,
    };
    let mut out = json!({
        "id": po.id, "vendor_id": po.vendor_id, "vendor_name": po.vendor_name,
        "po_number": po.po_number, "status": po.status, "currency": po.currency,
        "owner": po.owner, "activated_by": po.activated_by,
        "external_source": po.external_source, "external_id": po.external_id,
        "site_id": po.site_id, "site_name":site_name, "service_address": po.service_address,
        "street_key": po.service_address.as_deref().and_then(street_key),
        "period_start": po.period_start, "period_end": po.period_end,
        "vendor_reference": po.vendor_reference, "metadata": po.metadata,
        "final_period": po.final_period,
        "lifecycle_reason": po.lifecycle_reason, "created_by": po.created_by,
        "revision": po.revision.as_ref().map(|r| json!({
            "revision": r.revision, "authorized_cents": r.authorized_cents,
            "allowance_cents": r.allowance_cents, "reason": r.reason,
            "created_by": r.created_by })),
        "amounts": {
            "authorized_cents": amounts.authorized_cents,
            "reserved_cents": amounts.reserved_cents,
            "consumed_cents": amounts.consumed_cents,
            "allowance_cents": amounts.allowance_cents,
            // Nothing is available on a closed or canceled PO.
            "available_cents": amounts.available_cents_for(&po.status),
            "progress": amounts.progress(),
        },
        "lines": lines, "allocations": allocations, "outside_payments": outside_payments,
        "funding": funding,
    });
    super::custom_fields::attach_read_fields(
        &mut out,
        &cf_defs,
        payvy_domain::custom_fields::EntityKind::PurchaseOrder,
        &po.metadata,
        true,
    );
    Ok(out)
}

async fn must_po(cx: &mut Cx<'_>, id: Uuid) -> Result<po_store::PurchaseOrder, CommandError> {
    po_store::get_po(&mut cx.tx, id)
        .await?
        .ok_or(CommandError::NotFound("purchase order"))
}

// ── The company-wide switch ────────────────────────────────────────────────

pub const TURNED_OFF: &str = "Purchase orders are turned off for this company. An admin can turn them on in Settings > Purchase orders.";

/// Whether this company uses purchase orders. Off until an admin turns it on.
pub async fn enabled(cx: &mut Cx<'_>) -> Result<bool, CommandError> {
    if let Some(f) = &cx.bill_inputs {
        return Ok(f.enabled);
    }
    Ok(po_store::company_settings(&mut cx.tx).await?.enabled)
}

/// Every po.* write starts here; reads work either way.
pub(super) async fn ensure_enabled(cx: &mut Cx<'_>) -> Result<(), CommandError> {
    if enabled(cx).await? {
        Ok(())
    } else {
        Err(CommandError::Conflict(TURNED_OFF.into()))
    }
}

fn settings_view(s: &po_store::CompanySettings) -> Value {
    json!({ "enabled": s.enabled, "updated_at": s.updated_at, "updated_by": s.updated_by })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NoInput {}

pub async fn settings(cx: &mut Cx<'_>, _input: NoInput) -> Result<Value, CommandError> {
    Ok(settings_view(
        &po_store::company_settings(&mut cx.tx).await?,
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Configure {
    enabled: bool,
}

/// Turn purchase orders on or off for the company. Off never blocks a
/// payment: the gate does nothing, and allocations already made stay on
/// record (rejecting or voiding a bill still releases them).
pub async fn configure(cx: &mut Cx<'_>, input: Configure) -> Result<Value, CommandError> {
    po_store::lock_company_settings(&mut cx.tx, cx.org).await?;
    let cur = po_store::company_settings(&mut cx.tx).await?;
    if cur.enabled == input.enabled {
        return Err(CommandError::Conflict(format!(
            "purchase orders are already {}",
            if cur.enabled { "on" } else { "off" }
        )));
    }
    po_store::set_company_settings(&mut cx.tx, cx.org, input.enabled, &cx.actor.name, cx.now)
        .await?;
    cx.emit(
        "po.settings_changed",
        cx.org,
        json!({ "from": { "enabled": cur.enabled }, "to": { "enabled": input.enabled } }),
    )
    .await?;
    settings(cx, NoInput {}).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Create {
    site_id: Option<Uuid>,
    vendor_reference: Option<String>,
    vendor_id: Uuid,
    po_number: String,
    currency: Option<String>,
    owner: Option<String>,
    authorized_cents: Option<Cents>,
    service_address: Option<String>,
    period_start: Option<NaiveDate>,
    period_end: Option<NaiveDate>,
    external_source: Option<String>,
    external_id: Option<String>,
    custom: Option<Value>,
    metadata: Option<Value>,
    #[serde(default)]
    lines: Vec<LineIn>,
}

fn combine_po_custom_input(
    custom: Option<Value>,
    metadata: Option<Value>,
) -> Result<Option<Value>, CommandError> {
    match (custom, metadata) {
        (None, None) => Ok(None),
        (Some(c), None) => Ok(Some(c)),
        (None, Some(m)) => Ok(Some(m)),
        (Some(c), Some(m)) => {
            let mut cm = c
                .as_object()
                .ok_or_else(|| CommandError::Invalid("custom must be an object".into()))?
                .clone();
            let mm = m
                .as_object()
                .ok_or_else(|| CommandError::Invalid("metadata must be an object".into()))?;
            for (k, v) in mm {
                if let Some(prev) = cm.get(k)
                    && prev != v
                {
                    return Err(CommandError::Invalid(format!(
                        "custom and metadata disagree on key {k:?}"
                    )));
                }
                cm.insert(k.clone(), v.clone());
            }
            Ok(Some(Value::Object(cm)))
        }
    }
}

pub async fn create(cx: &mut Cx<'_>, input: Create) -> Result<Value, CommandError> {
    ensure_enabled(cx).await?;
    let number = input.po_number.trim().to_owned();
    if number.is_empty() {
        return Err(CommandError::Invalid("po_number is required".into()));
    }
    store::get_vendor(&mut cx.tx, input.vendor_id)
        .await?
        .ok_or(CommandError::NotFound("vendor"))?;
    if po_store::po_by_number(&mut cx.tx, &number).await?.is_some() {
        return Err(CommandError::Conflict(format!(
            "a purchase order {number} already exists"
        )));
    }
    let cf_defs = super::custom_fields::load_defs(cx).await?;
    let custom_in = combine_po_custom_input(input.custom, input.metadata)?;
    let custom_outcome = super::custom_fields::validate_write(
        cx,
        &cf_defs,
        payvy_domain::custom_fields::EntityKind::PurchaseOrder,
        &json!({}),
        custom_in.as_ref(),
    )?;
    let external_source = text(input.external_source);
    let external_id = text(input.external_id);
    if let Some(source) = external_source.as_deref() {
        ensure_can_create(cx, source, input.vendor_id, false).await?;
    }
    let id = po_store::insert_po(
        &mut cx.tx,
        cx.org,
        &po_store::NewPo {
            vendor_id: input.vendor_id,
            po_number: &number,
            currency: &match &input.currency {
                Some(c) => payvy_domain::currency::normalize(c).ok_or_else(|| {
                    CommandError::Invalid(format!(
                        "currency {c:?} isn't an ISO 4217 code Payvy knows"
                    ))
                })?,
                None => "USD".to_owned(),
            },
            owner: text(input.owner).as_deref(),
            external_source: external_source.as_deref(),
            external_id: external_id.as_deref(),
            service_address: text(input.service_address).as_deref(),
            period_start: input.period_start,
            period_end: input.period_end,
            created_by: &cx.actor.name,
        },
        cx.now,
    )
    .await?;
    if custom_outcome.changed {
        store::custom_fields::set_po_metadata(&mut cx.tx, id, &custom_outcome.merged, cx.now)
            .await?;
    }
    if let Some(reference) = text(input.vendor_reference) {
        po_store::set_reference(&mut cx.tx, id, &reference).await?;
    }
    let po = must_po(cx, id).await?;
    super::sites::attach(cx, &po, input.site_id).await?;
    if let Some(a) = input.authorized_cents {
        make_revision(cx, &po, a, Some(lines(&input.lines)?), None).await?;
    } else if !input.lines.is_empty() {
        return Err(CommandError::Invalid(
            "lines need authorized_cents (a revision) to attach to".into(),
        ));
    }
    let mut created_payload = json!({ "po_number": number, "vendor_id": input.vendor_id });
    if !custom_outcome.after.is_empty() {
        created_payload["custom"] = Value::Object(custom_outcome.after);
    }
    cx.emit("po.created", id, created_payload).await?;
    {
        let fresh = must_po(cx, id).await?;
        view(cx, &fresh).await
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Update {
    po_id: Uuid,
    #[serde(default, deserialize_with = "some")]
    owner: Option<Option<String>>,
    authorized_cents: Option<Cents>,
    reason: Option<String>,
    #[serde(default, deserialize_with = "some")]
    service_address: Option<Option<String>>,
    #[serde(default, deserialize_with = "some")]
    period_start: Option<Option<NaiveDate>>,
    #[serde(default, deserialize_with = "some")]
    period_end: Option<Option<NaiveDate>>,
    custom: Option<Value>,
    metadata: Option<Value>,
    lines: Option<Vec<LineIn>>,
}

pub async fn update(cx: &mut Cx<'_>, input: Update) -> Result<Value, CommandError> {
    ensure_enabled(cx).await?;
    let po = must_po(cx, input.po_id).await?;
    if po.status == "closed" || po.status == "canceled" {
        return Err(CommandError::Conflict(format!(
            "PO {} is {}; it cannot change",
            po.po_number, po.status
        )));
    }
    let custom_in = combine_po_custom_input(input.custom, input.metadata)?;
    let custom_outcome = if let Some(ref c) = custom_in {
        let cf_defs = super::custom_fields::load_defs(cx).await?;
        Some(super::custom_fields::validate_write(
            cx,
            &cf_defs,
            payvy_domain::custom_fields::EntityKind::PurchaseOrder,
            &po.metadata,
            Some(c),
        )?)
    } else {
        None
    };
    let mut edited = false;
    if input.owner.is_some()
        || input.service_address.is_some()
        || input.period_start.is_some()
        || input.period_end.is_some()
    {
        po_store::update_po_details(
            &mut cx.tx,
            po.id,
            input.owner.clone().unwrap_or(po.owner.clone()).as_deref(),
            input
                .service_address
                .clone()
                .unwrap_or(po.service_address.clone())
                .as_deref(),
            input.period_start.unwrap_or(po.period_start),
            input.period_end.unwrap_or(po.period_end),
            cx.now,
        )
        .await?;
        edited = true;
    }
    if let Some(a) = input.authorized_cents {
        let po = must_po(cx, input.po_id).await?;
        make_revision(
            cx,
            &po,
            a,
            input.lines.as_deref().map(lines).transpose()?,
            input.reason.clone(),
        )
        .await?;
        cx.emit(
            "po.revised",
            po.id,
            json!({ "authorized_cents": a, "reason": input.reason }),
        )
        .await?;
        edited = true;
    } else if let Some(l) = &input.lines {
        let a = po
            .revision
            .as_ref()
            .map(|r| r.authorized_cents)
            .ok_or_else(|| {
                CommandError::Invalid("set authorized_cents before adding lines".to_owned())
            })?;
        let po = must_po(cx, input.po_id).await?;
        make_revision(cx, &po, a, Some(lines(l)?), input.reason.clone()).await?;
        cx.emit("po.revised", po.id, json!({ "reason": input.reason }))
            .await?;
        edited = true;
    }
    let mut custom_changed = false;
    if let Some(outcome) = custom_outcome {
        if outcome.changed {
            store::custom_fields::set_po_metadata(&mut cx.tx, po.id, &outcome.merged, cx.now)
                .await?;
            cx.emit(
                "po.custom_changed",
                po.id,
                json!({
                    "po_id": po.id,
                    "from": outcome.before,
                    "to": outcome.after,
                }),
            )
            .await?;
            custom_changed = true;
        } else if !edited {
            return Err(CommandError::Conflict("no custom fields changed".into()));
        }
    }
    // A person's edit holds the PO. A later sync that would change it waits.
    if edited {
        po_store::hold_for_person(&mut cx.tx, input.po_id, cx.now).await?;
    }
    let _ = custom_changed;
    {
        let fresh = must_po(cx, input.po_id).await?;
        view(cx, &fresh).await
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetCustom {
    po_id: Uuid,
    custom: Value,
}

/// Custom field values only, for an Admin or an agent. Unlike `po.update`
/// it changes nothing the sender sends, so it places no hold on the PO.
pub async fn set_custom(cx: &mut Cx<'_>, input: SetCustom) -> Result<Value, CommandError> {
    ensure_enabled(cx).await?;
    let po = must_po(cx, input.po_id).await?;
    if po.status == "closed" || po.status == "canceled" {
        return Err(CommandError::Conflict(format!(
            "PO {} is {}; it cannot change",
            po.po_number, po.status
        )));
    }
    let defs = super::custom_fields::load_defs(cx).await?;
    let outcome = super::custom_fields::validate_write(
        cx,
        &defs,
        payvy_domain::custom_fields::EntityKind::PurchaseOrder,
        &po.metadata,
        Some(&input.custom),
    )?;
    if !outcome.changed {
        return Err(CommandError::Conflict("no custom fields changed".into()));
    }
    store::custom_fields::set_po_metadata(&mut cx.tx, po.id, &outcome.merged, cx.now).await?;
    cx.emit(
        "po.custom_changed",
        po.id,
        json!({ "po_id": po.id, "from": outcome.before, "to": outcome.after }),
    )
    .await?;
    let fresh = must_po(cx, po.id).await?;
    view(cx, &fresh).await
}

/// Lift the hold a person's edit placed on a PO. An unchanged sync does not do this.
pub async fn release_hold(cx: &mut Cx<'_>, input: PoId) -> Result<Value, CommandError> {
    ensure_enabled(cx).await?;
    let po = must_po(cx, input.po_id).await?;
    if !po.person_hold {
        let mut fresh = view(cx, &po).await?;
        fresh["outcome"] = json!("unchanged");
        return Ok(fresh);
    }
    po_store::clear_person_hold(&mut cx.tx, po.id, cx.now).await?;
    cx.emit(
        "po.hold_cleared",
        po.id,
        json!({ "po_number": po.po_number }),
    )
    .await?;
    let po = must_po(cx, po.id).await?;
    let mut out = view(cx, &po).await?;
    out["outcome"] = json!("cleared");
    Ok(out)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PoId {
    po_id: Uuid,
}

pub async fn activate(cx: &mut Cx<'_>, input: PoId) -> Result<Value, CommandError> {
    ensure_enabled(cx).await?;
    let po = must_po(cx, input.po_id).await?;
    if po.status != "draft" {
        return Err(CommandError::Conflict(format!(
            "PO {} is {}; only a draft can be activated",
            po.po_number, po.status
        )));
    }
    let Some(owner) = text(po.owner.clone()) else {
        return Err(CommandError::Invalid(
            "a PO needs an owner before it can be activated".into(),
        ));
    };
    // The owner is accountable for the PO's exceptions, so it must be someone
    // who can sign in to this company now, not just a name.
    let people = store::people(&mut cx.tx, cx.org).await?;
    if !people.iter().any(|p| p.actor == owner) {
        return Err(CommandError::Invalid(format!(
            "the owner {owner:?} isn't a person in this company; set the owner to someone in Settings > People"
        )));
    }
    if po.revision.is_none() {
        return Err(CommandError::Invalid(
            "a PO needs an authorized amount (po.update with authorized_cents) before activation"
                .into(),
        ));
    }
    // Imported opening consumption must fit the budget it activates against:
    // refuse rather than activating a PO that starts over its ceiling.
    let amounts = po_store::amounts(&mut cx.tx, &po).await?;
    if amounts.committed_cents() > amounts.ceiling_cents() {
        return Err(CommandError::Conflict(format!(
            "PO {} has {} in opening consumption, over its authorized {} plus allowance {}. \
             Raise the authorized amount (po.update) or correct the import before activating",
            po.po_number,
            payvy_domain::workflow::dollars(amounts.committed_cents()),
            payvy_domain::workflow::dollars(amounts.authorized_cents),
            payvy_domain::workflow::dollars(amounts.allowance_cents)
        )));
    }
    po_store::set_status(
        &mut cx.tx,
        po.id,
        "active",
        Some(&cx.actor.name),
        None,
        cx.now,
    )
    .await?;
    cx.emit("po.activated", po.id, json!({ "po_number": po.po_number }))
        .await?;
    let fresh = must_po(cx, po.id).await?;
    let result = view(cx, &fresh).await?;
    and_auto_match(cx, result).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Close {
    po_id: Uuid,
    reason: String,
}

/// `po.close` and `po.cancel`. A person passes `po_id`. The authorized agent
/// key passes the external id, and only for its own source and a vendor on
/// that authorization. That path is refused while allocations are reserved
/// so a sync job leaves the PO for a person. A person's close still leaves
/// reserved allocations standing.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct End {
    po_id: Option<Uuid>,
    external_source: Option<String>,
    external_id: Option<String>,
    reason: String,
}

pub async fn close(
    cx: &mut Cx<'_>,
    input: End,
    status: &'static str,
) -> Result<Value, CommandError> {
    ensure_enabled(cx).await?;
    let reason = text(Some(input.reason))
        .ok_or_else(|| CommandError::Invalid("a reason is required".to_owned()))?;
    if input.po_id.is_some() && cx.actor.kind != store::ActorKind::Person {
        let name = if status == "closed" {
            "po.close"
        } else {
            "po.cancel"
        };
        return Err(CommandError::PersonOnly(name));
    }
    let by_external = input.po_id.is_none();
    let mut po = match (
        input.po_id,
        text(input.external_source),
        text(input.external_id),
    ) {
        (Some(id), None, None) => must_po(cx, id).await?,
        (None, Some(source), Some(ext)) => po_store::po_by_external(&mut cx.tx, &source, &ext)
            .await?
            .ok_or(CommandError::NotFound("purchase order"))?,
        _ => {
            return Err(CommandError::Invalid(
                "give po_id, or external_source and external_id".into(),
            ));
        }
    };
    if by_external {
        let locked = po_store::lock_pos(&mut cx.tx, &[po.id]).await?;
        po = locked
            .into_iter()
            .next()
            .ok_or(CommandError::NotFound("purchase order"))?;
        let source = po.external_source.as_deref().unwrap_or("");
        let allowed = match cx.actor.key_id {
            Some(key_id) if cx.actor.kind == store::ActorKind::Agent => {
                locked_key_can_end(cx, key_id, source, po.vendor_id).await?
            }
            _ => false,
        };
        if !allowed {
            return Err(CommandError::Conflict(
                "po_source: only the authorized key can close or cancel this source".into(),
            ));
        }
        let amounts = po_store::amounts(&mut cx.tx, &po).await?;
        if amounts.reserved_cents > 0 {
            return Err(CommandError::Conflict(format!(
                "allocations_reserved: PO {} has allocations reserved; leave it for a person",
                po.po_number
            )));
        }
        if po.status == status {
            let mut fresh = view(cx, &po).await?;
            fresh["outcome"] = json!("unchanged");
            return Ok(fresh);
        }
    }
    if po.status != "draft" && po.status != "active" && po.status != "suspended" {
        return Err(CommandError::Conflict(format!(
            "PO {} is already {}",
            po.po_number, po.status
        )));
    }
    // A person's close leaves reserved and consumed allocations standing.
    // Nothing is released implicitly. Their bills carry ineligible_po until
    // the allocation is reversed or a person permits the bill.
    po_store::set_status(&mut cx.tx, po.id, status, None, Some(&reason), cx.now).await?;
    let kind = if status == "closed" {
        "po.closed"
    } else {
        "po.canceled"
    };
    cx.emit(
        kind,
        po.id,
        json!({ "po_number": po.po_number, "reason": reason }),
    )
    .await?;
    {
        let fresh = must_po(cx, po.id).await?;
        view(cx, &fresh).await
    }
}

/// Pause an active PO: allocations already made stand, new ones are
/// refused, and its bills wait (a suspended_po exception) until a person
/// reactivates it or permits the bill with an override.
pub async fn suspend(cx: &mut Cx<'_>, input: Close) -> Result<Value, CommandError> {
    ensure_enabled(cx).await?;
    let reason = text(Some(input.reason))
        .ok_or_else(|| CommandError::Invalid("a reason is required".to_owned()))?;
    let po = must_po(cx, input.po_id).await?;
    if po.status != "active" {
        return Err(CommandError::Conflict(format!(
            "PO {} is {}; only an active PO can be suspended",
            po.po_number, po.status
        )));
    }
    po_store::set_status(&mut cx.tx, po.id, "suspended", None, Some(&reason), cx.now).await?;
    cx.emit(
        "po.suspended",
        po.id,
        json!({ "po_number": po.po_number, "reason": reason }),
    )
    .await?;
    {
        let fresh = must_po(cx, po.id).await?;
        view(cx, &fresh).await
    }
}

pub async fn reactivate(cx: &mut Cx<'_>, input: PoId) -> Result<Value, CommandError> {
    ensure_enabled(cx).await?;
    let po = must_po(cx, input.po_id).await?;
    if po.status != "suspended" {
        return Err(CommandError::Conflict(format!(
            "PO {} is {}; only a suspended PO can be reactivated",
            po.po_number, po.status
        )));
    }
    po_store::set_status(&mut cx.tx, po.id, "active", None, None, cx.now).await?;
    cx.emit(
        "po.reactivated",
        po.id,
        json!({ "po_number": po.po_number }),
    )
    .await?;
    let fresh = must_po(cx, po.id).await?;
    let result = view(cx, &fresh).await?;
    and_auto_match(cx, result).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Get {
    po_id: Option<Uuid>,
    external_source: Option<String>,
    external_id: Option<String>,
}

/// One PO by its Payvy id, or by the source system's own key
/// (`external_source` + `external_id`): exactly one of the two forms.
/// Any key that can read may use either form.
pub async fn get(cx: &mut Cx<'_>, input: Get) -> Result<Value, CommandError> {
    let po = match (
        input.po_id,
        text(input.external_source),
        text(input.external_id),
    ) {
        (Some(id), None, None) => must_po(cx, id).await?,
        (None, Some(source), Some(ext)) => po_store::po_by_external(&mut cx.tx, &source, &ext)
            .await?
            .ok_or(CommandError::NotFound("purchase order"))?,
        _ => {
            return Err(CommandError::Invalid(
                "give po_id, or external_source and external_id".into(),
            ));
        }
    };
    let mut out = view(cx, &po).await?;
    let (bills, paid_cents) = bills_paid(cx, &po).await?;
    let authorized = out["amounts"]["authorized_cents"].as_i64().unwrap_or(0);
    out["bills"] = json!(bills);
    out["paid_cents"] = json!(paid_cents);
    out["paid_in_full"] = json!(authorized > 0 && paid_cents >= authorized);
    Ok(out)
}

/// The bills standing on this PO (live allocations, oldest first) and how
/// much of it is paid now. "Paid now" is the bill's own state, as the rest
/// of the app reads it: a bill paid and then reopened (a returned ACH, a
/// reversed card charge) is not paid, and its share leaves `paid_cents`.
async fn bills_paid(
    cx: &mut Cx<'_>,
    po: &po_store::PurchaseOrder,
) -> Result<(Vec<Value>, Cents), CommandError> {
    let allocations = po_store::allocations_for(&mut cx.tx, po.id).await?;
    let outside = po_store::outside_payments_for_po(&mut cx.tx, po.id).await?;
    // One entry per bill, in the order its first live allocation came.
    let mut order: Vec<Uuid> = Vec::new();
    let mut allocated: BTreeMap<Uuid, Cents> = BTreeMap::new();
    for a in allocations.iter().filter(|a| a.state != "released") {
        if let Some(bill_id) = a.bill_id {
            if !allocated.contains_key(&bill_id) {
                order.push(bill_id);
            }
            *allocated.entry(bill_id).or_insert(0) += a.amount_cents;
        }
    }
    let mut bills = Vec::new();
    let mut paid_cents: Cents = 0;
    for bill_id in order {
        let Some(bill) = store::get_bill(&mut cx.tx, bill_id).await? else {
            continue;
        };
        let share = allocated[&bill_id];
        let paid = if bill.state == payvy_domain::bills::State::Paid {
            paid_cents += share;
            Some(paid_view(cx, &bill, &outside).await?)
        } else {
            None
        };
        // The funding-withdrawn notice, derived as on the bill: this
        // bill was released or paid, funding is required, it is not now
        // funded, and no override permitted it knowingly.
        let funding_notice = match funding_withdrawn_notice(cx, &bill).await? {
            Some(funding) => json!({ "reason": funding.withdrawal_reason }),
            None => Value::Null,
        };
        bills.push(json!({
            "bill_id": bill.id, "invoice_number": bill.invoice_number,
            "invoice_date": bill.invoice_date, "amount_cents": bill.amount_cents,
            "allocated_cents": share,
            "status": super::bills::evaluated_status_name(cx, &bill).await?,
            "paid": paid,
            "funding_withdrawn": funding_notice,
        }));
    }
    Ok((bills, paid_cents))
}

/// How a paid bill was paid, from what Payvy already records: the bill's
/// own paid fields, and `via` in the vocabulary its `bill.paid` events
/// already use (`bank`, `card`, `declaration`; a payment a person recorded
/// with `bill.mark_paid` carries that command's name).
async fn paid_view(
    cx: &mut Cx<'_>,
    bill: &store::Bill,
    outside: &[po_store::OutsidePayment],
) -> Result<Value, CommandError> {
    let reference = bill.paid_reference.clone();
    let (via, declaration_id) = if let Some(d) = outside.iter().find(|d| d.bill_id == Some(bill.id))
    {
        ("declaration", Some(d.id))
    } else if store::bill_payments(&mut cx.tx, bill.id)
        .await?
        .iter()
        .any(|p| p.status == "sent" && p.transaction_id.is_some() && p.transaction_id == reference)
    {
        ("bank", None)
    } else if store::cards::charge_for_bill(&mut cx.tx, bill.id)
        .await?
        .is_some_and(|c| reference.as_deref() == Some(c.transaction_id.as_str()))
    {
        ("card", None)
    } else {
        ("mark_paid", None)
    };
    let mut paid = json!({
        "paid_on": bill.paid_on, "method": bill.paid_method,
        "reference": reference, "via": via,
    });
    if let Some(id) = declaration_id {
        paid["declaration_id"] = json!(id);
    }
    Ok(paid)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct List {
    vendor_id: Option<Uuid>,
    q: Option<String>,
    custom: Option<Value>,
}

pub async fn list(cx: &mut Cx<'_>, input: List) -> Result<Value, CommandError> {
    let cf_defs = super::custom_fields::load_defs(cx).await?;
    let slots = super::custom_fields::parse_filter(
        &cf_defs,
        payvy_domain::custom_fields::EntityKind::PurchaseOrder,
        input.custom.as_ref(),
    )?;
    let text_keys = payvy_domain::custom_fields::text_keys_for(
        &cf_defs,
        payvy_domain::custom_fields::EntityKind::PurchaseOrder,
    );
    let q = text(input.q);
    let mut out = Vec::new();
    for po in po_store::list_pos_filtered(
        &mut cx.tx,
        input.vendor_id,
        q.as_deref(),
        &text_keys,
        &slots,
    )
    .await?
    {
        out.push(view(cx, &po).await?);
    }
    Ok(json!({ "purchase_orders": out }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Import {
    vendor_id: Uuid,
    po_number: String,
    external_source: String,
    external_id: String,
    owner: Option<String>,
    authorized_cents: Option<Cents>,
    opening_consumed_cents: Option<Cents>,
    source_allocation_id: Option<String>,
    service_address: Option<String>,
    period_start: Option<NaiveDate>,
    period_end: Option<NaiveDate>,
    #[serde(default)]
    lines: Vec<LineIn>,
}

/// Imports always land as drafts; recording an owner is not activation.
pub async fn import(cx: &mut Cx<'_>, input: Import) -> Result<Value, CommandError> {
    ensure_enabled(cx).await?;
    if let Some(po) = po_store::po_by_external(
        &mut cx.tx,
        input.external_source.trim(),
        input.external_id.trim(),
    )
    .await?
    {
        return view(cx, &po).await;
    }
    let created = create(
        cx,
        Create {
            site_id: None,
            vendor_reference: None,
            vendor_id: input.vendor_id,
            po_number: input.po_number,
            currency: None,
            owner: input.owner,
            authorized_cents: input.authorized_cents,
            service_address: input.service_address,
            period_start: input.period_start,
            period_end: input.period_end,
            external_source: Some(input.external_source.clone()),
            external_id: Some(input.external_id.clone()),
            custom: None,
            metadata: None,
            lines: input.lines,
        },
    )
    .await?;
    let id: Uuid = serde_json::from_value(created["id"].clone()).unwrap();
    if let Some(opening) = input.opening_consumed_cents
        && opening > 0
    {
        let po = must_po(cx, id).await?;
        let rev = po.revision.as_ref().ok_or_else(|| {
            CommandError::Invalid("opening consumption needs authorized_cents".to_owned())
        })?;
        po_store::insert_allocation(
            &mut cx.tx,
            cx.org,
            po.id,
            rev.id,
            None,
            opening,
            "consumed",
            "opening_consumption",
            &cx.actor.name,
            Some(input.external_source.trim()),
            Some(input.external_id.trim()),
            text(input.source_allocation_id.clone()).as_deref(),
            cx.now,
        )
        .await?;
    }
    {
        let fresh = must_po(cx, id).await?;
        view(cx, &fresh).await
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VendorSettingsIn {
    vendor_id: Uuid,
    require_po: Option<bool>,
    require_funding: Option<bool>,
    #[serde(default, deserialize_with = "some")]
    overage_cents_cap: Option<Option<Cents>>,
    #[serde(default, deserialize_with = "some")]
    overage_percent_bp: Option<Option<i32>>,
}

pub async fn vendor_settings(
    cx: &mut Cx<'_>,
    input: VendorSettingsIn,
) -> Result<Value, CommandError> {
    store::get_vendor(&mut cx.tx, input.vendor_id)
        .await?
        .ok_or(CommandError::NotFound("vendor"))?;
    let s = po_store::vendor_settings(&mut cx.tx, input.vendor_id).await?;
    Ok(
        json!({ "vendor_id": input.vendor_id, "require_po": s.require_po, "require_funding": s.require_funding, "overage_cents_cap": s.overage_cents_cap, "overage_percent_bp": s.overage_percent_bp }),
    )
}

pub async fn set_vendor_settings(
    cx: &mut Cx<'_>,
    input: VendorSettingsIn,
) -> Result<Value, CommandError> {
    ensure_enabled(cx).await?;
    // Lock before reading the base version so concurrent edits preserve each other's fields.
    if po_store::lock_vendors(&mut cx.tx, &[input.vendor_id]).await? == 0 {
        return Err(CommandError::NotFound("vendor"));
    }
    let cur = po_store::vendor_settings(&mut cx.tx, input.vendor_id).await?;
    let s = po_store::VendorSettings {
        require_po: input.require_po.unwrap_or(cur.require_po),
        require_funding: input.require_funding.unwrap_or(cur.require_funding),
        overage_cents_cap: input.overage_cents_cap.unwrap_or(cur.overage_cents_cap),
        overage_percent_bp: input.overage_percent_bp.unwrap_or(cur.overage_percent_bp),
    };
    if s.overage_cents_cap.is_some_and(|c| c < 0)
        || s.overage_percent_bp
            .is_some_and(|b| !(0..=10_000).contains(&b))
    {
        return Err(CommandError::Invalid(
            "overage caps must be 0 or more (percent in basis points, at most 10000)".into(),
        ));
    }
    po_store::set_vendor_settings(
        &mut cx.tx,
        cx.org,
        input.vendor_id,
        &s,
        &cx.actor.name,
        cx.now,
    )
    .await?;
    cx.emit("po.vendor_settings_set", input.vendor_id, json!({ "require_po": s.require_po, "require_funding": s.require_funding, "overage_cents_cap": s.overage_cents_cap, "overage_percent_bp": s.overage_percent_bp })).await?;
    vendor_settings(
        cx,
        VendorSettingsIn {
            vendor_id: input.vendor_id,
            require_po: None,
            require_funding: None,
            overage_cents_cap: None,
            overage_percent_bp: None,
        },
    )
    .await
}

// ── The enumerated policy registry ───────────────────────────────────────

use payvy_domain::purchase_orders::{
    FundingCounts, FundingStatus, OverPeriod, PaidOutside, PeriodRule, PoMatching, Policies,
    QuantityMatching,
};

fn policy_view(vendor_id: Option<Uuid>, v: Option<&po_store::PolicyVersion>) -> Value {
    let source = match v {
        Some(v) if v.vendor_id.is_some() => "vendor",
        Some(_) => "company",
        None => "default",
    };
    match v {
        Some(v) => json!({ "vendor_id": vendor_id, "source": source, "version": v.version,
            "over_period": v.over_period, "quantity_matching": v.quantity_matching,
            "paid_outside": v.paid_outside, "matching": v.matching,
            "period_rule": v.period_rule, "funding_counts": v.funding_counts,
            "site_expectation": v.site_expectation, "site_grace_days": v.site_grace_days,
            "site_tolerance_cents": v.site_tolerance_cents,
            "reason": v.reason,
            "updated_by": v.created_by, "updated_at": v.created_at }),
        None => json!({ "vendor_id": vendor_id, "source": source, "version": 0,
            "over_period": Policies::default().over_period.as_str(),
            "quantity_matching": Policies::default().quantity_matching.as_str(),
            "paid_outside": Policies::default().paid_outside.as_str(),
            "matching": Policies::default().matching.as_str(),
            "period_rule": Policies::default().period_rule.as_str(),
            "funding_counts": Policies::default().funding_counts.as_str(),
            "site_expectation": "flag_only", "site_grace_days": 10, "site_tolerance_cents": 0,
            "reason": null, "updated_by": null, "updated_at": null }),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PolicyIn {
    site_expectation: Option<String>,
    site_grace_days: Option<i32>,
    site_tolerance_cents: Option<i64>,
    vendor_id: Option<Uuid>,
    over_period: Option<String>,
    quantity_matching: Option<String>,
    paid_outside: Option<String>,
    matching: Option<String>,
    period_rule: Option<String>,
    funding_counts: Option<String>,
    reason: Option<String>,
}

pub async fn policy_get(cx: &mut Cx<'_>, input: PolicyIn) -> Result<Value, CommandError> {
    let v = match input.vendor_id {
        Some(vid) => {
            store::get_vendor(&mut cx.tx, vid)
                .await?
                .ok_or(CommandError::NotFound("vendor"))?;
            po_store::effective_policy(&mut cx.tx, vid).await?
        }
        None => po_store::current_policy(&mut cx.tx, None).await?,
    };
    Ok(policy_view(input.vendor_id, v.as_ref()))
}

/// A person's policy change is a new version; bills already created keep
/// the version they pinned. Asking for what is already in force is an
/// error, never a bare success.
pub async fn policy_set(cx: &mut Cx<'_>, input: PolicyIn) -> Result<Value, CommandError> {
    ensure_enabled(cx).await?;
    // The one named exception to "agents may not set policy": an agent
    // may set period_rule on a vendor, and only period_rule (with a reason).
    // Naming any other policy (including funding_counts) or omitting vendor_id
    // (company default) refuses the whole call and writes nothing.
    if cx.actor.kind == store::ActorKind::Agent {
        if input.vendor_id.is_none()
            || input.site_expectation.is_some()
            || input.site_grace_days.is_some()
            || input.site_tolerance_cents.is_some()
            || input.over_period.is_some()
            || input.quantity_matching.is_some()
            || input.paid_outside.is_some()
            || input.matching.is_some()
            || input.funding_counts.is_some()
        {
            return Err(CommandError::Forbidden(
                "agents may only set the period_rule policy; every other PO policy is a person's to set"
                    .into(),
            ));
        }
        if input.period_rule.is_some() && text(input.reason.clone()).is_none() {
            return Err(CommandError::Invalid(
                "an agent must give a reason for changing period_rule".into(),
            ));
        }
    }
    // Lock before reading the base version so concurrent edits preserve each other's fields.
    let cur = match input.vendor_id {
        Some(vid) => {
            if po_store::lock_vendors(&mut cx.tx, &[vid]).await? == 0 {
                return Err(CommandError::NotFound("vendor"));
            }
            po_store::effective_policy(&mut cx.tx, vid).await?
        }
        None => {
            po_store::lock_default_policy(&mut cx.tx, cx.org).await?;
            po_store::current_policy(&mut cx.tx, None).await?
        }
    };
    let prior_site = cur
        .as_ref()
        .map_or("flag_only", |p| p.site_expectation.as_str());
    let prior_grace = cur.as_ref().map_or(10, |p| p.site_grace_days);
    let prior_tolerance = cur.as_ref().map_or(0, |p| p.site_tolerance_cents);
    let site = input.site_expectation.as_deref().unwrap_or(prior_site);
    let grace = input.site_grace_days.unwrap_or(prior_grace);
    let tolerance = input.site_tolerance_cents.unwrap_or(prior_tolerance);
    if !matches!(site, "flag_only" | "enforce") || grace < 0 || tolerance < 0 {
        return Err(CommandError::Invalid("site_expectation is flag_only or enforce, with nonnegative grace days and tolerance cents".into()));
    }
    let cur_policies = policies_of(cur.as_ref());
    let next_over = match input.over_period.as_deref() {
        Some(s) => OverPeriod::parse(s).ok_or_else(|| {
            CommandError::Invalid("over_period is flag_only or require_full_cover".into())
        })?,
        None => cur_policies.over_period,
    };
    let next_qty = match input.quantity_matching.as_deref() {
        Some(s) => QuantityMatching::parse(s).ok_or_else(|| {
            CommandError::Invalid("quantity_matching is flag_only or enforce".into())
        })?,
        None => cur_policies.quantity_matching,
    };
    let next_paid_outside = match input.paid_outside.as_deref() {
        Some(s) => PaidOutside::parse(s).ok_or_else(|| {
            CommandError::Invalid("paid_outside is person_confirms or accept_from_source".into())
        })?,
        None => cur_policies.paid_outside,
    };
    let next_matching = match input.matching.as_deref() {
        Some(s) => PoMatching::parse(s)
            .ok_or_else(|| CommandError::Invalid("matching is plain, suggest, or auto".into()))?,
        None => cur_policies.matching,
    };
    let next_period = match input.period_rule.as_deref() {
        Some(s) => PeriodRule::parse(s).ok_or_else(|| {
            CommandError::Invalid("period_rule is invoice_date or nearest_start".into())
        })?,
        None => cur_policies.period_rule,
    };
    let next_funding_counts = match input.funding_counts.as_deref() {
        Some(s) => FundingCounts::parse(s)
            .ok_or_else(|| CommandError::Invalid("funding_counts is settled or held".into()))?,
        None => cur_policies.funding_counts,
    };
    if site == prior_site
        && grace == prior_grace
        && tolerance == prior_tolerance
        && next_over == cur_policies.over_period
        && next_qty == cur_policies.quantity_matching
        && next_paid_outside == cur_policies.paid_outside
        && next_matching == cur_policies.matching
        && next_period == cur_policies.period_rule
        && next_funding_counts == cur_policies.funding_counts
    {
        return Err(CommandError::Conflict(if input.vendor_id.is_some() {
            "these policies are already in force for this vendor".into()
        } else {
            "these company default policies are already in force".into()
        }));
    }
    let reason = text(input.reason);
    let v = po_store::set_policy(
        &mut cx.tx,
        cx.org,
        input.vendor_id,
        next_over.as_str(),
        next_qty.as_str(),
        next_paid_outside.as_str(),
        next_matching.as_str(),
        next_period.as_str(),
        next_funding_counts.as_str(),
        site,
        grace,
        tolerance,
        reason.as_deref(),
        &cx.actor.name,
        cx.now,
    )
    .await?;
    cx.emit(
        "po.policy_changed",
        input.vendor_id.unwrap_or(cx.org),
        json!({ "vendor_id": input.vendor_id, "version": v.version,
                "from": { "site_expectation": prior_site, "site_grace_days": prior_grace, "site_tolerance_cents": prior_tolerance,
                          "over_period": cur_policies.over_period.as_str(),
                          "quantity_matching": cur_policies.quantity_matching.as_str(),
                          "paid_outside": cur_policies.paid_outside.as_str(),
                          "matching": cur_policies.matching.as_str(),
                          "period_rule": cur_policies.period_rule.as_str(),
                          "funding_counts": cur_policies.funding_counts.as_str() },
                "to": { "site_expectation": site, "site_grace_days": grace, "site_tolerance_cents": tolerance,
                        "over_period": next_over.as_str(),
                        "quantity_matching": next_qty.as_str(),
                        "paid_outside": next_paid_outside.as_str(),
                        "matching": next_matching.as_str(),
                        "period_rule": next_period.as_str(),
                        "funding_counts": next_funding_counts.as_str() },
                "reason": reason }),
    )
    .await?;
    Ok(policy_view(input.vendor_id, Some(&v)))
}

fn policies_of(v: Option<&po_store::PolicyVersion>) -> Policies {
    match v {
        Some(v) => Policies {
            sites: payvy_domain::purchase_orders::SitePolicy {
                enforce: v.site_expectation == "enforce",
                grace_days: v.site_grace_days,
                tolerance_cents: v.site_tolerance_cents,
            },
            over_period: OverPeriod::parse(&v.over_period).unwrap_or(OverPeriod::FlagOnly),
            quantity_matching: QuantityMatching::parse(&v.quantity_matching)
                .unwrap_or(QuantityMatching::FlagOnly),
            paid_outside: PaidOutside::parse(&v.paid_outside)
                .unwrap_or(PaidOutside::PersonConfirms),
            matching: PoMatching::parse(&v.matching).unwrap_or(PoMatching::Suggest),
            period_rule: PeriodRule::parse(&v.period_rule).unwrap_or(PeriodRule::InvoiceDate),
            funding_counts: FundingCounts::parse(&v.funding_counts)
                .unwrap_or(FundingCounts::Settled),
        },
        None => Policies::default(),
    }
}

/// The policies a bill is judged by: the version it pinned at creation.
/// No pin (every bill before the registry) reads the defaults — a later
/// policy change never rewrites a bill in flight.
async fn policies_for_bill(
    cx: &mut Cx<'_>,
    bill: &store::Bill,
) -> Result<(Policies, Option<i32>), CommandError> {
    if let Some(f) = &cx.bill_inputs {
        let policy = bill.policy_version_id.and_then(|id| f.policies.get(&id));
        return Ok((policies_of(policy), policy.map(|p| p.version)));
    }
    match bill.policy_version_id {
        Some(id) => {
            let v = po_store::policy_by_id(&mut cx.tx, id).await?;
            Ok((policies_of(v.as_ref()), v.map(|v| v.version)))
        }
        None => Ok((Policies::default(), None)),
    }
}

/// Allocations whose PO's service period does not contain the bill's
/// invoice date, with the PO they belong to.
async fn over_period_allocations(
    cx: &mut Cx<'_>,
    bill: &store::Bill,
    allocs: &[po_store::Allocation],
) -> Result<Vec<(po_store::Allocation, po_store::PurchaseOrder)>, CommandError> {
    // Judged by the bill's pinned period rule: under nearest_start an
    // allocation the PO can take is not out of period.
    let (policies, _) = policies_for_bill(cx, bill).await?;
    let mut out = Vec::new();
    for a in allocs {
        if let Some(po) = bill_po(cx, a.po_id).await?
            && payvy_domain::purchase_orders::allocation_outside(
                po.period_start,
                po.period_end,
                bill.invoice_date,
                policies.period_rule,
            )
        {
            out.push((a.clone(), po));
        }
    }
    Ok(out)
}

/// Quantity matching for one bill against one PO: the findings and the
/// ordered/billed/remaining rows a person reads. Empty when the PO's lines
/// carry no quantities — those lines are amount-only in v1's terms.
async fn quantity_check(
    cx: &mut Cx<'_>,
    bill: &store::Bill,
    po: &po_store::PurchaseOrder,
) -> Result<(Vec<payvy_domain::quantity::Finding>, Vec<Value>), CommandError> {
    use payvy_domain::invoice_evidence::format_micro;
    use payvy_domain::quantity::{self, OrderedLine};
    let Some(rev) = &po.revision else {
        return Ok((Vec::new(), Vec::new()));
    };
    let ordered: Vec<OrderedLine> = match &cx.bill_inputs {
        Some(f) => f.po_lines.get(&rev.id).cloned().unwrap_or_default(),
        None => po_store::lines_for(&mut cx.tx, rev.id).await?,
    }
    .into_iter()
    .filter_map(|l| {
        l.quantity.map(|q| OrderedLine {
            description: l.description,
            unit: l.unit,
            ordered_micro: (q * 1_000_000.0).round() as i64,
            unit_price_cents: l.unit_price_cents,
        })
    })
    .collect();
    if ordered.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }
    // "Prior" is bills that allocated to this PO before this one did —
    // a later bill never makes an earlier bill retroactively over. Each
    // bill's lines count only in the share this PO carries of it (its
    // allocations ÷ its amount), so a bill split across POs isn't
    // counted in full against each. Unallocated (a preview): every
    // allocated bill is prior, at full share for this bill.
    let stakes = match &cx.bill_inputs {
        Some(f) => f.stakes.get(&po.id).cloned().unwrap_or_default(),
        None => po_store::allocated_bill_lines(&mut cx.tx, po.id).await?,
    };
    let mine = stakes.iter().find(|s| s.bill_id == bill.id);
    let raw_current = if cx.bill_inputs.is_some() {
        mine.map(|b| b.lines.clone()).unwrap_or_default()
    } else {
        store::bill_lines(&mut cx.tx, bill.id).await?
    };
    let current: Vec<_> = raw_current
        .iter()
        .map(|l| match mine {
            Some(s) => quantity::scaled(l, s.allocated_cents, s.total_allocated_cents),
            None => l.clone(),
        })
        .collect();
    let mut prior = Vec::new();
    for s in &stakes {
        if s.bill_id == bill.id {
            continue;
        }
        if let Some(m) = mine
            && s.first_seq >= m.first_seq
        {
            continue;
        }
        prior.extend(
            s.lines
                .iter()
                .map(|l| quantity::scaled(l, s.allocated_cents, s.total_allocated_cents)),
        );
    }
    let findings = quantity::evaluate(&ordered, &prior, &current);
    let before = quantity::billed_micro(&ordered, &prior);
    let this_bill = quantity::billed_micro(&ordered, &current);
    let rows = ordered
        .iter()
        .enumerate()
        .map(|(i, o)| {
            json!({ "po_number": po.po_number, "description": o.description,
                "unit": o.unit, "ordered": format_micro(o.ordered_micro),
                "billed": format_micro(before[i] + this_bill[i]),
                "remaining": format_micro(quantity::remaining_micro(o.ordered_micro, before[i], this_bill[i])),
                "unit_price_cents": o.unit_price_cents })
        })
        .collect();
    Ok((findings, rows))
}

/// The structured identity of a blocking finding, for an override's
/// fingerprint: PO, line, unit, the billed position and the rates — never
/// the human-readable text, which may be reworded without changing what
/// was permitted.
fn scope_key(po: &po_store::PurchaseOrder, f: &payvy_domain::quantity::Finding) -> String {
    use payvy_domain::quantity::Finding;
    match f {
        Finding::QuantityOver {
            description,
            unit,
            ordered_micro,
            billed_before_micro,
            this_bill_micro,
        } => format!(
            "qty:{}:{}:{}:{}:{}",
            po.id,
            payvy_domain::bills::invoice_key(description),
            unit.as_deref().unwrap_or(""),
            ordered_micro,
            billed_before_micro + this_bill_micro
        ),
        Finding::RateMismatch {
            description,
            ordered_cents,
            billed_cents,
        } => format!(
            "rate:{}:{}:{}:{}",
            po.id,
            payvy_domain::bills::invoice_key(description),
            ordered_cents,
            billed_cents
        ),
        Finding::UnmatchedLine { .. } | Finding::AmbiguousLine { .. } => String::new(),
    }
}

fn finding_detail(f: &payvy_domain::quantity::Finding) -> String {
    use payvy_domain::invoice_evidence::format_micro;
    use payvy_domain::quantity::Finding;
    match f {
        Finding::QuantityOver {
            description,
            ordered_micro,
            billed_before_micro,
            this_bill_micro,
            ..
        } => format!(
            "{description}: {} ordered, {} billed before this bill, {} on it",
            format_micro(*ordered_micro),
            format_micro(*billed_before_micro),
            format_micro(*this_bill_micro)
        ),
        Finding::RateMismatch {
            description,
            ordered_cents,
            billed_cents,
        } => format!(
            "{description}: billed at {} against a PO rate of {}",
            payvy_domain::workflow::dollars(*billed_cents),
            payvy_domain::workflow::dollars(*ordered_cents)
        ),
        Finding::UnmatchedLine { description } => {
            format!("{description}: no PO line matches this bill line")
        }
        Finding::AmbiguousLine { description } => {
            format!("{description}: more than one PO line matches this bill line")
        }
    }
}

// Use the same comparison keys for typed quotes, stored readings and text selected in the viewer.
struct OrderIdentifiers {
    number: String,
    address: Option<String>,
    references: Vec<String>,
    can_teach: bool,
}

impl OrderIdentifiers {
    fn new(po: &po_store::PurchaseOrder, site: Option<&store::sites::Site>) -> Self {
        Self {
            number: reference_key(&po.po_number),
            address: po.service_address.as_deref().and_then(street_key),
            can_teach: site.is_some_and(|s| s.reference_key.is_none()),
            references: [
                po.vendor_reference.as_deref(),
                site.and_then(|s| s.vendor_reference.as_deref()),
            ]
            .into_iter()
            .flatten()
            .map(reference_key)
            .filter(|key| !key.is_empty())
            .collect(),
        }
    }

    fn evidence(&self, field: &str, key: &str) -> EvidenceFit {
        if key.is_empty() {
            return EvidenceFit::Differs;
        }
        match field {
            "service_address" if self.address.as_deref() == Some(key) => EvidenceFit::Matches,
            "po_reference" | "vendor_reference"
                if self.number == key || self.references.iter().any(|r| r == key) =>
            {
                EvidenceFit::Matches
            }
            "vendor_reference" if self.can_teach => EvidenceFit::Teaches,
            _ => EvidenceFit::Differs,
        }
    }

    fn printed_in(&self, text: &InvoiceTextKeys<'_>) -> EvidenceChecks {
        EvidenceChecks {
            po_reference: text.references.contains_key(&self.number),
            service_address: self
                .address
                .as_ref()
                .is_some_and(|key| text.streets.contains_key(key)),
            vendor_reference: self
                .references
                .iter()
                .any(|key| text.references.contains_key(key)),
        }
    }
}

// Keep the original printed spelling for the warning. Several occurrences of
// the same key agree; two different keys never select a location by text alone.
#[derive(Default)]
struct InvoiceTextKeys<'a> {
    streets: BTreeMap<String, &'a str>,
    references: BTreeMap<String, &'a str>,
}

impl<'a> InvoiceTextKeys<'a> {
    fn from_pages(pages: impl IntoIterator<Item = &'a str>) -> Self {
        let mut keys = Self::default();
        for line in pages.into_iter().flat_map(str::lines) {
            for value in std::iter::once(line).chain(line.split_once(':').map(|(_, value)| value)) {
                let value = value.trim();
                if let Some(key) = street_key(value) {
                    keys.streets.insert(key, value);
                }
            }
            for word in line.split(|c: char| c.is_whitespace() || ":;,=()[]{}".contains(c)) {
                let key = reference_key(word);
                if key.chars().count() >= 5 {
                    keys.references.entry(key).or_insert(word);
                }
            }
        }
        keys
    }

    fn unique_quote(
        index: &BTreeMap<String, &'a str>,
        keys: impl IntoIterator<Item = String>,
    ) -> Option<&'a str> {
        let mut matches = keys.into_iter().filter_map(|key| index.get(&key).copied());
        let first = matches.next()?;
        matches.all(|quote| quote == first).then_some(first)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum EvidenceFit {
    Differs,
    Teaches,
    Matches,
}

fn evidence_key(field: &str, value: &str) -> String {
    if field == "service_address" {
        street_key(value).unwrap_or_default()
    } else {
        reference_key(value)
    }
}

#[derive(Default, serde::Serialize)]
struct EvidenceChecks {
    po_reference: bool,
    service_address: bool,
    vendor_reference: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MatchEvidence {
    po_id: Uuid,
    #[serde(default)]
    po_reference: String,
    #[serde(default)]
    service_address: String,
    #[serde(default)]
    vendor_reference: String,
}

pub async fn match_evidence(cx: &mut Cx<'_>, input: MatchEvidence) -> Result<Value, CommandError> {
    let po = must_po(cx, input.po_id).await?;
    let site = match po.site_id {
        Some(id) => store::sites::get(&mut cx.tx, id)
            .await?
            .filter(|s| s.retired_at.is_none()),
        None => None,
    };
    let identifiers = OrderIdentifiers::new(&po, site.as_ref());
    let fields = [
        ("po_reference", input.po_reference),
        ("service_address", input.service_address),
        ("vendor_reference", input.vendor_reference),
    ];
    let matches: BTreeMap<_, _> = fields
        .into_iter()
        .map(|(field, value)| {
            (
                field,
                identifiers.evidence(field, &evidence_key(field, &value)),
            )
        })
        .collect();
    Ok(json!({ "matches": matches }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Preview {
    bill_id: Uuid,
    invoice_text: Option<String>,
    po_number: Option<String>,
}

pub async fn match_preview(cx: &mut Cx<'_>, input: Preview) -> Result<Value, CommandError> {
    let bill = store::get_bill(&mut cx.tx, input.bill_id)
        .await?
        .ok_or(CommandError::NotFound("bill"))?;
    let existing: Cents = po_store::allocations_for_bill(&mut cx.tx, bill.id)
        .await?
        .iter()
        .map(|a| a.amount_cents)
        .sum();
    let payable = super::bills::payable(cx, bill.id, bill.amount_cents)
        .await?
        .payable_cents;
    let remaining = payable - existing;
    let mut candidates = Vec::new();
    let mut any_available = false;
    let reading = super::extract::bill_reading(cx, &bill)
        .await?
        .map(|(_, ex)| ex);
    let hint = |key: &str| {
        reading
            .as_ref()
            .and_then(|r| {
                r.draft
                    .as_ref()
                    .and_then(|v| v[key].as_str())
                    .or_else(|| r.answer.as_ref().and_then(|v| v[key].as_str()))
            })
            .filter(|s| !s.trim().is_empty())
    };
    let number = hint("po_number").or(bill.po_reference.as_deref());
    let source_pages = reading
        .as_ref()
        .and_then(|r| r.analysis.as_ref())
        .and_then(|a| a["source_pages"].as_array());
    let invoice_text = InvoiceTextKeys::from_pages(
        source_pages
            .into_iter()
            .flatten()
            .filter_map(|p| p["text"].as_str())
            .chain(input.invoice_text.as_deref()),
    );
    let active: Vec<_> = po_store::list_pos(&mut cx.tx, Some(bill.vendor_id))
        .await?
        .into_iter()
        .filter(|po| po.status == "active")
        .collect();
    let sites = store::sites::list(&mut cx.tx, bill.vendor_id).await?;
    let address = hint("service_address")
        .or(bill.service_address.as_deref())
        .or_else(|| {
            InvoiceTextKeys::unique_quote(
                &invoice_text.streets,
                active
                    .iter()
                    .filter_map(|p| p.service_address.as_deref().and_then(street_key))
                    .chain(
                        sites
                            .iter()
                            .filter(|s| s.retired_at.is_none())
                            .map(|s| s.street_key.clone()),
                    ),
            )
        });
    let account = hint("account_number");
    let vendor_reference = hint("vendor_reference");
    let reference = vendor_reference.or(account).or(number).or_else(|| {
        InvoiceTextKeys::unique_quote(
            &invoice_text.references,
            active
                .iter()
                .flat_map(|p| {
                    std::iter::once(p.po_number.as_str()).chain(p.vendor_reference.as_deref())
                })
                .map(reference_key)
                .chain(
                    sites
                        .iter()
                        .filter(|s| s.retired_at.is_none())
                        .filter_map(|s| s.reference_key.clone()),
                ),
        )
    });
    let printed_reference_key = reference.map(reference_key).filter(|key| !key.is_empty());
    let printed_street = address.and_then(street_key);
    let address_site = super::sites::plain_site(&sites, address, None);
    let reference_site = super::sites::plain_site(&sites, None, reference);
    let hinted_site = match (address_site, reference_site) {
        (Some(a), Some(r)) if a.id != r.id => None,
        (a, r) => a.or(r),
    };
    let (bill_policies, _) = policies_for_bill(cx, &bill).await?;
    for po in active {
        let amounts = po_store::amounts(&mut cx.tx, &po).await?;
        let proposed = remaining.min(amounts.available_cents()).max(0);
        if proposed > 0 {
            any_available = true;
        }
        let (qty_findings, _) = quantity_check(cx, &bill, &po).await?;
        let site = sites
            .iter()
            .find(|s| Some(s.id) == po.site_id && s.retired_at.is_none());
        let identifiers = OrderIdentifiers::new(&po, site);
        let same_address = printed_street.is_some() && printed_street == identifiers.address;
        let mut printed = identifiers.printed_in(&invoice_text);
        printed.service_address |= same_address;
        for key in [number, account, vendor_reference]
            .into_iter()
            .flatten()
            .map(reference_key)
            .filter(|k| !k.is_empty())
        {
            printed.po_reference |= key == identifiers.number;
            printed.vendor_reference |= identifiers.references.contains(&key);
        }
        let matches_warning_reference = printed_reference_key
            .as_ref()
            .is_some_and(|key| identifiers.evidence("po_reference", key) == EvidenceFit::Matches);
        let same_reference = printed.po_reference || printed.vendor_reference;
        let reference_conflict = printed_reference_key.is_some()
            && !identifiers.references.is_empty()
            && !same_reference;
        let over_period = payvy_domain::purchase_orders::allocation_outside(
            po.period_start,
            po.period_end,
            bill.invoice_date,
            bill_policies.period_rule,
        );
        // A final period matches an invoice that still fits in what is left
        // when the service window fits. The address is on the PO for the
        // person reviewing the match. Leftover stays until they close it.
        let final_match = po.final_period && !over_period && payable <= amounts.available_cents();
        candidates.push(json!({
            "po_id": po.id, "po_number": po.po_number,
            "vendor_reference": po.vendor_reference,
            "service_address": po.service_address,
            "period_start": po.period_start,
            "period_end": po.period_end,
            "final_period": po.final_period,
            "final_match": final_match,
            "printed": printed,
            "can_teach_reference": identifiers.can_teach,
            "same_site": hinted_site.is_some_and(|s| Some(s.id) == po.site_id),
            "same_address": same_address,
            "same_reference": same_reference,
            "matches_warning_reference":matches_warning_reference,
            "address_conflict": printed_street.is_some() && identifiers.address.is_some() && !same_address,
            "reference_conflict": reference_conflict,
            "in_period": (po.period_start.is_some() || po.period_end.is_some()) && !payvy_domain::purchase_orders::outside_period(po.period_start, po.period_end, bill.invoice_date),
            "verified_reference": input.po_number.is_some() && (
                input.po_number.as_deref() == Some(po.po_number.as_str())
                    || input.po_number.as_deref() == po.vendor_reference.as_deref()
            ),
            "available_cents": amounts.available_cents(),
            "proposed_cents": proposed,
            "over_period": over_period,
            "quantity_findings": qty_findings.iter()
                .map(|f| json!({ "kind": f.kind(), "detail": finding_detail(f) }))
                .collect::<Vec<_>>(),
            "exception": if proposed >= remaining { Value::Null } else { json!("over_available") },
        }));
    }
    let exception = if candidates.is_empty() {
        json!("no_po")
    } else if !any_available && remaining > 0 {
        json!("over_available")
    } else {
        Value::Null
    };
    Ok(
        json!({ "bill_id": bill.id, "bill_amount_cents": bill.amount_cents,
        "already_allocated_cents": existing, "remaining_cents": remaining,
        "candidates": candidates, "invoice_address":address, "invoice_reference":reference, "exception": exception, "reserves_nothing": true }),
    )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Apply {
    bill_id: Uuid,
    allocations: Vec<AllocIn>,
    #[serde(default)]
    evidence: Vec<EvidenceIn>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EvidenceIn {
    field: String,
    quote: String,
    page: Option<u32>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AllocIn {
    po_id: Uuid,
    amount_cents: Cents,
}

/// Atomic across POs: lock in sorted order, validate the whole set, then
/// reserve everything or nothing (the transaction rolls back on any error).
pub async fn match_apply(cx: &mut Cx<'_>, input: Apply) -> Result<Value, CommandError> {
    use payvy_domain::workflow::dollars;

    ensure_enabled(cx).await?;
    if input.allocations.is_empty() {
        return Err(CommandError::Invalid(
            "Choose at least one purchase order to match.".into(),
        ));
    }
    let bill = store::get_bill(&mut cx.tx, input.bill_id)
        .await?
        .ok_or(CommandError::NotFound("bill"))?;
    let mut by_po: BTreeMap<Uuid, Cents> = BTreeMap::new();
    for a in &input.allocations {
        if a.amount_cents <= 0 {
            return Err(CommandError::Invalid(
                "Enter a positive amount for each purchase order.".into(),
            ));
        }
        *by_po.entry(a.po_id).or_default() += a.amount_cents;
    }
    if !input.evidence.is_empty() {
        po_store::lock_outside_payments(&mut cx.tx, cx.org).await?;
    }
    let ids: Vec<Uuid> = by_po.keys().copied().collect();
    let locked = po_store::lock_pos(&mut cx.tx, &ids).await?;
    if locked.len() != ids.len() {
        return Err(CommandError::NotFound("purchase order"));
    }
    let existing: Cents = po_store::allocations_for_bill(&mut cx.tx, bill.id)
        .await?
        .iter()
        .map(|a| a.amount_cents)
        .sum();
    let total: Cents = by_po.values().sum();
    let payable_cents = super::bills::payable(cx, bill.id, bill.amount_cents)
        .await?
        .payable_cents;
    if existing == payable_cents {
        return Err(CommandError::Conflict(format!(
            "This bill is already matched for {}, which is all it pays.",
            dollars(existing)
        )));
    }
    if existing + total > payable_cents {
        return Err(CommandError::Conflict(format!(
            "That would match {} against a bill that pays {}.",
            dollars(existing + total),
            dollars(payable_cents)
        )));
    }
    // Validate everything before reserving anything.
    let mut amounts_by_po = BTreeMap::new();
    for po in &locked {
        if po.status != "active" {
            return Err(CommandError::Conflict(format!(
                "Purchase order {} is {}. Choose an active purchase order.",
                po.po_number, po.status
            )));
        }
        if po.vendor_id != bill.vendor_id {
            return Err(CommandError::Conflict(format!(
                "Purchase order {} belongs to a different vendor than this bill.",
                po.po_number
            )));
        }
        if po.currency != bill.currency {
            return Err(CommandError::Conflict(format!(
                "Purchase order {} is in {} and this bill is in {}; a bill only matches purchase orders in its own currency.",
                po.po_number, po.currency, bill.currency
            )));
        }
        let amounts = po_store::amounts(&mut cx.tx, po).await?;
        if !amounts.can_reserve(by_po[&po.id]) {
            return Err(CommandError::Conflict(format!(
                "Purchase order {} has {} available. It cannot cover {}.",
                po.po_number,
                dollars(amounts.available_cents()),
                dollars(by_po[&po.id])
            )));
        }
        amounts_by_po.insert(po.id, amounts);
    }
    let mut made = Vec::new();
    for po in &locked {
        let rev = po.revision.as_ref().expect("active PO has a revision");
        let id = po_store::insert_allocation(
            &mut cx.tx,
            cx.org,
            po.id,
            rev.id,
            Some(bill.id),
            by_po[&po.id],
            "reserved",
            "match",
            &cx.actor.name,
            None,
            None,
            None,
            cx.now,
        )
        .await?;
        made.push(json!({ "allocation_id": id, "po_id": po.id, "po_number": po.po_number, "amount_cents": by_po[&po.id], "state": "reserved" }));
        cx.emit(
            "po.match_applied",
            po.id,
            json!({ "bill_id": bill.id, "allocation_id": id, "amount_cents": by_po[&po.id] }),
        )
        .await?;
    }
    let tags = save_evidence_tags(cx, &bill, &locked, &input.evidence).await?;
    if let Some(error) = tags.first_error {
        return Err(error);
    }
    let examples = tags.examples;
    po_store::supersede_open_po_match_suggestion(&mut cx.tx, bill.id).await?;
    let mut out = json!({ "bill_id": bill.id, "bill_amount_cents": bill.amount_cents,
        "allocated_cents": existing + total, "uncovered_cents": payable_cents - existing - total,
        "allocations": made });
    if !examples.is_empty() {
        out["examples"] = json!(examples);
    }
    Ok(out)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AllocId {
    allocation_id: Uuid,
    reason: Option<String>,
}

pub async fn allocation_accept(cx: &mut Cx<'_>, input: AllocId) -> Result<Value, CommandError> {
    ensure_enabled(cx).await?;
    let a = po_store::get_allocation(&mut cx.tx, input.allocation_id)
        .await?
        .ok_or(CommandError::NotFound("allocation"))?;
    if a.state != "reserved" {
        return Err(CommandError::Conflict(format!(
            "allocation is {}; only a reserved one can be accepted",
            a.state
        )));
    }
    po_store::set_allocation_state(&mut cx.tx, a.id, "consumed", &cx.actor.name, None, cx.now)
        .await?;
    cx.emit(
        "po.allocation_accepted",
        a.po_id,
        json!({ "allocation_id": a.id, "bill_id": a.bill_id, "amount_cents": a.amount_cents }),
    )
    .await?;
    {
        let fresh = must_po(cx, a.po_id).await?;
        view(cx, &fresh).await
    }
}

pub async fn allocation_reverse(cx: &mut Cx<'_>, input: AllocId) -> Result<Value, CommandError> {
    ensure_enabled(cx).await?;
    let reason = text(input.reason)
        .ok_or_else(|| CommandError::Invalid("a reason is required".to_owned()))?;
    let a = po_store::get_allocation(&mut cx.tx, input.allocation_id)
        .await?
        .ok_or(CommandError::NotFound("allocation"))?;
    if a.state == "released" {
        return Err(CommandError::Conflict(
            "allocation is already released".into(),
        ));
    }
    po_store::set_allocation_state(
        &mut cx.tx,
        a.id,
        "released",
        &cx.actor.name,
        Some(&reason),
        cx.now,
    )
    .await?;
    cx.emit("po.allocation_released", a.po_id, json!({ "allocation_id": a.id, "bill_id": a.bill_id, "amount_cents": a.amount_cents, "reason": reason })).await?;
    {
        let fresh = must_po(cx, a.po_id).await?;
        view(cx, &fresh).await
    }
}

// ── Exceptions, overrides and the payment gate ─────────────────────────────

pub struct Exception {
    pub kind: &'static str,
    pub excess_cents: Cents,
    pub detail: String,
    /// What an override binds to beyond the bill and its allocations: for
    /// quantity exceptions, every blocking finding, so an override made
    /// against one finding never silently permits a different one. Empty
    /// for the other kinds (their fingerprints are unchanged).
    pub scope: String,
}

/// The family an override binds to: `uncovered` and `over_available` are
/// one shortfall seen from two sides of the vendor's remaining room, which
/// changes as other bills reserve and POs are added or closed — without
/// anything about this bill changing. An override permits the shortfall,
/// so it must survive the flip; other kinds bind as themselves. The
/// family's name is `uncovered`, so fingerprints written before
/// `over_available` existed keep matching.
fn override_family(kind: &str) -> &str {
    match kind {
        "uncovered" | "over_available" => "uncovered",
        other => other,
    }
}

fn fingerprint(
    bill: &store::Bill,
    kind: &str,
    allocs: &[po_store::Allocation],
    scope: &str,
) -> String {
    let mut parts: Vec<String> = allocs
        .iter()
        .map(|a| format!("{}:{}:{}", a.po_id, a.amount_cents, a.state))
        .collect();
    parts.sort();
    let base = format!(
        "bill:{}:{}:{}|{}",
        bill.id,
        bill.amount_cents,
        override_family(kind),
        parts.join(",")
    );
    // A scope names what else the override binds to (a quantity
    // exception's findings). Empty for the older kinds, whose stored
    // fingerprints are unchanged.
    if scope.is_empty() {
        base
    } else {
        format!("{base}|{scope}")
    }
}

/// The bill's first PO exception, if any (display and ordering).
pub async fn bill_exception(
    cx: &mut Cx<'_>,
    bill: &store::Bill,
) -> Result<Option<Exception>, CommandError> {
    Ok(bill_exceptions(cx, bill).await?.into_iter().next())
}

/// Every blocking exception standing on this bill, in gate order. Only
/// vendors with PO or funding requirements can raise any; with purchase
/// orders turned off for the company nobody's bill has one. The gate
/// requires each to be permitted — an override for one kind never clears
/// another.
pub async fn bill_exceptions(
    cx: &mut Cx<'_>,
    bill: &store::Bill,
) -> Result<Vec<Exception>, CommandError> {
    if !enabled(cx).await? {
        return Ok(Vec::new());
    }
    let settings = match &cx.bill_inputs {
        Some(f) => f.settings.get(&bill.vendor_id).cloned().unwrap_or_default(),
        None => po_store::vendor_settings(&mut cx.tx, bill.vendor_id).await?,
    };
    let allocs = bill_allocations(cx, bill.id).await?;
    let covered: Cents = allocs.iter().map(|a| a.amount_cents).sum();
    // Cover is judged against what the bill will pay, not the invoice.
    let payable_cents = super::bills::payable(cx, bill.id, bill.amount_cents)
        .await?
        .payable_cents;
    // A suspended or ineligible PO is the first exception, but never the
    // only one: permitting it must not skip the coverage, funding and
    // quantity gates below (an override for one kind never clears another).
    let mut suspended: Option<Exception> = None;
    let mut ineligible: Option<Exception> = None;
    for a in &allocs {
        if let Some(po) = bill_po(cx, a.po_id).await? {
            if po.status == "suspended" {
                if suspended.is_none() {
                    suspended = Some(Exception {
                        kind: "suspended_po",
                        excess_cents: a.amount_cents,
                        scope: String::new(),
                        detail: format!(
                            "PO {} is suspended{}; its bills wait until it is reactivated",
                            po.po_number,
                            po.lifecycle_reason
                                .as_deref()
                                .map_or(String::new(), |r| format!(" ({r})"))
                        ),
                    });
                }
            } else if (po.status != "active" || po.vendor_id != bill.vendor_id)
                && ineligible.is_none()
            {
                ineligible = Some(Exception {
                    kind: "ineligible_po",
                    excess_cents: a.amount_cents,
                    scope: String::new(),
                    detail: format!(
                        "PO {} is {} and no longer eligible",
                        po.po_number, po.status
                    ),
                });
            }
        }
    }
    let mut out: Vec<Exception> = suspended.into_iter().chain(ineligible).collect();
    // Over-period, under the policy version this bill pinned: with
    // require_full_cover the out-of-period allocations do not count as
    // covering the bill. flag_only only flags (see bill_po_view's notices).
    let (policies, _) = policies_for_bill(cx, bill).await?;
    if policies.over_period == OverPeriod::RequireFullCover {
        let outside = over_period_allocations(cx, bill, &allocs).await?;
        let excluded: Cents = outside.iter().map(|(a, _)| a.amount_cents).sum();
        if excluded > 0 {
            let po = &outside[0].1;
            out.push(Exception {
                kind: "over_period",
                excess_cents: excluded,
                scope: String::new(),
                detail: format!(
                    "invoice date {} is outside PO {}'s period ({} to {}), and this vendor's over_period policy requires full cover",
                    bill.invoice_date,
                    po.po_number,
                    po.period_start.map_or("…".into(), |d| d.to_string()),
                    po.period_end.map_or("…".into(), |d| d.to_string())
                ),
            });
        }
    }
    if settings.require_po && covered == 0 {
        out.push(Exception {
            kind: "no_po",
            excess_cents: payable_cents,
            scope: String::new(),
            detail: "this vendor's bills require a PO and none is allocated".into(),
        });
    }
    if settings.require_po && covered > 0 && covered < payable_cents {
        // over_available when no active PO of this vendor has room for the
        // rest either; uncovered when room exists and it just isn't used.
        let others_available = if let Some(f) = &cx.bill_inputs {
            f.available
                .get(&bill.vendor_id)
                .copied()
                .unwrap_or_default()
        } else {
            let mut others_available: Cents = 0;
            for po in po_store::list_pos(&mut cx.tx, Some(bill.vendor_id)).await? {
                if po.status == "active" {
                    others_available += po_store::amounts(&mut cx.tx, &po).await?.available_cents();
                }
            }
            others_available
        };
        let kind =
            payvy_domain::purchase_orders::shortfall_kind(covered, payable_cents, others_available);
        out.push(Exception {
            kind,
            excess_cents: payable_cents - covered,
            scope: String::new(),
            detail: if kind == "over_available" {
                format!(
                    "{} of this bill is not covered by a PO, and no PO has room for the rest",
                    payable_cents - covered
                )
            } else {
                format!(
                    "{} of this bill is not covered by a PO",
                    payable_cents - covered
                )
            },
        });
    }
    if settings.require_funding {
        let funding = bill_customer_funded(cx, bill).await?;
        if !funding.funded {
            let detail = if funding.po_funded.is_empty() {
                "customer funding is required and the bill is matched to no purchase order and has no customer_funded signal (a report, not verified payment)".to_string()
            } else {
                let unfunded: Vec<&str> = funding
                    .po_funded
                    .iter()
                    .filter(|(_, _, f, _)| !f)
                    .map(|(_, n, _, _)| n.as_str())
                    .collect();
                let held_only = funding
                    .po_funded
                    .iter()
                    .filter(|(_, _, f, _)| !f)
                    .all(|(_, _, _, state)| *state == "held");
                if held_only {
                    format!(
                        "customer funding is required and PO {} is held, not settled (a report, not verified payment)",
                        unfunded.join(", PO ")
                    )
                } else {
                    format!(
                        "customer funding is required and PO {} is not funded (a report, not verified payment)",
                        unfunded.join(", PO ")
                    )
                }
            };
            out.push(Exception {
                kind: "funding_not_verified",
                excess_cents: 0,
                scope: String::new(),
                detail,
            });
        }
    }
    // Quantity matching comes last, after the coverage and funding gates:
    // a quantity finding never hides a no_po, uncovered or funding
    // exception. Under an enforcing pinned policy, every blocking finding
    // is returned together, and the exception's scope (which an override
    // binds to) names them all, so permitting one finding never silently
    // permits a different one that appears later.
    if policies.quantity_matching == QuantityMatching::Enforce {
        let mut blocking: Vec<String> = Vec::new();
        let mut scoped: Vec<String> = Vec::new();
        let mut has_quantity_over = false;
        let mut seen = std::collections::HashSet::new();
        for a in &allocs {
            if !seen.insert(a.po_id) {
                continue;
            }
            if let Some(po) = bill_po(cx, a.po_id).await? {
                let (findings, _) = quantity_check(cx, bill, &po).await?;
                for f in findings.iter().filter(|f| f.blocks()) {
                    has_quantity_over |= f.kind() == "quantity_over";
                    blocking.push(format!("{} (PO {})", finding_detail(f), po.po_number));
                    scoped.push(scope_key(&po, f));
                }
            }
        }
        if !scoped.is_empty() {
            scoped.sort();
            blocking.sort();
            out.push(Exception {
                kind: if has_quantity_over {
                    "quantity_over"
                } else {
                    "rate_mismatch"
                },
                excess_cents: 0,
                detail: blocking.join("; "),
                scope: scoped.join("|"),
            });
        }
    }
    if policies.sites.enforce && !allocs.is_empty() {
        out.extend(
            super::sites::bill_findings(
                cx,
                bill,
                policies.sites.grace_days,
                policies.sites.tolerance_cents,
            )
            .await?,
        );
    }
    Ok(out)
}

/// How a bill stands on customer funding, derived from its
/// `customer_funded` signal and the funding rows of the POs it is
/// allocated on. Every caller that asks "has the customer paid" uses
/// this (exceptions, workflow evaluation, the payment gate, reads).
pub struct BillFunding {
    pub funded: bool,
    /// Derived display state: `"funded"`, `"held"`, `"partial"`, or `"none"`.
    pub funding_state: &'static str,
    /// `"signal"`, `"purchase_orders"`, or neither.
    pub funded_by: Option<&'static str>,
    /// Who recorded the latest live funding that satisfies the bill's pinned
    /// policy and when (PO route only).
    pub mark: Option<payvy_domain::workflow::FundedMark>,
    /// Each distinct PO the bill is allocated on: id, number, funded under the
    /// bill's pinned `funding_counts` policy, and its display state.
    pub po_funded: Vec<(Uuid, String, bool, &'static str)>,
    /// The latest withdrawal reason across the bill's POs, if any.
    pub withdrawal_reason: Option<String>,
    /// When funding was last taken away on one of the bill's POs: a
    /// withdrawal, or a downgrade (full -> held/partial, held -> partial).
    pub unfunded_at: Option<DateTime<Utc>>,
}

/// Live purchase-order period ends for a bill, in allocation order (deduped by
/// PO). Uses `cx.bill_inputs` when prefetched by `bill.list`, falling back to
/// direct store reads otherwise.
pub async fn bill_po_period_ends(
    cx: &mut Cx<'_>,
    bill_id: Uuid,
) -> Result<Vec<payvy_domain::workflow::PoPeriodEnd>, CommandError> {
    let allocs = bill_allocations(cx, bill_id).await?;
    let mut po_ids: Vec<Uuid> = Vec::new();
    for a in &allocs {
        if !po_ids.contains(&a.po_id) {
            po_ids.push(a.po_id);
        }
    }
    let mut out = Vec::with_capacity(po_ids.len());
    for id in po_ids {
        let Some(po) = bill_po(cx, id).await? else {
            continue;
        };
        out.push(payvy_domain::workflow::PoPeriodEnd {
            po_number: po.po_number,
            period_end: po.period_end,
        });
    }
    Ok(out)
}

pub async fn bill_customer_funded(
    cx: &mut Cx<'_>,
    bill: &store::Bill,
) -> Result<BillFunding, CommandError> {
    let bill_id = bill.id;
    let (policies, _) = policies_for_bill(cx, bill).await?;
    let funding_counts = policies.funding_counts;
    let has_signal = match &cx.bill_inputs {
        Some(f) => f.signalled.contains(&bill_id),
        None => po_store::bill_has_signal(&mut cx.tx, bill_id, "customer_funded").await?,
    };
    let allocs = bill_allocations(cx, bill_id).await?;
    let mut po_ids: Vec<Uuid> = Vec::new();
    for a in &allocs {
        if !po_ids.contains(&a.po_id) {
            po_ids.push(a.po_id);
        }
    }
    let rows = match &cx.bill_inputs {
        Some(f) => po_ids
            .iter()
            .flat_map(|id| f.funding.get(id).into_iter().flatten().cloned())
            .collect(),
        None => po_store::funding_for_pos(&mut cx.tx, &po_ids).await?,
    };
    let mut po_funded = Vec::new();
    let mut po_entries: Vec<Vec<payvy_domain::purchase_orders::FundingEntry>> = Vec::new();
    for id in &po_ids {
        let Some(po) = bill_po(cx, *id).await? else {
            continue;
        };
        let entries: Vec<payvy_domain::purchase_orders::FundingEntry> = rows
            .iter()
            .filter(|r| r.po_id == *id)
            .map(|r| payvy_domain::purchase_orders::FundingEntry {
                status: FundingStatus::parse(&r.status).unwrap_or(FundingStatus::Partial),
                withdrawn: r.withdrawn_at.is_some(),
            })
            .collect();
        let satisfies = payvy_domain::purchase_orders::po_funded(&entries, funding_counts);
        let state = payvy_domain::purchase_orders::po_funding_state(&entries);
        po_funded.push((*id, po.po_number, satisfies, state));
        po_entries.push(entries);
    }
    let entry_slices: Vec<&[payvy_domain::purchase_orders::FundingEntry]> =
        po_entries.iter().map(Vec::as_slice).collect();
    let funded =
        payvy_domain::purchase_orders::bill_funded(has_signal, &entry_slices, funding_counts);
    let po_states: Vec<&str> = po_funded.iter().map(|(_, _, _, s)| *s).collect();
    let funding_state = payvy_domain::purchase_orders::bill_funding_state(has_signal, &po_states);
    let funded_by = if has_signal {
        Some("signal")
    } else if funded {
        Some("purchase_orders")
    } else {
        None
    };
    let mark = if !has_signal && funded {
        rows.iter()
            .filter(|r| {
                r.withdrawn_at.is_none()
                    && FundingStatus::parse(&r.status).is_some_and(|s| s.satisfies(funding_counts))
            })
            .max_by(|a, b| a.recorded_at.cmp(&b.recorded_at).then(a.id.cmp(&b.id)))
            .map(|r| payvy_domain::workflow::FundedMark {
                by: r.recorded_by.clone(),
                at: r.recorded_at,
            })
    } else {
        None
    };
    let withdrawal_reason = rows
        .iter()
        .filter(|r| r.withdrawn_at.is_some())
        .max_by(|a, b| a.withdrawn_at.cmp(&b.withdrawn_at).then(a.id.cmp(&b.id)))
        .and_then(|r| r.withdrawn_reason.clone());
    let unfunded_at = rows
        .iter()
        .flat_map(|r| [r.withdrawn_at, r.downgraded_at])
        .flatten()
        .max();
    Ok(BillFunding {
        funded,
        funding_state,
        funded_by,
        mark,
        po_funded,
        withdrawal_reason,
        unfunded_at,
    })
}

/// Whether funding gates this bill at all: its vendor requires it, or
/// its pinned workflow waits for the `customer_funded` signal. When it
/// gates and the bill is not funded — and the funding exception was not
/// permitted by an override — this is why the payment gate refuses.
pub async fn funding_block_reason(
    cx: &mut Cx<'_>,
    bill: &store::Bill,
) -> Result<Option<String>, CommandError> {
    if !enabled(cx).await? {
        return Ok(None);
    }
    let settings = po_store::vendor_settings(&mut cx.tx, bill.vendor_id).await?;
    let wf = super::bills::workflow_of(cx, bill).await?;
    let waits = wf.steps.iter().any(|s| {
        matches!(&s.kind,
        payvy_domain::workflow::StepKind::WaitFor { signal, .. } if signal == "customer_funded")
    });
    if !settings.require_funding && !waits {
        return Ok(None);
    }
    let funding = bill_customer_funded(cx, bill).await?;
    if funding.funded {
        return Ok(None);
    }
    // A funding exception a person permitted by override was released
    // knowingly; the gate honours that the same way ensure_payable does.
    if settings.require_funding {
        let ex = Exception {
            kind: "funding_not_verified",
            excess_cents: 0,
            scope: String::new(),
            detail: String::new(),
        };
        if valid_override(cx, bill, &ex).await?.is_some() {
            return Ok(None);
        }
    }
    let detail = if funding.po_funded.is_empty() {
        "it is matched to no purchase order and has no customer_funded signal".to_string()
    } else {
        let unfunded: Vec<&str> = funding
            .po_funded
            .iter()
            .filter(|(_, _, f, _)| !f)
            .map(|(_, n, _, _)| n.as_str())
            .collect();
        let held_only = funding
            .po_funded
            .iter()
            .filter(|(_, _, f, _)| !f)
            .all(|(_, _, _, state)| *state == "held");
        if held_only {
            format!("PO {} is held, not settled", unfunded.join(", PO "))
        } else {
            format!("PO {} is not customer funded", unfunded.join(", PO "))
        }
    };
    Ok(Some(format!(
        "customer funding is required and {detail} (a report, not verified payment)"
    )))
}

/// The funding-withdrawn notice, derived, never stored: the bill is
/// released or paid, funding gates it, it is not funded now, no override
/// permitted that knowingly, and funding was taken away (a withdrawal or
/// a downgrade) at or after the release. A bill released while funding
/// was not required, or before any funding was recorded, had nothing
/// withdrawn and gets no notice.
pub async fn funding_withdrawn_notice(
    cx: &mut Cx<'_>,
    bill: &store::Bill,
) -> Result<Option<BillFunding>, CommandError> {
    if bill.released_at.is_none() && bill.state != payvy_domain::bills::State::Paid {
        return Ok(None);
    }
    if funding_block_reason(cx, bill).await?.is_none() {
        return Ok(None);
    }
    let funding = bill_customer_funded(cx, bill).await?;
    let after_release = match (funding.unfunded_at, bill.released_at) {
        (Some(unfunded), Some(released)) => unfunded >= released,
        (Some(_), None) => true,
        (None, _) => false,
    };
    Ok(after_release.then_some(funding))
}

/// Run what `bill.signal` runs for every open bill allocated on a PO
/// whose funding just changed, so a bill that became ready is treated
/// exactly as if it had been signalled.
async fn funding_progressed(cx: &mut Cx<'_>, po_id: Uuid) -> Result<(), CommandError> {
    for bill_id in po_store::bills_allocated_to_po(&mut cx.tx, po_id).await? {
        if let Some(bill) = store::get_bill(&mut cx.tx, bill_id).await?
            && bill.state == payvy_domain::bills::State::Open
        {
            super::ledger::on_bill_progressed(cx, bill_id).await?;
        }
    }
    Ok(())
}

/// When PO customer funding drops below what a bill's pinned policy counts
/// (withdrawn or downgraded), any open bill released to a per-bill card on
/// file that has NOT yet been charged by the vendor stops contributing to
/// that card's room. Runs under the payment gate's advisory lock; queues
/// the unknown-instruction-first limit update via `cx.card_updates`.
async fn recall_per_bill_cards_for_lost_funding(
    cx: &mut Cx<'_>,
    po: &po_store::PurchaseOrder,
    funding_id: Uuid,
    recall_reason: &str,
) -> Result<Vec<Uuid>, CommandError> {
    let mut recalled = Vec::new();
    for bill_id in po_store::bills_allocated_to_po(&mut cx.tx, po.id).await? {
        let Some(bill) = store::get_bill(&mut cx.tx, bill_id).await? else {
            continue;
        };
        if bill.state != payvy_domain::bills::State::Open || bill.released_at.is_none() {
            continue;
        }
        let Some(card_id) =
            store::cards::funding::active_card_for_release(&mut cx.tx, bill.id).await?
        else {
            continue;
        };
        if store::cards::funding::has_live_charge_for_bill(&mut cx.tx, bill.id).await? {
            continue;
        }
        if funding_withdrawn_notice(cx, &bill).await?.is_none() {
            continue;
        }
        store::unrelease_bill(&mut cx.tx, bill.id).await?;
        store::cards::funding::insert_recall(
            &mut cx.tx,
            cx.org,
            bill.id,
            card_id,
            po.id,
            &po.po_number,
            funding_id,
            recall_reason,
            &cx.actor.name,
            cx.now,
        )
        .await?;
        cx.card_updates.entry(card_id).or_default();
        cx.emit(
            "card.funding_recalled",
            bill.id,
            json!({
                "bill_id": bill.id,
                "vendor_card_id": card_id,
                "po_id": po.id,
                "po_number": po.po_number,
                "funding_id": funding_id,
                "reason": recall_reason,
            }),
        )
        .await?;
        recalled.push(bill.id);
    }
    Ok(recalled)
}

/// When a card charge is reversed on a per-bill card, do not restore room
/// for a bill whose PO customer funding was already lost after release.
pub async fn recall_card_if_funding_lost(
    cx: &mut Cx<'_>,
    bill: &store::Bill,
    card_id: Uuid,
) -> Result<bool, CommandError> {
    let Some(funding) = funding_withdrawn_notice(cx, bill).await? else {
        return Ok(false);
    };
    let Some((po_id, po_number, _, _)) = funding.po_funded.iter().find(|(_, _, f, _)| !f) else {
        return Ok(false);
    };
    let rows = po_store::funding_for_po(&mut cx.tx, *po_id).await?;
    let Some(latest) = rows
        .iter()
        .filter(|r| r.withdrawn_at.is_some() || r.downgraded_at.is_some())
        .max_by(|a, b| {
            let ta = a.withdrawn_at.max(a.downgraded_at);
            let tb = b.withdrawn_at.max(b.downgraded_at);
            ta.cmp(&tb).then(a.id.cmp(&b.id))
        })
    else {
        return Ok(false);
    };
    let recall_reason = match latest.withdrawn_reason.as_deref() {
        Some(why) => {
            format!("Card room withdrawn: customer funding on PO {po_number} was withdrawn ({why})")
        }
        None => format!(
            "Card room withdrawn: customer funding on PO {po_number} dropped to {}",
            latest.status
        ),
    };
    if bill.state == payvy_domain::bills::State::Paid {
        store::reopen_returned_bill(&mut cx.tx, bill.id).await?;
    } else {
        store::unrelease_bill(&mut cx.tx, bill.id).await?;
    }
    store::cards::funding::insert_recall(
        &mut cx.tx,
        cx.org,
        bill.id,
        card_id,
        *po_id,
        po_number,
        latest.id,
        &recall_reason,
        &cx.actor.name,
        cx.now,
    )
    .await?;
    cx.card_updates.entry(card_id).or_default();
    cx.emit(
        "card.funding_recalled",
        bill.id,
        json!({
            "bill_id": bill.id,
            "vendor_card_id": card_id,
            "po_id": po_id,
            "po_number": po_number,
            "funding_id": latest.id,
            "reason": recall_reason,
        }),
    )
    .await?;
    Ok(true)
}

fn funding_view(r: &po_store::FundingRow) -> Value {
    json!({
        "id": r.id, "po_id": r.po_id, "event_key": r.event_key, "status": r.status,
        "received_cents": r.received_cents, "due_cents": r.due_cents, "funded_on": r.funded_on,
        "method": r.method, "reference": r.reference, "note": r.note,
        "recorded_by": r.recorded_by, "recorded_at": r.recorded_at,
        "downgraded_at": r.downgraded_at,
        "withdrawn_by": r.withdrawn_by, "withdrawn_at": r.withdrawn_at,
        "withdrawn_reason": r.withdrawn_reason,
    })
}

/// A PO's funding as reads return it: derived state plus every row.
pub async fn funding_for_view(
    cx: &mut Cx<'_>,
    po_id: Uuid,
    vendor_id: Uuid,
) -> Result<Value, CommandError> {
    let rows = po_store::funding_for_po(&mut cx.tx, po_id).await?;
    let policy = po_store::effective_policy(&mut cx.tx, vendor_id).await?;
    let funding_counts = policies_of(policy.as_ref()).funding_counts;
    let entries: Vec<payvy_domain::purchase_orders::FundingEntry> = rows
        .iter()
        .map(|r| payvy_domain::purchase_orders::FundingEntry {
            status: FundingStatus::parse(&r.status).unwrap_or(FundingStatus::Partial),
            withdrawn: r.withdrawn_at.is_some(),
        })
        .collect();
    let funded = payvy_domain::purchase_orders::po_funded(&entries, funding_counts);
    let state = payvy_domain::purchase_orders::po_funding_state(&entries);
    Ok(json!({
        "funded": funded, "state": state,
        "live_keys": rows.iter().filter(|r| r.withdrawn_at.is_none()).map(|r| r.event_key.clone()).collect::<Vec<_>>(),
        "rows": rows.iter().map(funding_view).collect::<Vec<_>>(),
    }))
}

/// The override that currently permits this exception, if one does.
async fn valid_override(
    cx: &mut Cx<'_>,
    bill: &store::Bill,
    ex: &Exception,
) -> Result<Option<po_store::Override>, CommandError> {
    let allocs = bill_allocations(cx, bill.id).await?;
    // Any recorded override may permit this exception: a bill can carry
    // several (one per kind), and the newest may be for another kind.
    for o in match &cx.bill_inputs {
        Some(f) => f.overrides.get(&bill.id).cloned().unwrap_or_default(),
        None => po_store::overrides_for_bill(&mut cx.tx, bill.id).await?,
    } {
        let valid = override_family(&o.exception_kind) == override_family(ex.kind)
            && o.bill_amount_cents == bill.amount_cents
            && o.authorized_excess_cents >= ex.excess_cents
            && o.fingerprint == fingerprint(bill, ex.kind, &allocs, &ex.scope);
        if valid {
            return Ok(Some(o));
        }
    }
    Ok(None)
}

/// Whether this bill is payable only because of overrides: it stands
/// under at least one exception and every one is currently permitted.
/// Such a bill is never ready_to_pay (see Facts::payable_by_override).
pub async fn payable_by_override(
    cx: &mut Cx<'_>,
    bill: &store::Bill,
) -> Result<bool, CommandError> {
    if cx
        .bill_inputs
        .as_ref()
        .is_some_and(|f| !f.overrides.contains_key(&bill.id))
    {
        return Ok(false);
    }
    let exceptions = bill_exceptions(cx, bill).await?;
    if exceptions.is_empty() {
        return Ok(false);
    }
    for ex in &exceptions {
        if valid_override(cx, bill, ex).await?.is_none() {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Who permitted the exception this bill is payable only because of: the
/// author of the currently valid override. None when the bill has no
/// exception (or POs are off), or no override holds.
pub async fn overridden_by(
    cx: &mut Cx<'_>,
    bill: &store::Bill,
) -> Result<Option<String>, CommandError> {
    if cx
        .bill_inputs
        .as_ref()
        .is_some_and(|f| !f.overrides.contains_key(&bill.id))
    {
        return Ok(None);
    }
    let Some(ex) = bill_exception(cx, bill).await? else {
        return Ok(None);
    };
    Ok(valid_override(cx, bill, &ex).await?.map(|o| o.created_by))
}

/// Everyone whose override currently permits one of this bill's standing
/// exceptions. A bill can be payable through several overrides by several
/// people; every one of them is barred from releasing it.
pub async fn overriders(cx: &mut Cx<'_>, bill: &store::Bill) -> Result<Vec<String>, CommandError> {
    if cx
        .bill_inputs
        .as_ref()
        .is_some_and(|f| !f.overrides.contains_key(&bill.id))
    {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for ex in bill_exceptions(cx, bill).await? {
        if let Some(o) = valid_override(cx, bill, &ex).await?
            && !out.contains(&o.created_by)
        {
            out.push(o.created_by);
        }
    }
    Ok(out)
}

/// Whether this actor is barred from releasing the bill because one of
/// its standing exceptions stands only by their override.
pub async fn release_blocked_for(
    cx: &mut Cx<'_>,
    bill: &store::Bill,
    actor: &str,
) -> Result<bool, CommandError> {
    Ok(overriders(cx, bill)
        .await?
        .iter()
        .any(|by| payvy_domain::duties::release_refusal(Some(by), actor).is_some()))
}

/// Separation of duties for releasing: whoever permitted any standing
/// exception can't release the bill it makes payable. Called by
/// bill.release.
pub async fn ensure_not_overrider(cx: &mut Cx<'_>, bill: &store::Bill) -> Result<(), CommandError> {
    if release_blocked_for(cx, bill, &cx.actor.name).await? {
        return Err(CommandError::Forbidden(
            payvy_domain::duties::release_refusal(Some(&cx.actor.name), &cx.actor.name)
                .unwrap_or(
                    "You permitted this bill's PO exception, so someone else must release it.",
                )
                .into(),
        ));
    }
    Ok(())
}

/// Whether the caller prepared this bill: entered it, or uploaded a
/// document filed with it (the same people the approval rule names).
async fn preparer_refusal(
    cx: &mut Cx<'_>,
    bill: &store::Bill,
) -> Result<Option<&'static str>, CommandError> {
    let uploaded_by: Vec<String> = store::bill_uploaders(&mut cx.tx, &[bill.id])
        .await?
        .into_iter()
        .map(|(_, a)| a)
        .collect();
    Ok(payvy_domain::duties::override_refusal(
        &bill.created_by,
        &uploaded_by,
        &cx.actor.name,
    ))
}

/// Refuse payment while a PO-required (or funding-required) bill has an
/// unresolved exception. Called by bill.release, bill.auto_pay and
/// bill.mark_paid before any money moves or is recorded.
pub async fn ensure_payable(cx: &mut Cx<'_>, bill: &store::Bill) -> Result<(), CommandError> {
    // Serialize against changes that would alter the answer: lock the
    // bill's POs (sorted, as match_apply does) and its allocation rows,
    // then evaluate. A concurrent po.suspend/close (an UPDATE of the PO
    // row) or po.allocation_reverse (an UPDATE of an allocation row)
    // waits for this transaction, and the gate never acts on state that
    // changed underneath it.
    let allocs = po_store::allocations_for_bill(&mut cx.tx, bill.id).await?;
    let po_ids: Vec<Uuid> = allocs.iter().map(|a| a.po_id).collect();
    po_store::lock_pos(&mut cx.tx, &po_ids).await?;
    po_store::lock_allocations_for_bill(&mut cx.tx, bill.id).await?;
    // Every standing exception must be permitted; an override for one
    // kind never clears another.
    for ex in bill_exceptions(cx, bill).await? {
        if valid_override(cx, bill, &ex).await?.is_none() {
            return Err(CommandError::Conflict(format!(
                "this bill can't be paid yet: {} ({}) — allocate it against a PO, or have a person permit it with po.override",
                ex.kind, ex.detail
            )));
        }
    }
    Ok(())
}

/// A reference can seed a new site only when this bill's own reading names it
/// and the printed value is grounded in the document by the same rule as a hand tag.
async fn invoice_site_offer(
    cx: &mut Cx<'_>,
    bill: &store::Bill,
    payable: Cents,
) -> Result<Option<Value>, CommandError> {
    use payvy_domain::{
        invoice_evidence::{SourcePage, quote_located},
        purchase_orders::street_key,
    };
    let Some((address, key)) = bill
        .service_address
        .as_deref()
        .and_then(|a| street_key(a).map(|key| (a, key)))
    else {
        return Ok(None);
    };
    if store::sites::live_address_exists(&mut cx.tx, bill.vendor_id, &key).await? {
        return Ok(None);
    }
    let reference = super::extract::bill_reading(cx, bill)
        .await?
        .and_then(|(_, reading)| {
            let value = reading
                .draft
                .as_ref()
                .and_then(|d| d["vendor_reference"].as_str())
                .or_else(|| {
                    reading
                        .answer
                        .as_ref()
                        .and_then(|a| a["vendor_reference"].as_str())
                })?
                .trim();
            let analysis = reading.analysis?;
            let pages: Vec<SourcePage> = if let Some(page) = analysis.get("vendor_reference_page") {
                vec![serde_json::from_value(page.clone()).ok()?]
            } else {
                serde_json::from_value(analysis.get("source_pages")?.clone()).ok()?
            };
            quote_located(value, None, &pages).then(|| value.to_owned())
        });
    Ok(Some(
        json!({"service_address":address,"vendor_reference":reference,"expected_cents":payable}),
    ))
}

/// What bill.get shows beside the invoice, and what the web app renders.
pub async fn bill_po_view(cx: &mut Cx<'_>, bill: &store::Bill) -> Result<Value, CommandError> {
    let on = enabled(cx).await?;
    let allocs = po_store::allocations_for_bill(&mut cx.tx, bill.id).await?;
    let covered: Cents = allocs.iter().map(|a| a.amount_cents).sum();
    let mut rows = Vec::new();
    let mut site_ids = Vec::new();
    for a in &allocs {
        let po = po_store::get_po(&mut cx.tx, a.po_id).await?;
        site_ids.push(po.as_ref().and_then(|p| p.site_id));
        rows.push(json!({ "allocation_id": a.id, "po_id": a.po_id,
            "po_number": po.as_ref().map(|p| p.po_number.clone()),
            "service_address": po.as_ref().and_then(|p| p.service_address.as_deref()),
            "period_start": po.as_ref().and_then(|p| p.period_start),
            "period_end": po.as_ref().and_then(|p| p.period_end),
            "external_source": po.as_ref().and_then(|p| p.external_source.clone()),
            "external_id": po.as_ref().and_then(|p| p.external_id.clone()),
            "amount_cents": a.amount_cents, "allocated_cents": a.amount_cents,
            "state": a.state, "kind": a.kind }));
    }
    let funding = bill_customer_funded(cx, bill).await?;
    {
        let funded_by_po: std::collections::HashMap<Uuid, (bool, &'static str)> = funding
            .po_funded
            .iter()
            .map(|(id, _, f, state)| (*id, (*f, *state)))
            .collect();
        for row in rows.iter_mut() {
            let po_id = row["po_id"].as_str().and_then(|s| s.parse::<Uuid>().ok());
            let (po_funded, po_state) = po_id
                .and_then(|id| funded_by_po.get(&id).copied())
                .unwrap_or((false, "none"));
            row["po_funded"] = json!(po_funded);
            row["po_funding_state"] = json!(po_state);
        }
    }
    // The funding-withdrawn notice, derived: released or paid, funding
    // required, not now funded, and not released knowingly by override.
    let funding_notice = match funding_withdrawn_notice(cx, bill).await? {
        Some(f) => json!({ "reason": f.withdrawal_reason }),
        None => Value::Null,
    };
    let exceptions = bill_exceptions(cx, bill).await?;
    let ex = exceptions.first();
    let holding = match ex {
        Some(e) => valid_override(cx, bill, e).await?,
        None => None,
    };
    // "Overridden" means every standing exception is permitted; while any
    // remains, the bill still waits on a person for it. Each exception
    // reports its own permitted state and who permitted it.
    let mut all_permitted = !exceptions.is_empty();
    let mut exception_details = Vec::new();
    for e in &exceptions {
        let o = valid_override(cx, bill, e).await?;
        if o.is_none() {
            all_permitted = false;
        }
        exception_details.push(json!({ "kind": e.kind, "excess_cents": e.excess_cents,
            "detail": e.detail, "overridden": o.is_some(),
            "overridden_by": o.map(|o| o.created_by) }));
    }
    let can_override = on
        && !exceptions.is_empty()
        && !all_permitted
        && cx.can("po.override")
        && preparer_refusal(cx, bill).await?.is_none();
    // flag_only policies show beside the bill without blocking it.
    let (policies, policy_version) = policies_for_bill(cx, bill).await?;
    let mut notices = Vec::new();
    let payable = super::bills::payable(cx, bill.id, bill.amount_cents)
        .await?
        .payable_cents;
    let offer =
        if bill.state == payvy_domain::bills::State::Open && site_ids.iter().all(Option::is_none) {
            invoice_site_offer(cx, bill, payable).await?
        } else {
            None
        };
    let site_id = payvy_domain::sites::bill_site(site_ids);
    let site = match site_id {
        Some(id) => store::sites::get(&mut cx.tx, id)
            .await?
            .map(|s| json!({"id":s.id,"name":s.name,"vendor_id":s.vendor_id})),
        None => None,
    };
    if !policies.sites.enforce && !allocs.is_empty() {
        for f in super::sites::bill_findings(
            cx,
            bill,
            policies.sites.grace_days,
            policies.sites.tolerance_cents,
        )
        .await?
        {
            notices.push(json!({"kind":f.kind,"detail":f.detail}));
        }
    }
    let mut quantity_lines = Vec::new();
    let mut quantity_findings = Vec::new();
    {
        let mut seen = std::collections::HashSet::new();
        for a in &allocs {
            if !seen.insert(a.po_id) {
                continue;
            }
            if let Some(po) = po_store::get_po(&mut cx.tx, a.po_id).await? {
                let (findings, rows) = quantity_check(cx, bill, &po).await?;
                quantity_lines.extend(rows);
                for f in &findings {
                    quantity_findings.push(json!({ "kind": f.kind(),
                        "detail": finding_detail(f), "po_number": po.po_number }));
                    if policies.quantity_matching == QuantityMatching::FlagOnly {
                        notices.push(json!({ "kind": f.kind(), "po_number": po.po_number,
                            "detail": format!("{} (PO {})", finding_detail(f), po.po_number) }));
                    }
                }
            }
        }
    }
    if policies.over_period == OverPeriod::FlagOnly {
        for (a, po) in over_period_allocations(cx, bill, &allocs).await? {
            notices.push(json!({ "kind": "over_period", "po_number": po.po_number,
                "allocation_id": a.id, "amount_cents": a.amount_cents,
                "detail": format!("invoice date {} is outside PO {}'s period ({} to {}); flagged by this vendor's over_period policy, not blocking",
                    bill.invoice_date, po.po_number,
                    po.period_start.map_or("…".into(), |d| d.to_string()),
                    po.period_end.map_or("…".into(), |d| d.to_string())) }));
        }
    }
    let diagnosis = if on && bill.state == payvy_domain::bills::State::Open && allocs.is_empty() {
        let diag = diagnose_bill(cx, bill).await?;
        match &diag.diagnosis {
            payvy_domain::purchase_orders::MatchDiagnosis::NotMatched {
                reason: payvy_domain::purchase_orders::NotMatchedReason::NoActivePo,
                ..
            } if diag.site.is_none() => None,
            _ => Some(diag),
        }
    } else {
        None
    };
    let open_suggestion =
        match po_store::open_po_match_suggestion_for_bill(&mut cx.tx, bill.id).await? {
            Some(s) => Some(suggestion_view(cx, &s).await?),
            None => None,
        };
    let applied_suggestion = if !rows.is_empty() {
        match po_store::latest_applied_po_match_suggestion_for_bill(&mut cx.tx, bill.id).await? {
            Some(s) => Some(suggestion_view(cx, &s).await?),
            None => None,
        }
    } else {
        None
    };
    let matching_note = if diagnosis.is_some() && policies.matching != PoMatching::Plain {
        reader_unavailable_note(cx).await?
    } else {
        None
    };
    let mut view = json!({
        "enabled": on,
        "can_override": can_override,
        "overridden_by": holding.as_ref().map(|o| o.created_by.clone()),
        "covered_cents": covered,
        "uncovered_cents": payable - covered,
        "allocations": rows,
        "site":site,"diagnosis": diagnosis,
        "suggestion": open_suggestion,
        "applied_suggestion": applied_suggestion,
        "matching_note": matching_note,
        "exception": ex.map(|e| json!({ "kind": e.kind, "excess_cents": e.excess_cents, "detail": e.detail })),
        "exceptions": exception_details,
        "overridden": all_permitted,
        "notices": notices,
        "quantity_lines": quantity_lines,
        "quantity_findings": quantity_findings,
        "customer_funded": funding.funded,
        "funding_state": funding.funding_state,
        "funded_by": funding.funded_by,
        "funding_withdrawn": funding_notice,
        "policy": { "over_period": policies.over_period.as_str(),
                    "quantity_matching": policies.quantity_matching.as_str(),
                    "paid_outside": policies.paid_outside.as_str(),
                    "matching": policies.matching.as_str(),
                    "funding_counts": policies.funding_counts.as_str(),
                    "version": policy_version },
    });
    if let Some(offer) = offer {
        view["site_offer"] = offer;
    }
    Ok(view)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OverrideIn {
    bill_id: Uuid,
    authorized_excess_cents: Cents,
    reason: String,
}

pub async fn override_exception(cx: &mut Cx<'_>, input: OverrideIn) -> Result<Value, CommandError> {
    ensure_enabled(cx).await?;
    let reason = text(Some(input.reason))
        .ok_or_else(|| CommandError::Invalid("a reason is required".to_owned()))?;
    let bill = store::get_bill(&mut cx.tx, input.bill_id)
        .await?
        .ok_or(CommandError::NotFound("bill"))?;
    if let Some(why) = preparer_refusal(cx, &bill).await? {
        return Err(CommandError::Forbidden(why.into()));
    }
    let mut target = None;
    for ex in bill_exceptions(cx, &bill).await? {
        if valid_override(cx, &bill, &ex).await?.is_none() {
            target = Some(ex);
            break;
        }
    }
    let Some(ex) = target else {
        return Err(CommandError::Conflict(
            "this bill has no PO exception left to override".into(),
        ));
    };
    if input.authorized_excess_cents < ex.excess_cents {
        return Err(CommandError::Invalid(format!(
            "authorized_excess_cents {} is below this exception's excess {}",
            input.authorized_excess_cents, ex.excess_cents
        )));
    }
    let allocs = po_store::allocations_for_bill(&mut cx.tx, bill.id).await?;
    let fp = fingerprint(&bill, ex.kind, &allocs, &ex.scope);
    let id = po_store::insert_override(
        &mut cx.tx,
        cx.org,
        bill.id,
        ex.kind,
        input.authorized_excess_cents,
        bill.amount_cents,
        &fp,
        &reason,
        &cx.actor.name,
        cx.now,
    )
    .await?;
    cx.emit(
        "po.exception_overridden",
        bill.id,
        json!({
            "bill_id": bill.id, "override_id": id, "exception": ex.kind,
            "authorized_excess_cents": input.authorized_excess_cents, "reason": reason,
        }),
    )
    .await?;
    bill_po_view(cx, &bill).await
}

/// Resize a bill's live allocations to a new total (a dispute or credit
/// changes what the bill pays). Shrinking releases from the newest
/// allocation, splitting one when only part must go. Growing happens only
/// when `restored` (what the change gave back to the payable amount)
/// covers the whole shortfall, i.e. when the change itself had released
/// that cover: a bill that was already short of cover is never topped up,
/// it keeps showing its uncovered part for a person. When it does grow, it
/// adds to the bill's one PO when it has room; across several POs, or
/// without room, it refuses and says to match by hand.
pub(super) async fn resize_allocations(
    cx: &mut Cx<'_>,
    bill: &store::Bill,
    target: payvy_domain::Cents,
    restored: payvy_domain::Cents,
    reason: &str,
) -> Result<(), CommandError> {
    let allocs = po_store::allocations_for_bill(&mut cx.tx, bill.id).await?;
    let current: payvy_domain::Cents = allocs.iter().map(|a| a.amount_cents).sum();
    if current == target {
        return Ok(());
    }
    if current > target {
        let mut excess = current - target;
        for a in allocs.iter().rev() {
            if excess == 0 {
                break;
            }
            if a.amount_cents <= excess {
                po_store::set_allocation_state(
                    &mut cx.tx,
                    a.id,
                    "released",
                    &cx.actor.name,
                    Some(reason),
                    cx.now,
                )
                .await?;
                cx.emit(
                    "po.allocation_released",
                    a.po_id,
                    json!({
                        "allocation_id": a.id, "bill_id": bill.id,
                        "amount_cents": a.amount_cents, "reason": reason,
                    }),
                )
                .await?;
                excess -= a.amount_cents;
            } else {
                // Split: release this row, reserve what remains of it.
                po_store::set_allocation_state(
                    &mut cx.tx,
                    a.id,
                    "released",
                    &cx.actor.name,
                    Some(reason),
                    cx.now,
                )
                .await?;
                po_store::insert_allocation(
                    &mut cx.tx,
                    cx.org,
                    a.po_id,
                    a.revision_id,
                    Some(bill.id),
                    a.amount_cents - excess,
                    "reserved",
                    &a.kind,
                    &cx.actor.name,
                    None,
                    None,
                    None,
                    cx.now,
                )
                .await?;
                cx.emit(
                    "po.allocation_resized",
                    a.po_id,
                    json!({
                        "allocation_id": a.id, "bill_id": bill.id,
                        "from_cents": a.amount_cents, "to_cents": a.amount_cents - excess,
                        "reason": reason,
                    }),
                )
                .await?;
                excess = 0;
            }
        }
        return Ok(());
    }
    // Growing, only back to what the change had released.
    if current + restored.max(0) < target {
        return Ok(());
    }
    let need = target - current;
    if allocs.is_empty() {
        return Ok(());
    }
    let mut pos: Vec<Uuid> = Vec::new();
    for a in &allocs {
        if !pos.contains(&a.po_id) {
            pos.push(a.po_id);
        }
    }
    if pos.len() > 1 {
        return Err(CommandError::Conflict(
            "this bill is allocated across several purchase orders; resize them by hand with po.match_apply"
                .into(),
        ));
    }
    let po = po_store::lock_pos(&mut cx.tx, &pos)
        .await?
        .pop()
        .ok_or(CommandError::NotFound("purchase order"))?;
    // A suspended or closed PO takes no new allocation, here either.
    if po.status != "active" {
        return Err(CommandError::Conflict(format!(
            "PO {} is {}; it can't take the {} increase, so match the bill by hand",
            po.po_number,
            po.status,
            payvy_domain::workflow::dollars(need)
        )));
    }
    let amounts = po_store::amounts(&mut cx.tx, &po).await?;
    if amounts.available_cents() < need {
        return Err(CommandError::Conflict(format!(
            "PO {} has only {} unbilled; it can't take the {} increase, so resize the allocation by hand",
            po.po_number,
            payvy_domain::workflow::dollars(amounts.available_cents()),
            payvy_domain::workflow::dollars(need)
        )));
    }
    let first = &allocs[0];
    po_store::insert_allocation(
        &mut cx.tx,
        cx.org,
        po.id,
        first.revision_id,
        Some(bill.id),
        need,
        "reserved",
        &first.kind,
        &cx.actor.name,
        None,
        None,
        None,
        cx.now,
    )
    .await?;
    cx.emit(
        "po.allocation_resized",
        po.id,
        json!({
            "bill_id": bill.id, "from_cents": current, "to_cents": target, "reason": reason,
        }),
    )
    .await?;
    Ok(())
}

/// Release a bill's allocations when it is rejected or voided. Runs whether
/// or not purchase orders are on, so turning them off never strands capacity.
pub async fn release_bill_allocations(
    cx: &mut Cx<'_>,
    bill_id: Uuid,
    reason: &str,
) -> Result<(), CommandError> {
    let released =
        po_store::reverse_allocations_for_bill(&mut cx.tx, bill_id, &cx.actor.name, reason, cx.now)
            .await?;
    for a in released {
        cx.emit("po.allocation_released", a.po_id, json!({
            "allocation_id": a.id, "bill_id": bill_id, "amount_cents": a.amount_cents, "reason": reason,
        })).await?;
    }
    Ok(())
}

// ── Automatic matching ──────────────────────────────────────────────────────

/// What automatic matching is recorded under: Payvy's own agent, the one
/// the payment worker runs as. The caller whose command set it off is in
/// the event's payload.
pub const AUTO_MATCHER: &str = "workflow";

/// Reserve a bill against the one PO it plainly belongs to
/// (`payvy_domain::purchase_orders::auto_match`): its printed PO number, or
/// its service address and period, name exactly one active PO of the
/// vendor that covers the whole bill from what is unbilled. Nothing
/// happens when POs are off, the bill is released, closed or already has
/// an allocation, or the answer isn't plain; the caller's command never
/// fails for not matching. Like `po.match_apply` this only reserves:
/// approval and release are unchanged.
pub async fn auto_match_bill(
    cx: &mut Cx<'_>,
    bill_id: Uuid,
) -> Result<Option<Value>, CommandError> {
    place_bill(cx, bill_id, true).await
}

/// `wait` false: skip the bill when another transaction holds one of the
/// vendor's POs, rather than wait while this one holds a PO already.
async fn place_bill(
    cx: &mut Cx<'_>,
    bill_id: Uuid,
    wait: bool,
) -> Result<Option<Value>, CommandError> {
    if !enabled(cx).await? {
        return Ok(None);
    }
    let Some(bill) = store::get_bill(&mut cx.tx, bill_id).await? else {
        return Ok(None);
    };
    if bill.state != payvy_domain::bills::State::Open
        || bill.released_at.is_some()
        || !po_store::allocations_for_bill(&mut cx.tx, bill.id)
            .await?
            .is_empty()
    {
        return Ok(None);
    }
    let bill = fill_hints_from_reading(cx, bill).await?;
    if bill.po_reference.is_none() && bill.service_address.is_none() {
        return Ok(None);
    }
    let ids: Vec<Uuid> = po_store::list_pos(&mut cx.tx, Some(bill.vendor_id))
        .await?
        .into_iter()
        .filter(|p| p.status == "active")
        .map(|p| p.id)
        .collect();
    if ids.is_empty() {
        return Ok(None);
    }
    let locked = if wait {
        po_store::lock_pos(&mut cx.tx, &ids).await?
    } else {
        match po_store::try_lock_pos(&mut cx.tx, &ids).await? {
            Some(locked) => locked,
            None => return Ok(None),
        }
    };
    let locked: Vec<_> = locked
        .into_iter()
        .filter(|p| {
            p.status == "active"
                && p.vendor_id == bill.vendor_id
                && p.revision.is_some()
                && p.currency == bill.currency
        })
        .collect();
    let mut unbilled = Vec::with_capacity(locked.len());
    for po in &locked {
        let a = po_store::amounts(&mut cx.tx, po).await?;
        unbilled.push((a.authorized_cents - a.committed_cents()).max(0));
    }
    let site_refs = site_references(cx, bill.vendor_id).await?;
    let candidates: Vec<_> = locked
        .iter()
        .zip(&unbilled)
        .map(|(po, &left)| payvy_domain::purchase_orders::AutoCandidate {
            po_number: &po.po_number,
            vendor_reference: po.vendor_reference.as_deref(),
            site_reference: po
                .site_id
                .and_then(|id| site_refs.get(&id))
                .map(String::as_str),
            service_address: po.service_address.as_deref(),
            unbilled_cents: left,
            in_period: !payvy_domain::purchase_orders::outside_period(
                po.period_start,
                po.period_end,
                bill.invoice_date,
            ),
            period_start: po.period_start,
            period_end: po.period_end,
        })
        .collect();
    let (bill_policies, _) = policies_for_bill(cx, &bill).await?;
    let cover_cents = super::bills::payable(cx, bill.id, bill.amount_cents)
        .await?
        .payable_cents;
    let Some((i, rule)) = payvy_domain::purchase_orders::auto_match(
        cover_cents,
        bill.po_reference.as_deref(),
        bill.service_address.as_deref(),
        bill.invoice_date,
        bill_policies.period_rule,
        &candidates,
    ) else {
        return Ok(None);
    };
    let po = &locked[i];
    let rev = po
        .revision
        .as_ref()
        .expect("filtered to POs with a revision");
    let id = po_store::insert_allocation(
        &mut cx.tx,
        cx.org,
        po.id,
        rev.id,
        Some(bill.id),
        cover_cents,
        "reserved",
        "match",
        AUTO_MATCHER,
        None,
        None,
        None,
        cx.now,
    )
    .await?;
    po_store::supersede_open_po_match_suggestion(&mut cx.tx, bill.id).await?;
    let triggered_by = cx.actor.name.clone();
    cx.emit_as(
        AUTO_MATCHER,
        "po.match_applied",
        po.id,
        json!({ "bill_id": bill.id, "allocation_id": id, "amount_cents": cover_cents,
                "automatic": true, "rule": rule.as_str(), "triggered_by": triggered_by }),
    )
    .await?;
    Ok(Some(json!({
        "po_id": po.id, "po_number": po.po_number, "allocation_id": id,
        "amount_cents": cover_cents, "rule": rule.as_str(),
    })))
}

/// After a PO becomes active or changes: place the vendor's open bills
/// that have no PO yet, each by `auto_match_bill`'s rule. What was placed.
/// The caller holds a PO already, so nothing here waits on a lock: a bill
/// or PO another write holds is skipped and placed by a person, or at the
/// next PO change.
/// Each live site's vendor reference, for the exact comparison in
/// `auto_match`. A retired site's reference names nothing, and neither does
/// one that two live sites share.
async fn site_references(
    cx: &mut Cx<'_>,
    vendor: Uuid,
) -> Result<std::collections::HashMap<Uuid, String>, CommandError> {
    let live: Vec<_> = store::sites::list(&mut cx.tx, vendor)
        .await?
        .into_iter()
        .filter(|s| s.retired_at.is_none() && s.reference_key.is_some())
        .collect();
    // A reference on two sites names neither.
    Ok(live
        .iter()
        .filter(|s| {
            live.iter()
                .filter(|o| o.reference_key == s.reference_key)
                .count()
                == 1
        })
        .filter_map(|s| s.vendor_reference.clone().map(|r| (s.id, r)))
        .collect())
}

pub async fn auto_match_vendor(
    cx: &mut Cx<'_>,
    vendor_id: Uuid,
) -> Result<Vec<Value>, CommandError> {
    if !enabled(cx).await? {
        return Ok(Vec::new());
    }
    let mut placed = Vec::new();
    for bill_id in po_store::unmatched_open_bills(&mut cx.tx, vendor_id).await? {
        if let Some(mut m) = place_bill(cx, bill_id, false).await? {
            m["bill_id"] = json!(bill_id);
            placed.push(m);
        }
    }
    Ok(placed)
}

/// A PO command's result, with the bills it placed when the PO is active.
async fn and_auto_match(cx: &mut Cx<'_>, mut result: Value) -> Result<Value, CommandError> {
    if result["status"] == "active"
        && let Some(vendor) = result["vendor_id"]
            .as_str()
            .and_then(|v| v.parse::<Uuid>().ok())
    {
        let placed = auto_match_vendor(cx, vendor).await?;
        if !placed.is_empty() {
            result["auto_matched"] = json!(placed);
        }
    }
    Ok(result)
}

// ── External PO feed: upsert, standing authorization ───────────────────────────

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn metadata_object(value: Option<Value>) -> Result<Value, CommandError> {
    match value {
        None | Some(Value::Null) => Ok(json!({})),
        Some(v) if v.is_object() => Ok(v),
        Some(_) => Err(CommandError::Invalid("metadata must be an object".into())),
    }
}

fn line_body(lines: &[po_store::NewLine]) -> Value {
    Value::Array(
        lines
            .iter()
            .map(|l| {
                json!({
                    "account": l.account,
                    "amount_cents": l.amount_cents,
                    "description": l.description,
                    "quantity": l.quantity,
                    "unit": l.unit,
                    "unit_price_cents": l.unit_price_cents,
                })
            })
            .collect(),
    )
}

fn same_lines(stored: &[po_store::PoLine], incoming: &[po_store::NewLine]) -> bool {
    stored.len() == incoming.len()
        && stored.iter().zip(incoming).all(|(s, n)| {
            s.description == n.description
                && s.quantity == n.quantity
                && s.unit == n.unit
                && s.unit_price_cents == n.unit_price_cents
                && s.amount_cents == n.amount_cents
                && s.account == n.account
        })
}

fn po_number_taken(err: &anyhow::Error) -> bool {
    err.to_string().contains("purchase_orders_org_id_po_number")
}

struct PreparedUpsert {
    site_id: Option<Uuid>,
    number: String,
    source: String,
    external_id: String,
    owner: Option<String>,
    address: Option<String>,
    reference: Option<String>,
    metadata: Value,
    lines: Vec<po_store::NewLine>,
    hash: String,
    period_start: Option<NaiveDate>,
    period_end: Option<NaiveDate>,
    final_period: bool,
    authorized: Cents,
    vendor_id: Uuid,
}

impl PreparedUpsert {
    fn feed(&self) -> po_store::FeedFields<'_> {
        po_store::FeedFields {
            owner: self.owner.as_deref(),
            write_owner: self.owner.is_some(),
            service_address: self.address.as_deref(),
            period_start: self.period_start,
            period_end: self.period_end,
            vendor_reference: self.reference.as_deref(),
            metadata: &self.metadata,
            final_period: self.final_period,
            body_hash: Some(&self.hash),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Upsert {
    site_id: Option<Uuid>,
    vendor_id: Uuid,
    po_number: String,
    external_source: String,
    external_id: String,
    authorized_cents: Cents,
    owner: Option<String>,
    service_address: Option<String>,
    period_start: Option<NaiveDate>,
    period_end: Option<NaiveDate>,
    vendor_reference: Option<String>,
    #[serde(default)]
    final_period: bool,
    #[serde(default)]
    metadata: Option<Value>,
    #[serde(default)]
    custom: Option<Value>,
    lines: Vec<LineIn>,
}

fn prepare_upsert(input: Upsert) -> Result<PreparedUpsert, CommandError> {
    let number = input.po_number.trim().to_owned();
    let source = input.external_source.trim().to_owned();
    let external_id = input.external_id.trim().to_owned();
    if number.is_empty() || source.is_empty() || external_id.is_empty() {
        return Err(CommandError::Invalid(
            "po_number, external_source and external_id are required".into(),
        ));
    }
    if input.authorized_cents <= 0 {
        return Err(CommandError::Invalid(
            "authorized_cents must be over 0".into(),
        ));
    }
    // Sender path: keep accepting arbitrary metadata (and optional custom
    // alias) without custom-field validation so integrations never fail when
    // an Admin defines or changes a custom field.
    let mut metadata = metadata_object(input.metadata)?;
    if let Some(c) = input.custom
        && !c.is_null()
    {
        let c_obj = c
            .as_object()
            .ok_or_else(|| CommandError::Invalid("custom must be an object".into()))?;
        let m_obj = metadata.as_object_mut().expect("metadata is object");
        for (k, v) in c_obj {
            m_obj.insert(k.clone(), v.clone());
        }
    }
    let owner = text(input.owner);
    let address = text(input.service_address);
    let reference = text(input.vendor_reference);
    let parsed = lines(&input.lines)?;
    let mut body = json!({
        "authorized_cents": input.authorized_cents,
        "external_id": external_id,
        "external_source": source,
        "final_period": input.final_period,
        "lines": line_body(&parsed),
        "metadata": metadata,
        "owner": owner,
        "period_end": input.period_end,
        "period_start": input.period_start,
        "po_number": number,
        "service_address": address,
        "vendor_id": input.vendor_id,
        "vendor_reference": reference,
    });
    if let Some(site) = input.site_id {
        body["site_id"] = json!(site);
    }
    let hash = sha256_hex(&serde_json::to_vec(&body).expect("upsert body serializes"));
    Ok(PreparedUpsert {
        site_id: input.site_id,
        number,
        source,
        external_id,
        owner,
        address,
        reference,
        metadata,
        lines: parsed,
        hash,
        period_start: input.period_start,
        period_end: input.period_end,
        final_period: input.final_period,
        authorized: input.authorized_cents,
        vendor_id: input.vendor_id,
    })
}

async fn with_outcome(cx: &mut Cx<'_>, id: Uuid, outcome: &str) -> Result<Value, CommandError> {
    let po = must_po(cx, id).await?;
    let mut view = view(cx, &po).await?;
    view["outcome"] = json!(outcome);
    Ok(view)
}

/// Lock this key's standing authorizations for the source, before any
/// membership is read. Two statements on purpose: a removal that holds
/// the lock and has deleted a vendor row but not committed must be seen
/// to its end, and only a statement issued after the lock waits can see
/// the committed result (a single join-and-lock under READ COMMITTED
/// hands back its original snapshot).
async fn lock_key_auths(
    cx: &mut Cx<'_>,
    source: &str,
) -> Result<Vec<po_store::SourceAuth>, CommandError> {
    match cx.actor.key_id {
        Some(key_id) if cx.actor.kind == store::ActorKind::Agent => {
            Ok(po_store::lock_auths_for_key_source(&mut cx.tx, key_id, source).await?)
        }
        _ => Ok(Vec::new()),
    }
}

/// Among authorizations already locked by `lock_key_auths`, the one
/// naming this vendor. Read after the lock, in its own statement.
async fn covering_auth(
    cx: &mut Cx<'_>,
    locked: &[po_store::SourceAuth],
    vendor_id: Uuid,
) -> Result<Option<po_store::SourceAuth>, CommandError> {
    if locked.is_empty() {
        return Ok(None);
    }
    let ids: Vec<Uuid> = locked.iter().map(|a| a.id).collect();
    Ok(po_store::auth_among_covering(&mut cx.tx, &ids, vendor_id).await?)
}

/// The standing authorization for this caller, when they authenticated as
/// its agent key and the request's source is the source stored on it.
async fn standing_auth(
    cx: &mut Cx<'_>,
    vendor_id: Uuid,
    request_source: &str,
) -> Result<Option<po_store::SourceAuth>, CommandError> {
    let locked = lock_key_auths(cx, request_source).await?;
    covering_auth(cx, &locked, vendor_id).await
}

/// Whether this key may end (close, cancel, and their kin) a PO of this
/// source and vendor: the same lock first, membership read after it.
async fn locked_key_can_end(
    cx: &mut Cx<'_>,
    key_id: Uuid,
    source: &str,
    vendor_id: Uuid,
) -> Result<bool, CommandError> {
    let locked = po_store::lock_auths_for_key_source(&mut cx.tx, key_id, source).await?;
    if locked.is_empty() {
        return Ok(false);
    }
    Ok(po_store::key_can_end(&mut cx.tx, key_id, source, vendor_id).await?)
}

/// A feed upsert creates a PO only for the authorized key. `po.create` and
/// `po.import` stay open until a standing authorization covers the source;
/// after that, only that key can take an external id on it.
async fn ensure_can_create(
    cx: &mut Cx<'_>,
    source: &str,
    vendor_id: Uuid,
    feed: bool,
) -> Result<(), CommandError> {
    if cx.actor.kind == store::ActorKind::Agent {
        // Lock first, membership second, so a removal in flight settles
        // before this check answers (see lock_key_auths).
        let mine = lock_key_auths(cx, source).await?;
        if covering_auth(cx, &mine, vendor_id).await?.is_some() {
            return Ok(());
        }
        if !mine.is_empty() {
            // The key is right; the vendor is not named on its list. The
            // `po_source_vendor:` prefix is the stable detail a sending
            // system branches on (as `po_already_declared:` is).
            let name = store::get_vendor(&mut cx.tx, vendor_id)
                .await?
                .map_or_else(|| vendor_id.to_string(), |v| v.name);
            return Err(CommandError::Conflict(format!(
                "po_source_vendor: source {source} isn't authorized to send purchase orders for {name}; an Admin can add the vendor in Settings > Purchase orders"
            )));
        }
        if po_store::source_has_active_auth(&mut cx.tx, source).await? {
            return Err(CommandError::Conflict(
                "po_source: only the authorized key can create a purchase order for this source"
                    .into(),
            ));
        }
        if feed {
            return Err(CommandError::Conflict(format!(
                "po_source: no system is authorized to send purchase orders for source {source}; an Admin can grant one in Settings > Purchase orders"
            )));
        }
        return Ok(());
    }
    if feed || po_store::source_has_active_auth(&mut cx.tx, source).await? {
        return Err(CommandError::Conflict(
            "po_source: only the authorized key can create a purchase order for this source".into(),
        ));
    }
    Ok(())
}

/// Activate a draft when this caller is the authorized key and the amount is
/// within the limit. Any other caller, or a PO over the limit, stays a draft.
async fn try_auto_activate(cx: &mut Cx<'_>, po_id: Uuid) -> Result<bool, CommandError> {
    let po = must_po(cx, po_id).await?;
    if po.status != "draft" || po.revision.is_none() {
        return Ok(false);
    }
    let Some(source) = po.external_source.clone() else {
        return Ok(false);
    };
    let Some(auth) = standing_auth(cx, po.vendor_id, &source).await? else {
        return Ok(false);
    };
    let authorized = po
        .revision
        .as_ref()
        .map(|r| r.authorized_cents)
        .unwrap_or(0);
    if authorized > auth.max_cents {
        return Ok(false);
    }
    let owner = match text(po.owner.clone()) {
        Some(owner) => owner,
        None => {
            po_store::update_po_details(
                &mut cx.tx,
                po.id,
                Some(&auth.owner),
                po.service_address.as_deref(),
                po.period_start,
                po.period_end,
                cx.now,
            )
            .await?;
            auth.owner.clone()
        }
    };
    let people = store::people(&mut cx.tx, cx.org).await?;
    if !people.iter().any(|p| p.actor == owner) {
        return Ok(false);
    }
    let po = must_po(cx, po_id).await?;
    let amounts = po_store::amounts(&mut cx.tx, &po).await?;
    if amounts.committed_cents() > amounts.ceiling_cents() {
        return Ok(false);
    }
    po_store::set_status(
        &mut cx.tx,
        po.id,
        "active",
        Some(&auth.authorized_by),
        None,
        cx.now,
    )
    .await?;
    cx.emit(
        "po.activated",
        po.id,
        json!({
            "po_number": po.po_number,
            "activated_by": auth.authorized_by,
            "authorization_id": auth.id,
        }),
    )
    .await?;
    Ok(true)
}

async fn same_body(
    cx: &mut Cx<'_>,
    po: &po_store::PurchaseOrder,
    prepared: &PreparedUpsert,
) -> Result<bool, CommandError> {
    if po.vendor_id != prepared.vendor_id || po.po_number != prepared.number {
        return Ok(false);
    }
    if prepared.site_id.is_some() && prepared.site_id != po.site_id {
        return Ok(false);
    }
    if prepared.owner.is_some() && prepared.owner != po.owner {
        return Ok(false);
    }
    let authorized = po.revision.as_ref().map(|r| r.authorized_cents);
    if authorized != Some(prepared.authorized) {
        return Ok(false);
    }
    if po.service_address != prepared.address
        || po.period_start != prepared.period_start
        || po.period_end != prepared.period_end
        || po.vendor_reference != prepared.reference
        || po.final_period != prepared.final_period
        || po.metadata != prepared.metadata
    {
        return Ok(false);
    }
    let stored = match &po.revision {
        Some(r) => po_store::lines_for(&mut cx.tx, r.id).await?,
        None => Vec::new(),
    };
    Ok(same_lines(&stored, &prepared.lines))
}

/// An increase applies only inside the standing limit. A decrease applies
/// when the new amount still covers reserved plus consumed. Either one that
/// does not is left for a person, and this call writes nothing.
fn amount_change(
    current: Cents,
    new: Cents,
    committed: Cents,
    limit: Option<Cents>,
) -> Result<(), CommandError> {
    if new < current && new < committed {
        return Err(CommandError::Conflict(format!(
            "po_needs_person: authorized {new} is under the {committed} already reserved or consumed"
        )));
    }
    if new > current {
        match limit {
            Some(limit) if new <= limit => {}
            Some(limit) => {
                return Err(CommandError::Conflict(format!(
                    "po_needs_person: an increase to {new} is above the standing limit of {limit}"
                )));
            }
            None => {
                return Err(CommandError::Conflict(format!(
                    "po_needs_person: an increase to {new} needs a person; no standing limit covers it"
                )));
            }
        }
    }
    Ok(())
}

async fn apply_existing(
    cx: &mut Cx<'_>,
    po: po_store::PurchaseOrder,
    mut prepared: PreparedUpsert,
) -> Result<Value, CommandError> {
    // The sender owns the keys it sends. A defined custom field it doesn't
    // send keeps the value already on the PO, so a resend never erases what
    // a person filled in.
    if let (Some(stored), Some(sent)) = (po.metadata.as_object(), prepared.metadata.as_object_mut())
    {
        let defs = super::custom_fields::load_defs(cx).await?;
        for (key, value) in stored {
            if !sent.contains_key(key)
                && defs.iter().any(|d| {
                    d.key == *key
                        && d.applies(payvy_domain::custom_fields::EntityKind::PurchaseOrder)
                })
            {
                sent.insert(key.clone(), value.clone());
            }
        }
    }
    let prepared = &prepared;
    if po.status == "closed" || po.status == "canceled" {
        return Err(CommandError::Conflict(format!(
            "po_closed: PO {} is {}",
            po.po_number, po.status
        )));
    }
    if po.body_hash.as_deref() == Some(prepared.hash.as_str())
        && prepared.site_id.is_none_or(|id| Some(id) == po.site_id)
        && po.status != "draft"
    {
        return with_outcome(cx, po.id, "unchanged").await;
    }
    if po.vendor_id != prepared.vendor_id || po.po_number != prepared.number {
        return Err(CommandError::Conflict(
            "po_identity: vendor, number and currency cannot change".into(),
        ));
    }
    if same_body(cx, &po, prepared).await? {
        po_store::update_feed(&mut cx.tx, po.id, &prepared.feed(), cx.now).await?;
        // A hold stays until a person clears it. The same body does not lift it
        // or activate the PO.
        if po.status == "draft" && !po.person_hold && try_auto_activate(cx, po.id).await? {
            return with_outcome(cx, po.id, "activated").await;
        }
        return with_outcome(cx, po.id, "unchanged").await;
    }
    if po.person_hold {
        return Err(CommandError::Conflict(format!(
            "po_needs_person: a person edited PO {}; the sync cannot change it",
            po.po_number
        )));
    }
    // A draft takes a new body from the authorized key only.
    let Some(auth) = standing_auth(cx, po.vendor_id, &prepared.source).await? else {
        return Err(CommandError::Conflict(format!(
            "po_needs_person: only the authorized key can revise PO {}",
            po.po_number
        )));
    };
    if po.status == "active" || po.status == "suspended" {
        let current = po
            .revision
            .as_ref()
            .map(|r| r.authorized_cents)
            .ok_or_else(|| {
                CommandError::Conflict("po_closed: the PO has no authorized amount".into())
            })?;
        let amounts = po_store::amounts(&mut cx.tx, &po).await?;
        amount_change(
            current,
            prepared.authorized,
            amounts.committed_cents(),
            Some(auth.max_cents),
        )?;
        po_store::update_feed(&mut cx.tx, po.id, &prepared.feed(), cx.now).await?;
        let po = must_po(cx, po.id).await?;
        make_revision(
            cx,
            &po,
            prepared.authorized,
            Some(prepared.lines.clone()),
            Some(format!("synced from {}", prepared.source)),
        )
        .await?;
        cx.emit(
            "po.revised",
            po.id,
            json!({ "authorized_cents": prepared.authorized, "reason": format!("synced from {}", prepared.source) }),
        )
        .await?;
        return with_outcome(cx, po.id, "revised").await;
    }
    po_store::update_feed(&mut cx.tx, po.id, &prepared.feed(), cx.now).await?;
    let po = must_po(cx, po.id).await?;
    make_revision(
        cx,
        &po,
        prepared.authorized,
        Some(prepared.lines.clone()),
        Some(format!("synced from {}", prepared.source)),
    )
    .await?;
    let outcome = if try_auto_activate(cx, po.id).await? {
        "activated"
    } else {
        "updated"
    };
    with_outcome(cx, po.id, outcome).await
}

/// `po.upsert`, then any of the vendor's open bills the PO now plainly
/// covers are placed on it (an unchanged resend places nothing new).
pub async fn upsert(cx: &mut Cx<'_>, input: Upsert) -> Result<Value, CommandError> {
    po_store::lock_outside_payments(&mut cx.tx, cx.org).await?;
    let site_id = input.site_id;
    let mut result = upsert_po(cx, input).await?;
    let id: Uuid = serde_json::from_value(result["id"].clone()).map_err(anyhow::Error::from)?;
    let po = must_po(cx, id).await?;
    // An exact resend may acquire a newly created site, but never undo a
    // manual assignment/clear or detach an existing retired site's history.
    if result["outcome"] != "unchanged" || (po.site_id.is_none() && !po.site_assigned_manually) {
        super::sites::attach(cx, &po, site_id).await?;
        let fresh = must_po(cx, id).await?;
        if fresh.site_id != po.site_id {
            let outcome = if result["outcome"] == "unchanged" {
                json!("updated")
            } else {
                result["outcome"].clone()
            };
            result = view(cx, &fresh).await?;
            result["outcome"] = outcome;
        }
    }
    and_auto_match(cx, result).await
}

async fn upsert_po(cx: &mut Cx<'_>, input: Upsert) -> Result<Value, CommandError> {
    ensure_enabled(cx).await?;
    let prepared = prepare_upsert(input)?;
    store::get_vendor(&mut cx.tx, prepared.vendor_id)
        .await?
        .ok_or(CommandError::NotFound("vendor"))?;
    if let Some(po) =
        po_store::lock_po_by_external(&mut cx.tx, &prepared.source, &prepared.external_id).await?
    {
        return apply_existing(cx, po, prepared).await;
    }
    ensure_can_create(cx, &prepared.source, prepared.vendor_id, true).await?;
    let inserted = po_store::insert_feed_po(
        &mut cx.tx,
        cx.org,
        &po_store::NewFeedPo {
            vendor_id: prepared.vendor_id,
            po_number: &prepared.number,
            external_source: &prepared.source,
            external_id: &prepared.external_id,
            created_by: &cx.actor.name,
            feed: prepared.feed(),
        },
        cx.now,
    )
    .await
    .map_err(|err| {
        if po_number_taken(&err) {
            CommandError::Conflict(format!(
                "a purchase order {} already exists",
                prepared.number
            ))
        } else {
            CommandError::Internal(err)
        }
    })?;
    let Some(id) = inserted else {
        let po = po_store::lock_po_by_external(&mut cx.tx, &prepared.source, &prepared.external_id)
            .await?
            .ok_or(CommandError::NotFound("purchase order"))?;
        return apply_existing(cx, po, prepared).await;
    };
    cx.emit(
        "po.created",
        id,
        json!({ "po_number": prepared.number, "vendor_id": prepared.vendor_id, "external_id": prepared.external_id }),
    )
    .await?;
    let po = must_po(cx, id).await?;
    make_revision(
        cx,
        &po,
        prepared.authorized,
        Some(prepared.lines.clone()),
        Some(format!("synced from {}", prepared.source)),
    )
    .await?;
    let outcome = if try_auto_activate(cx, id).await? {
        "activated"
    } else {
        "created"
    };
    with_outcome(cx, id, outcome).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SourceAuthorize {
    source: String,
    key_id: Uuid,
    vendor_ids: Vec<Uuid>,
    max_cents: Cents,
    owner: String,
}

pub async fn source_authorize(
    cx: &mut Cx<'_>,
    input: SourceAuthorize,
) -> Result<Value, CommandError> {
    ensure_enabled(cx).await?;
    let source = text(Some(input.source))
        .ok_or_else(|| CommandError::Invalid("source is required".into()))?;
    let owner =
        text(Some(input.owner)).ok_or_else(|| CommandError::Invalid("owner is required".into()))?;
    if !store::live_agent_key(&mut cx.tx, cx.org, input.key_id).await? {
        return Err(CommandError::Invalid(format!(
            "key {} isn't an agent key in this company",
            input.key_id
        )));
    }
    if input.max_cents <= 0 {
        return Err(CommandError::Invalid("max_cents must be over 0".into()));
    }
    if input.vendor_ids.is_empty() {
        return Err(CommandError::Invalid("name at least one vendor".into()));
    }
    let people = store::people(&mut cx.tx, cx.org).await?;
    if !people.iter().any(|p| p.actor == owner) {
        return Err(CommandError::Invalid(format!(
            "the owner {owner:?} isn't a person in this company; set the owner to someone in Settings > People"
        )));
    }
    let mut vendor_ids = input.vendor_ids;
    vendor_ids.sort();
    vendor_ids.dedup();
    let found = po_store::lock_vendors(&mut cx.tx, &vendor_ids).await?;
    if found != vendor_ids.len() {
        return Err(CommandError::NotFound("vendor"));
    }
    let taken = po_store::vendors_already_authorized(&mut cx.tx, &source, &vendor_ids).await?;
    if let Some(first) = taken.first() {
        let name = store::get_vendor(&mut cx.tx, *first)
            .await?
            .map_or_else(|| first.to_string(), |v| v.name);
        return Err(CommandError::Conflict(format!(
            "source {source} is already authorized for {name}; add vendors to the existing authorization in Settings > Purchase orders, or revoke that authorization first"
        )));
    }
    let id = po_store::insert_source_auth(
        &mut cx.tx,
        cx.org,
        &po_store::NewSourceAuth {
            source: &source,
            key_id: input.key_id,
            max_cents: input.max_cents,
            owner: &owner,
            vendor_ids: &vendor_ids,
            by: &cx.actor.name,
        },
        cx.now,
    )
    .await?;
    cx.emit(
        "po.source_authorized",
        id,
        json!({
            "source": source,
            "key_id": input.key_id,
            "vendor_ids": vendor_ids,
            "max_cents": input.max_cents,
            "owner": owner,
            "authorized_by": cx.actor.name,
        }),
    )
    .await?;
    Ok(json!({
        "id": id,
        "source": source,
        "key_id": input.key_id,
        "vendor_ids": vendor_ids,
        "max_cents": input.max_cents,
        "owner": owner,
        "authorized_by": cx.actor.name,
        "outcome": "authorized",
    }))
}

/// The standing authorizations, for Settings > Purchase orders.
pub async fn source_list(cx: &mut Cx<'_>, _input: NoInput) -> Result<Value, CommandError> {
    let authorizations = po_store::list_source_auths(&mut cx.tx).await?;
    Ok(json!({ "authorizations": authorizations }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SourceRevoke {
    authorization_id: Uuid,
}

pub async fn source_revoke(cx: &mut Cx<'_>, input: SourceRevoke) -> Result<Value, CommandError> {
    ensure_enabled(cx).await?;
    let changed =
        po_store::revoke_source_auth(&mut cx.tx, input.authorization_id, &cx.actor.name, cx.now)
            .await?
            .ok_or(CommandError::NotFound("authorization"))?;
    let auth = po_store::source_auth(&mut cx.tx, input.authorization_id)
        .await?
        .ok_or(CommandError::NotFound("authorization"))?;
    if changed {
        cx.emit(
            "po.source_revoked",
            auth.id,
            json!({ "source": auth.source, "revoked_by": cx.actor.name }),
        )
        .await?;
    }
    Ok(json!({
        "id": auth.id,
        "source": auth.source,
        "max_cents": auth.max_cents,
        "owner": auth.owner,
        "authorized_by": auth.authorized_by,
        "outcome": if changed { "revoked" } else { "unchanged" },
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SourceVendors {
    authorization_id: Uuid,
    vendor_ids: Vec<Uuid>,
}

/// The authorization as `po.source_list` shows it, after a change.
async fn auth_listing(cx: &mut Cx<'_>, id: Uuid) -> Result<Value, CommandError> {
    let all = po_store::list_source_auths(&mut cx.tx).await?;
    let one = all
        .into_iter()
        .find(|a| a.id == id)
        .ok_or(CommandError::NotFound("authorization"))?;
    serde_json::to_value(one).map_err(|e| CommandError::Internal(e.into()))
}

/// Lock the authorization first, then the vendors: a feed write locks
/// the authorization and then takes key-share locks on vendor rows as
/// it inserts a purchase order, so this is the one order both sides
/// use and neither can hold what the other wants. Refuse unless the
/// authorization is standing: not revoked, and its key not revoked.
async fn standing_locked(
    cx: &mut Cx<'_>,
    input: &SourceVendors,
) -> Result<(po_store::SourceAuth, Vec<Uuid>), CommandError> {
    if input.vendor_ids.is_empty() {
        return Err(CommandError::Invalid("name at least one vendor".into()));
    }
    let mut vendor_ids = input.vendor_ids.clone();
    vendor_ids.sort();
    vendor_ids.dedup();
    let auth = po_store::lock_source_auth(&mut cx.tx, input.authorization_id)
        .await?
        .ok_or(CommandError::NotFound("authorization"))?;
    if po_store::lock_vendors(&mut cx.tx, &vendor_ids).await? != vendor_ids.len() {
        return Err(CommandError::NotFound("vendor"));
    }
    if auth.revoked_at.is_some() {
        return Err(CommandError::Conflict(format!(
            "the authorization for source {} was revoked; grant a new one in Settings > Purchase orders",
            auth.source
        )));
    }
    if !store::live_agent_key(&mut cx.tx, cx.org, auth.key_id).await? {
        return Err(CommandError::Conflict(format!(
            "the agent key on the authorization for source {} was revoked; grant a new one in Settings > Purchase orders",
            auth.source
        )));
    }
    Ok((auth, vendor_ids))
}

async fn vendor_name(cx: &mut Cx<'_>, id: Uuid) -> Result<String, CommandError> {
    Ok(store::get_vendor(&mut cx.tx, id)
        .await?
        .map_or_else(|| id.to_string(), |v| v.name))
}

pub async fn source_add_vendors(
    cx: &mut Cx<'_>,
    input: SourceVendors,
) -> Result<Value, CommandError> {
    ensure_enabled(cx).await?;
    let (auth, vendor_ids) = standing_locked(cx, &input).await?;
    let current = po_store::auth_vendor_ids(&mut cx.tx, auth.id).await?;
    for id in &vendor_ids {
        if current.contains(id) {
            return Err(CommandError::Conflict(format!(
                "{} is already named on this authorization",
                vendor_name(cx, *id).await?
            )));
        }
    }
    let others =
        po_store::vendors_on_other_auth(&mut cx.tx, &auth.source, auth.id, &vendor_ids).await?;
    if let Some((vendor_id, other_id)) = others.first() {
        return Err(CommandError::Conflict(format!(
            "{} is already named on authorization {other_id} for source {}; add it there, or remove it there first",
            vendor_name(cx, *vendor_id).await?,
            auth.source
        )));
    }
    // All-or-nothing: every refusal above returns before any insert.
    po_store::add_auth_vendors(&mut cx.tx, cx.org, auth.id, &vendor_ids).await?;
    let after = po_store::auth_vendor_ids(&mut cx.tx, auth.id).await?;
    cx.emit(
        "po.source_vendors_added",
        auth.id,
        json!({
            "authorization_id": auth.id, "source": auth.source,
            "vendor_ids": vendor_ids, "vendors_after": after,
        }),
    )
    .await?;
    Ok(json!({ "authorization": auth_listing(cx, auth.id).await? }))
}

pub async fn source_remove_vendors(
    cx: &mut Cx<'_>,
    input: SourceVendors,
) -> Result<Value, CommandError> {
    ensure_enabled(cx).await?;
    let (auth, vendor_ids) = standing_locked(cx, &input).await?;
    let current = po_store::auth_vendor_ids(&mut cx.tx, auth.id).await?;
    for id in &vendor_ids {
        if !current.contains(id) {
            return Err(CommandError::Conflict(format!(
                "{} isn't named on this authorization",
                vendor_name(cx, *id).await?
            )));
        }
    }
    if current.len() <= vendor_ids.len() {
        return Err(CommandError::Conflict(format!(
            "that would leave source {} with no vendors; revoke the authorization instead",
            auth.source
        )));
    }
    let removed_po_count =
        po_store::count_open_pos_of_vendors(&mut cx.tx, &auth.source, &vendor_ids).await?;
    po_store::remove_auth_vendors(&mut cx.tx, auth.id, &vendor_ids).await?;
    let after = po_store::auth_vendor_ids(&mut cx.tx, auth.id).await?;
    cx.emit(
        "po.source_vendors_removed",
        auth.id,
        json!({
            "authorization_id": auth.id, "source": auth.source,
            "vendor_ids": vendor_ids, "vendors_after": after,
            "removed_po_count": removed_po_count,
        }),
    )
    .await?;
    Ok(json!({
        "authorization": auth_listing(cx, auth.id).await?,
        "removed_po_count": removed_po_count,
    }))
}

// ── Paid outside Payvy declarations ─────────────────────────────────────────

const OUTSIDE_METHODS: &[&str] = &["card", "check", "ach", "wire", "cash", "other"];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeclarePaid {
    po_id: Option<Uuid>,
    external_source: Option<String>,
    external_id: Option<String>,
    amount_cents: Cents,
    method: String,
    paid_on: NaiveDate,
    note: String,
    reference: Option<String>,
    invoice_number: Option<String>,
}

pub async fn declare_paid(cx: &mut Cx<'_>, input: DeclarePaid) -> Result<Value, CommandError> {
    ensure_enabled(cx).await?;
    if input.amount_cents <= 0 {
        return Err(CommandError::Invalid(
            "amount_cents must be greater than zero".into(),
        ));
    }
    if !OUTSIDE_METHODS.contains(&input.method.as_str()) {
        return Err(CommandError::Invalid(
            "method is card, check, ach, wire, cash or other".into(),
        ));
    }
    let note =
        text(Some(input.note)).ok_or_else(|| CommandError::Invalid("a note is required".into()))?;
    let reference = text(input.reference);
    if let Some(ref r) = reference
        && r.chars().count() > 64
    {
        return Err(CommandError::Invalid(
            "reference must be at most 64 characters".into(),
        ));
    }
    let invoice_number = text(input.invoice_number);
    if input.paid_on > cx.today() {
        return Err(CommandError::Invalid(
            "paid_on cannot be in the future".into(),
        ));
    }
    if input.po_id.is_some() && cx.actor.kind != store::ActorKind::Person {
        return Err(CommandError::PersonOnly("po.declare_paid"));
    }
    po_store::lock_outside_payments(&mut cx.tx, cx.org).await?;
    let by_external = input.po_id.is_none();
    let mut po = match (
        input.po_id,
        text(input.external_source),
        text(input.external_id),
    ) {
        (Some(id), None, None) => must_po(cx, id).await?,
        (None, Some(source), Some(ext)) => po_store::po_by_external(&mut cx.tx, &source, &ext)
            .await?
            .ok_or(CommandError::NotFound("purchase order"))?,
        _ => {
            return Err(CommandError::Invalid(
                "give po_id, or external_source and external_id".into(),
            ));
        }
    };
    let locked = po_store::lock_pos(&mut cx.tx, &[po.id]).await?;
    po = locked
        .into_iter()
        .next()
        .ok_or(CommandError::NotFound("purchase order"))?;
    let declared_by_source = if by_external {
        let source = po.external_source.as_deref().unwrap_or("");
        let allowed = match cx.actor.key_id {
            Some(key_id) if cx.actor.kind == store::ActorKind::Agent => {
                locked_key_can_end(cx, key_id, source, po.vendor_id).await?
            }
            _ => false,
        };
        if !allowed {
            return Err(CommandError::Conflict(
                "po_source: only the authorized key can declare outside payments for this source"
                    .into(),
            ));
        }
        true
    } else {
        false
    };
    if po.status != "active" && po.status != "suspended" {
        return Err(CommandError::Conflict(format!(
            "PO {} is {}; outside payments can only be declared on active or suspended POs",
            po.po_number, po.status
        )));
    }
    let authorized_cents = po.revision.as_ref().map_or(0, |r| r.authorized_cents);
    if input.amount_cents > authorized_cents {
        return Err(CommandError::Conflict(format!(
            "declared amount {} exceeds PO {}'s authorized amount {}",
            payvy_domain::workflow::dollars(input.amount_cents),
            po.po_number,
            payvy_domain::workflow::dollars(authorized_cents)
        )));
    }
    if po_store::has_duplicate_outside_payment(
        &mut cx.tx,
        po.id,
        input.amount_cents,
        &input.method,
        input.paid_on,
        reference.as_deref(),
    )
    .await?
    {
        return Err(CommandError::Conflict(
            "po_already_declared: an identical outside-payment declaration already exists on this PO"
                .into(),
        ));
    }
    let decl = po_store::insert_outside_payment(
        &mut cx.tx,
        cx.org,
        &po_store::NewOutsidePayment {
            po_id: po.id,
            vendor_id: po.vendor_id,
            amount_cents: input.amount_cents,
            method: &input.method,
            paid_on: input.paid_on,
            reference: reference.as_deref(),
            note: &note,
            invoice_number: invoice_number.as_deref(),
            declared_by: &cx.actor.name,
            declared_by_source,
            declared_at: cx.now,
        },
    )
    .await?;
    cx.emit(
        "po.paid_outside_declared",
        po.id,
        json!({
            "declaration_id": decl.id,
            "po_id": po.id,
            "po_number": po.po_number,
            "vendor_id": po.vendor_id,
            "amount_cents": decl.amount_cents,
            "method": decl.method,
            "paid_on": decl.paid_on,
            "reference": decl.reference,
            "note": decl.note,
            "invoice_number": decl.invoice_number,
            "declared_by_source": decl.declared_by_source,
        }),
    )
    .await?;
    // If the declaration is immediately effective (e.g. accept_from_source)
    // and its paired bill is already Released, settle it now.
    settle_po_declarations(cx, po.id, po.vendor_id).await?;
    let decl = po_store::lock_outside_payment(&mut cx.tx, decl.id)
        .await?
        .unwrap_or(decl);
    Ok(json!({
        "declaration": decl,
        "purchase_order": view(cx, &po).await?,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConfirmPaid {
    declaration_id: Uuid,
    /// The person's choice not to email a remittance if confirming
    /// settles a bill now (absent or true sends one).
    send_remittance: Option<bool>,
}

// ── Customer funding ────────────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeclareFunded {
    po_id: Option<Uuid>,
    external_source: Option<String>,
    external_id: Option<String>,
    event_key: String,
    status: String,
    received_cents: Cents,
    due_cents: Option<Cents>,
    funded_on: NaiveDate,
    method: Option<String>,
    reference: Option<String>,
    note: Option<String>,
}

/// Resolve the PO a funding command names and check this caller may
/// record funding on it: a person with Prepare by `po_id`, or the agent
/// key on the standing authorization by `external_source` +
/// `external_id` for its own source and vendors. Takes the payment
/// gate's advisory lock first, then the PO row (the documented order),
/// so a funding change and `payments::submit` never interleave.
async fn funding_target(
    command: &'static str,
    cx: &mut Cx<'_>,
    po_id: Option<Uuid>,
    external_source: Option<String>,
    external_id: Option<String>,
) -> Result<po_store::PurchaseOrder, CommandError> {
    if po_id.is_some() && cx.actor.kind != store::ActorKind::Person {
        return Err(CommandError::PersonOnly(command));
    }
    po_store::lock_outside_payments(&mut cx.tx, cx.org).await?;
    let by_external = po_id.is_none();
    let po = match (po_id, text(external_source), text(external_id)) {
        (Some(id), None, None) => must_po(cx, id).await?,
        (None, Some(source), Some(ext)) => po_store::po_by_external(&mut cx.tx, &source, &ext)
            .await?
            .ok_or(CommandError::NotFound("purchase order"))?,
        _ => {
            return Err(CommandError::Invalid(
                "give po_id, or external_source and external_id".into(),
            ));
        }
    };
    let locked = po_store::lock_pos(&mut cx.tx, &[po.id]).await?;
    let po = locked
        .into_iter()
        .next()
        .ok_or(CommandError::NotFound("purchase order"))?;
    if by_external {
        let source = po.external_source.as_deref().unwrap_or("");
        if standing_auth(cx, po.vendor_id, source).await?.is_none() {
            return Err(CommandError::Conflict(
                "po_source: only the authorized key can record customer funding for this source"
                    .into(),
            ));
        }
    }
    if po.status == "canceled" {
        return Err(CommandError::Conflict(format!(
            "PO {} is canceled; customer funding cannot be recorded on it",
            po.po_number
        )));
    }
    Ok(po)
}

pub async fn declare_funded(cx: &mut Cx<'_>, input: DeclareFunded) -> Result<Value, CommandError> {
    ensure_enabled(cx).await?;
    let event_key = text(Some(input.event_key.clone())).ok_or_else(|| {
        CommandError::Invalid("event_key is required (1 to 120 characters)".into())
    })?;
    if event_key.chars().count() > 120 {
        return Err(CommandError::Invalid(
            "event_key must be at most 120 characters".into(),
        ));
    }
    let next_status = FundingStatus::parse(&input.status)
        .ok_or_else(|| CommandError::Invalid("status is full, held or partial".into()))?;
    if input.received_cents <= 0 {
        return Err(CommandError::Invalid(
            "received_cents must be greater than zero".into(),
        ));
    }
    if input.due_cents.is_some_and(|d| d <= 0) {
        return Err(CommandError::Invalid(
            "due_cents must be greater than zero".into(),
        ));
    }
    if let Some(m) = &input.method
        && !OUTSIDE_METHODS.contains(&m.as_str())
    {
        return Err(CommandError::Invalid(
            "method is card, check, ach, wire, cash or other".into(),
        ));
    }
    let reference = text(input.reference);
    if let Some(ref r) = reference {
        if r.chars().count() > 64 {
            return Err(CommandError::Invalid(
                "reference must be at most 64 characters".into(),
            ));
        }
        if payvy_pay::redact_numbers(r) != *r {
            return Err(CommandError::Invalid(
                "reference must not contain a card, account or routing number".into(),
            ));
        }
    }
    if input.funded_on > cx.today() {
        return Err(CommandError::Invalid(
            "funded_on cannot be in the future".into(),
        ));
    }
    let note = text(input.note);
    let po = funding_target(
        "po.declare_funded",
        cx,
        input.po_id,
        input.external_source,
        input.external_id,
    )
    .await?;
    let new = po_store::NewFunding {
        po_id: po.id,
        event_key: &event_key,
        status: &input.status,
        received_cents: input.received_cents,
        due_cents: input.due_cents,
        funded_on: input.funded_on,
        method: input.method.as_deref(),
        reference: reference.as_deref(),
        note: note.as_deref(),
        recorded_by: &cx.actor.name,
        recorded_at: cx.now,
    };
    match po_store::funding_by_key(&mut cx.tx, po.id, &event_key, true).await? {
        Some(row) if row.withdrawn_at.is_some() => Err(CommandError::Conflict(format!(
            "po_funding_withdrawn: event {event_key} on PO {} was withdrawn ({}); send a new event_key",
            po.po_number,
            row.withdrawn_reason
                .as_deref()
                .unwrap_or("no reason recorded")
        ))),
        Some(row) => {
            let unchanged = row.status == new.status
                && row.received_cents == new.received_cents
                && row.due_cents == new.due_cents
                && row.funded_on == new.funded_on
                && row.method.as_deref() == new.method
                && row.reference.as_deref() == new.reference
                && row.note.as_deref() == new.note;
            if unchanged {
                return Err(CommandError::Conflict(format!(
                    "po_funding_unchanged: event {event_key} on PO {} already records this funding",
                    po.po_number
                )));
            }
            let before = funding_view(&row);
            let prev_status = FundingStatus::parse(&row.status).unwrap_or(FundingStatus::Partial);
            let downgraded = prev_status.is_downgrade(next_status).then_some(cx.now);
            let updated = po_store::update_funding(&mut cx.tx, row.id, &new, downgraded).await?;
            cx.emit(
                "po.funding_updated",
                po.id,
                json!({ "funding_id": updated.id, "po_id": po.id, "po_number": po.po_number,
                        "event_key": event_key, "before": before, "after": funding_view(&updated) }),
            )
            .await?;
            if downgraded.is_some() {
                let recall_reason = format!(
                    "Card room withdrawn: customer funding on PO {} was downgraded from {} to {}",
                    po.po_number,
                    prev_status.as_str(),
                    next_status.as_str()
                );
                recall_per_bill_cards_for_lost_funding(cx, &po, updated.id, &recall_reason).await?;
            }
            funding_progressed(cx, po.id).await?;
            Ok(json!({ "funding": funding_view(&updated), "purchase_order": view(cx, &po).await? }))
        }
        None => {
            let inserted = po_store::insert_funding(&mut cx.tx, cx.org, &new).await?;
            cx.emit(
                "po.funding_declared",
                po.id,
                json!({ "funding_id": inserted.id, "po_id": po.id, "po_number": po.po_number,
                        "event_key": event_key, "status": inserted.status,
                        "received_cents": inserted.received_cents, "due_cents": inserted.due_cents,
                        "funded_on": inserted.funded_on, "method": inserted.method,
                        "reference": inserted.reference, "note": inserted.note }),
            )
            .await?;
            funding_progressed(cx, po.id).await?;
            Ok(
                json!({ "funding": funding_view(&inserted), "purchase_order": view(cx, &po).await? }),
            )
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WithdrawFunded {
    po_id: Option<Uuid>,
    external_source: Option<String>,
    external_id: Option<String>,
    event_key: String,
    reason: String,
}

pub async fn withdraw_funded(
    cx: &mut Cx<'_>,
    input: WithdrawFunded,
) -> Result<Value, CommandError> {
    ensure_enabled(cx).await?;
    let event_key = text(Some(input.event_key.clone())).ok_or_else(|| {
        CommandError::Invalid("event_key is required (1 to 120 characters)".into())
    })?;
    let reason = text(Some(input.reason.clone()))
        .ok_or_else(|| CommandError::Invalid("a reason is required".into()))?;
    let po = funding_target(
        "po.withdraw_funded",
        cx,
        input.po_id,
        input.external_source,
        input.external_id,
    )
    .await?;
    let row = po_store::funding_by_key(&mut cx.tx, po.id, &event_key, true)
        .await?
        .ok_or_else(|| CommandError::NotFound("customer funding with that event_key on this PO"))?;
    if row.withdrawn_at.is_some() {
        return Err(CommandError::Conflict(format!(
            "event {event_key} on PO {} is already withdrawn",
            po.po_number
        )));
    }
    let withdrawn =
        po_store::withdraw_funding(&mut cx.tx, row.id, &cx.actor.name, cx.now, &reason).await?;
    cx.emit(
        "po.funding_withdrawn",
        po.id,
        json!({ "funding_id": withdrawn.id, "po_id": po.id, "po_number": po.po_number,
                "event_key": event_key, "reason": reason }),
    )
    .await?;
    let recall_reason = format!(
        "Card room withdrawn: customer funding on PO {} was withdrawn ({reason})",
        po.po_number
    );
    recall_per_bill_cards_for_lost_funding(cx, &po, withdrawn.id, &recall_reason).await?;
    funding_progressed(cx, po.id).await?;
    Ok(json!({ "funding": funding_view(&withdrawn), "purchase_order": view(cx, &po).await? }))
}

pub async fn confirm_paid(cx: &mut Cx<'_>, input: ConfirmPaid) -> Result<Value, CommandError> {
    ensure_enabled(cx).await?;
    po_store::lock_outside_payments(&mut cx.tx, cx.org).await?;
    let decl = po_store::lock_outside_payment(&mut cx.tx, input.declaration_id)
        .await?
        .ok_or(CommandError::NotFound("outside payment declaration"))?;
    if decl.status == "confirmed" {
        return Err(CommandError::Conflict(
            "this declaration is already confirmed".into(),
        ));
    }
    if decl.status == "withdrawn" {
        return Err(CommandError::Conflict(
            "this declaration was withdrawn".into(),
        ));
    }
    if decl.declared_by == cx.actor.name {
        return Err(CommandError::Forbidden(
            "someone other than the person who declared this payment must confirm it".into(),
        ));
    }
    let decl =
        po_store::confirm_outside_payment(&mut cx.tx, decl.id, &cx.actor.name, cx.now).await?;
    let po = must_po(cx, decl.po_id).await?;
    cx.emit(
        "po.paid_outside_confirmed",
        po.id,
        json!({
            "declaration_id": decl.id,
            "po_id": po.id,
            "po_number": po.po_number,
            "amount_cents": decl.amount_cents,
            "confirmed_by": cx.actor.name,
        }),
    )
    .await?;
    // If the paired bill is already Released, mark it paid now.
    settle_po_declarations(cx, po.id, po.vendor_id).await?;
    if input.send_remittance == Some(false) {
        store::suppress_remittance_for_source(
            &mut cx.tx,
            "outside",
            decl.id,
            &cx.actor.name,
            cx.now,
        )
        .await?;
    }
    let decl = po_store::lock_outside_payment(&mut cx.tx, decl.id)
        .await?
        .unwrap_or(decl);
    Ok(json!({
        "declaration": decl,
        "purchase_order": view(cx, &po).await?,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WithdrawPaid {
    declaration_id: Uuid,
    reason: String,
}

pub async fn withdraw_paid(cx: &mut Cx<'_>, input: WithdrawPaid) -> Result<Value, CommandError> {
    ensure_enabled(cx).await?;
    let reason = text(Some(input.reason))
        .ok_or_else(|| CommandError::Invalid("a reason is required".into()))?;
    po_store::lock_outside_payments(&mut cx.tx, cx.org).await?;
    let decl = po_store::lock_outside_payment(&mut cx.tx, input.declaration_id)
        .await?
        .ok_or(CommandError::NotFound("outside payment declaration"))?;
    if decl.status == "withdrawn" {
        return Err(CommandError::Conflict(
            "this declaration is already withdrawn".into(),
        ));
    }
    if decl.bill_id.is_some() {
        return Err(CommandError::Conflict(
            "cannot withdraw a declaration that has already marked a bill paid".into(),
        ));
    }
    let decl =
        po_store::withdraw_outside_payment(&mut cx.tx, decl.id, &cx.actor.name, &reason, cx.now)
            .await?;
    let po = must_po(cx, decl.po_id).await?;
    cx.emit(
        "po.paid_outside_withdrawn",
        po.id,
        json!({
            "declaration_id": decl.id,
            "po_id": po.id,
            "po_number": po.po_number,
            "reason": reason,
        }),
    )
    .await?;
    Ok(json!({
        "declaration": decl,
        "purchase_order": view(cx, &po).await?,
    }))
}

pub(super) async fn is_outside_payment_effective(
    cx: &mut Cx<'_>,
    bill: &store::Bill,
    decl: &po_store::OutsidePayment,
) -> Result<bool, CommandError> {
    let (policies, _) = policies_for_bill(cx, bill).await?;
    Ok(payvy_domain::purchase_orders::outside_payment_effective(
        &decl.status,
        decl.declared_by_source,
        policies.paid_outside,
    ))
}

/// Settles any already-released open bills on `po_id` that have a plain 1-to-1
/// pairing with an effective live declaration.
async fn settle_po_declarations(
    cx: &mut Cx<'_>,
    po_id: Uuid,
    vendor_id: Uuid,
) -> Result<usize, CommandError> {
    let decls = po_store::live_outside_payments_for_po(&mut cx.tx, po_id).await?;
    if decls.is_empty() {
        return Ok(0);
    }
    let bills = po_store::open_bills_on_po(&mut cx.tx, po_id, vendor_id).await?;
    if bills.is_empty() {
        return Ok(0);
    }
    let domain_decls: Vec<payvy_domain::purchase_orders::OutsideDeclaration> = decls
        .iter()
        .map(|d| payvy_domain::purchase_orders::OutsideDeclaration {
            amount_cents: d.amount_cents,
            invoice_number: d.invoice_number.clone(),
        })
        .collect();
    let mut domain_bills = Vec::with_capacity(bills.len());
    for b in &bills {
        domain_bills.push(payvy_domain::purchase_orders::PoBillCandidate {
            amount_cents: super::bills::payable(cx, b.bill_id, b.amount_cents)
                .await?
                .payable_cents,
            invoice_number: b.invoice_number.clone(),
        });
    }
    let pairs = payvy_domain::purchase_orders::plain_outside_matches(&domain_decls, &domain_bills);
    let mut settled = 0;
    for (di, bi) in pairs {
        if super::bills::settle_by_declaration(cx, bills[bi].bill_id, &decls[di], None).await? {
            settled += 1;
        }
    }
    Ok(settled)
}

/// How live outside-payment declarations relate to one bill.
pub(super) enum BillOutsidePayment {
    None,
    Settled {
        po_number: String,
        declaration: po_store::OutsidePayment,
    },
    Paired {
        po_number: String,
        declaration: po_store::OutsidePayment,
        effective: bool,
    },
    Ambiguous {
        po_number: String,
        declarations: Vec<po_store::OutsidePayment>,
    },
}

pub(super) async fn bill_outside_payment(
    cx: &mut Cx<'_>,
    bill: &store::Bill,
) -> Result<BillOutsidePayment, CommandError> {
    if let Some(decl) = match &cx.bill_inputs {
        Some(f) => f.settled.get(&bill.id).cloned(),
        None => po_store::outside_payment_for_bill(&mut cx.tx, bill.id).await?,
    } {
        let po_number = bill_po(cx, decl.po_id)
            .await?
            .map(|p| p.po_number)
            .unwrap_or_default();
        return Ok(BillOutsidePayment::Settled {
            po_number,
            declaration: decl,
        });
    }
    if bill.state != payvy_domain::bills::State::Open {
        return Ok(BillOutsidePayment::None);
    }
    let allocs = bill_allocations(cx, bill.id).await?;
    let mut po_ids: Vec<Uuid> = allocs.iter().map(|a| a.po_id).collect();
    po_ids.sort();
    po_ids.dedup();
    if po_ids.is_empty() {
        return Ok(BillOutsidePayment::None);
    }

    let mut paired: Vec<(String, po_store::OutsidePayment)> = Vec::new();
    let mut ambiguous: Option<(String, Vec<po_store::OutsidePayment>)> = None;

    for po_id in po_ids {
        let decls = match &cx.bill_inputs {
            Some(f) => f.declarations.get(&po_id).cloned().unwrap_or_default(),
            None => po_store::live_outside_payments_for_po(&mut cx.tx, po_id).await?,
        };
        if decls.is_empty() {
            continue;
        }
        let Some(po) = bill_po(cx, po_id).await? else {
            continue;
        };
        if po.vendor_id != bill.vendor_id {
            continue;
        }
        let open_bills = match &cx.bill_inputs {
            Some(f) => f.peers.get(&po_id).cloned().unwrap_or_default(),
            None => po_store::open_bills_on_po(&mut cx.tx, po_id, po.vendor_id).await?,
        };
        let domain_decls: Vec<payvy_domain::purchase_orders::OutsideDeclaration> = decls
            .iter()
            .map(|d| payvy_domain::purchase_orders::OutsideDeclaration {
                amount_cents: d.amount_cents,
                invoice_number: d.invoice_number.clone(),
            })
            .collect();
        let mut domain_bills = Vec::with_capacity(open_bills.len());
        for b in &open_bills {
            domain_bills.push(payvy_domain::purchase_orders::PoBillCandidate {
                amount_cents: super::bills::payable(cx, b.bill_id, b.amount_cents)
                    .await?
                    .payable_cents,
                invoice_number: b.invoice_number.clone(),
            });
        }
        let pairs =
            payvy_domain::purchase_orders::plain_outside_matches(&domain_decls, &domain_bills);
        if let Some((di, _)) = pairs
            .iter()
            .find(|(_, bi)| open_bills[*bi].bill_id == bill.id)
        {
            paired.push((po.po_number, decls[*di].clone()));
        } else {
            // Collect declarations on this PO that did not pair with some other bill.
            let unpaired: Vec<po_store::OutsidePayment> = decls
                .into_iter()
                .enumerate()
                .filter(|(i, _)| !pairs.iter().any(|(di, _)| di == i))
                .map(|(_, d)| d)
                .collect();
            if !unpaired.is_empty() && ambiguous.is_none() {
                ambiguous = Some((po.po_number, unpaired));
            }
        }
    }

    if paired.len() == 1 && ambiguous.is_none() {
        let (po_number, decl) = paired.remove(0);
        let effective = is_outside_payment_effective(cx, bill, &decl).await?;
        return Ok(BillOutsidePayment::Paired {
            po_number,
            declaration: decl,
            effective,
        });
    }
    if paired.len() > 1 {
        let po_number = paired[0].0.clone();
        let declarations = paired.into_iter().map(|(_, d)| d).collect();
        return Ok(BillOutsidePayment::Ambiguous {
            po_number,
            declarations,
        });
    }
    if let Some((po_number, declarations)) = ambiguous {
        return Ok(BillOutsidePayment::Ambiguous {
            po_number,
            declarations,
        });
    }
    Ok(BillOutsidePayment::None)
}

/// Pure helper turning an already-computed `BillOutsidePayment` into the
/// reason string for `workflow::Facts::declared_paid_outside`.
pub(super) fn outside_payment_reason_from(state: &BillOutsidePayment) -> Option<String> {
    match state {
        BillOutsidePayment::Paired {
            po_number,
            declaration,
            effective,
        } => Some(format!(
            "paid outside Payvy per declaration on PO {} ({}, {}); a person releases it",
            po_number,
            payvy_domain::workflow::dollars(declaration.amount_cents),
            if *effective {
                "effective"
            } else {
                "waiting for confirmation"
            }
        )),
        BillOutsidePayment::Ambiguous { po_number, .. } => Some(format!(
            "an unmatched outside-payment declaration on PO {} may concern this bill; a person resolves it",
            po_number
        )),
        BillOutsidePayment::None | BillOutsidePayment::Settled { .. } => None,
    }
}

/// Reason string for `workflow::Facts::declared_paid_outside`, blocking
/// automatic payment whenever a live declaration concerns (or ambiguously
/// may concern) this bill.
pub(super) async fn bill_outside_payment_reason(
    cx: &mut Cx<'_>,
    bill: &store::Bill,
) -> Result<Option<String>, CommandError> {
    let state = bill_outside_payment(cx, bill).await?;
    Ok(outside_payment_reason_from(&state))
}

/// Checked under `lock_outside_payments` in `payments::submit` so a race with
/// `po.declare_paid` cannot send a bank transfer.
pub(super) async fn ensure_no_outside_payment_for_submit(
    cx: &mut Cx<'_>,
    bill: &store::Bill,
    automatic: bool,
) -> Result<(), CommandError> {
    match bill_outside_payment(cx, bill).await? {
        BillOutsidePayment::Paired {
            po_number,
            declaration,
            ..
        } => Err(CommandError::Conflict(format!(
            "a live outside-payment declaration ({}) on PO {} concerns this bill; no bank transfer may be sent",
            declaration.id, po_number
        ))),
        BillOutsidePayment::Ambiguous { po_number, .. } if automatic => {
            Err(CommandError::Conflict(format!(
                "an unmatched outside-payment declaration on PO {} may concern this bill; automatic payment is blocked",
                po_number
            )))
        }
        _ => Ok(()),
    }
}

pub(super) fn outside_payment_plan(
    po_number: &str,
    decl: &po_store::OutsidePayment,
    effective: bool,
) -> Value {
    json!({
        "declaration_id": decl.id,
        "po_id": decl.po_id,
        "po_number": po_number,
        "amount_cents": decl.amount_cents,
        "method": decl.method,
        "paid_on": decl.paid_on,
        "reference": decl.reference,
        "effective": effective,
    })
}

pub(super) fn outside_payment_ambiguous_warning(po_number: &str, count: usize) -> Value {
    json!({
        "po_number": po_number,
        "count": count,
        "message": format!(
            "an unmatched outside-payment declaration on PO {po_number} may concern this bill"
        ),
    })
}

pub(super) fn bill_outside_payment_view_from(
    state: &BillOutsidePayment,
    payments: &[store::PaymentRow],
) -> Value {
    match state {
        BillOutsidePayment::None => Value::Null,
        BillOutsidePayment::Settled {
            po_number,
            declaration,
        } => json!({
            "state": "paid",
            "po_number": po_number,
            "declaration": declaration,
        }),
        BillOutsidePayment::Paired {
            po_number,
            declaration,
            effective,
        } => {
            let live_payment = payments.iter().any(|p| super::payments::is_live(&p.status));
            let state = if live_payment {
                "live_payment_conflict"
            } else if !effective {
                "awaiting_confirmation"
            } else {
                "awaiting_release"
            };
            json!({
                "state": state,
                "po_number": po_number,
                "effective": effective,
                "declaration": declaration,
                "message": if live_payment {
                    Some("a bank payment is already in flight or sent for this bill; it was not marked paid by the declaration")
                } else {
                    None
                },
            })
        }
        BillOutsidePayment::Ambiguous {
            po_number,
            declarations,
        } => json!({
            "state": "ambiguous",
            "po_number": po_number,
            "declarations": declarations,
        }),
    }
}

pub(super) fn bill_outside_payment_summary_from(
    state: &BillOutsidePayment,
    live_payment: bool,
) -> Value {
    match state {
        BillOutsidePayment::None => Value::Null,
        BillOutsidePayment::Settled {
            po_number,
            declaration,
        } => json!({
            "state": "paid",
            "po_number": po_number,
            "declaration_id": declaration.id,
            "amount_cents": declaration.amount_cents,
            "method": declaration.method,
            "paid_on": declaration.paid_on,
        }),
        BillOutsidePayment::Paired {
            po_number,
            declaration,
            effective,
        } => {
            let state = if live_payment {
                "live_payment_conflict"
            } else if !effective {
                "awaiting_confirmation"
            } else {
                "awaiting_release"
            };
            json!({
                "state": state,
                "po_number": po_number,
                "declaration_id": declaration.id,
                "amount_cents": declaration.amount_cents,
                "method": declaration.method,
                "paid_on": declaration.paid_on,
                "effective": effective,
            })
        }
        BillOutsidePayment::Ambiguous {
            po_number,
            declarations,
        } => json!({
            "state": "ambiguous",
            "po_number": po_number,
            "count": declarations.len(),
        }),
    }
}

// ── Phase 1: hint backfill, match retry/diagnosis, and person tagging ────────

async fn bill_stored_extraction(
    cx: &mut Cx<'_>,
    bill_id: Uuid,
) -> Result<(Option<Uuid>, Option<store::Extraction>, bool), CommandError> {
    if let Some(rev) = store::bill_invoice_review(&mut cx.tx, bill_id).await?
        && let Some(eid) = rev.extraction_id
        && let Some(ex) = store::get_extraction(&mut cx.tx, eid).await?
    {
        return Ok((Some(rev.document_id), Some(ex), true));
    }
    let docs = store::bill_documents(&mut cx.tx, bill_id).await?;
    let Some(doc) = docs.first() else {
        return Ok((None, None, false));
    };
    let ex = store::document_extractions(&mut cx.tx, doc.id)
        .await?
        .into_iter()
        .find(|e| e.draft.is_some() || e.answer.is_some());
    Ok((Some(doc.id), ex, false))
}

/// Copies missing `po_reference` or `service_address` onto the bill from its
/// stored reading without ever overwriting a hint the bill already carries.
/// Uses `extract::bill_reading`, which requires an invoice-review link, a
/// matching invoice number + total, or (when no invoice number was printed) a
/// matching total on a single-invoice document filed with this bill alone.
async fn fill_hints_from_reading(
    cx: &mut Cx<'_>,
    mut bill: store::Bill,
) -> Result<store::Bill, CommandError> {
    if bill.po_reference.is_some() && bill.service_address.is_some() {
        return Ok(bill);
    }
    let Some((_, ex)) = super::extract::bill_reading(cx, &bill).await? else {
        return Ok(bill);
    };
    let read_str = |key: &str| {
        ex.draft
            .as_ref()
            .and_then(|d| d[key].as_str())
            .or_else(|| ex.answer.as_ref().and_then(|a| a[key].as_str()))
            .map(str::to_owned)
    };
    let fill_po = if bill.po_reference.is_none() {
        text(read_str("po_number"))
    } else {
        None
    };
    let fill_addr = if bill.service_address.is_none() {
        text(read_str("service_address"))
    } else {
        None
    };
    if fill_po.is_none() && fill_addr.is_none() {
        return Ok(bill);
    }
    store::fill_bill_po_hints(
        &mut cx.tx,
        bill.id,
        fill_po.as_deref(),
        fill_addr.as_deref(),
    )
    .await?;
    let mut fields = Vec::new();
    if let Some(ref v) = fill_po {
        fields.push("po_reference");
        bill.po_reference = Some(v.clone());
    }
    if let Some(ref v) = fill_addr {
        fields.push("service_address");
        bill.service_address = Some(v.clone());
    }
    cx.emit(
        "bill.po_hints_filled",
        bill.id,
        json!({
            "bill_id": bill.id,
            "fields": fields,
            "source": "stored_reading",
            "po_reference": fill_po,
            "service_address": fill_addr,
        }),
    )
    .await?;
    Ok(bill)
}

async fn diagnose_bill(
    cx: &mut Cx<'_>,
    bill: &store::Bill,
) -> Result<payvy_domain::purchase_orders::SiteMatchDiagnosis, CommandError> {
    use payvy_domain::purchase_orders::{DiagnosedPo, DiagnosedSite, SiteMatchDiagnosis};
    let on = enabled(cx).await?;
    if !on {
        return Ok(SiteMatchDiagnosis {
            site: None,
            diagnosis: payvy_domain::purchase_orders::diagnose_auto_match(
                false,
                bill.amount_cents,
                bill.po_reference.as_deref(),
                bill.service_address.as_deref(),
                bill.invoice_date,
                payvy_domain::purchase_orders::PeriodRule::InvoiceDate,
                &[],
            ),
        });
    }
    let active: Vec<_> = po_store::list_pos(&mut cx.tx, Some(bill.vendor_id))
        .await?
        .into_iter()
        .filter(|p| p.status == "active" && p.revision.is_some() && p.currency == bill.currency)
        .collect();
    let mut unbilled = Vec::with_capacity(active.len());
    for po in &active {
        let a = po_store::amounts(&mut cx.tx, po).await?;
        unbilled.push((a.authorized_cents - a.committed_cents()).max(0));
    }
    let site_refs = site_references(cx, bill.vendor_id).await?;
    let candidates: Vec<_> = active
        .iter()
        .zip(&unbilled)
        .map(|(po, &left)| payvy_domain::purchase_orders::AutoCandidate {
            po_number: &po.po_number,
            vendor_reference: po.vendor_reference.as_deref(),
            site_reference: po
                .site_id
                .and_then(|id| site_refs.get(&id))
                .map(String::as_str),
            service_address: po.service_address.as_deref(),
            unbilled_cents: left,
            in_period: !payvy_domain::purchase_orders::outside_period(
                po.period_start,
                po.period_end,
                bill.invoice_date,
            ),
            period_start: po.period_start,
            period_end: po.period_end,
        })
        .collect();
    let (bill_policies, _) = policies_for_bill(cx, bill).await?;
    let cover_cents = super::bills::payable(cx, bill.id, bill.amount_cents)
        .await?
        .payable_cents;
    let sites = store::sites::list(&mut cx.tx, bill.vendor_id).await?;
    // Diagnosis can explain either piece of evidence, even when the other
    // one fails. Conflicting evidence cannot name a single site.
    let address = super::sites::plain_site(&sites, bill.service_address.as_deref(), None);
    let reference = super::sites::plain_site(&sites, None, bill.po_reference.as_deref());
    let site = match (address, reference) {
        (Some(a), Some(r)) if a.id != r.id => None,
        (a, r) => a.or(r),
    }
    .map(|s| DiagnosedSite {
        id: s.id,
        name: s.name.clone(),
        pos: active
            .iter()
            .filter(|p| p.site_id == Some(s.id))
            .map(|p| DiagnosedPo {
                id: p.id,
                po_number: p.po_number.clone(),
            })
            .collect(),
    });
    Ok(SiteMatchDiagnosis {
        site,
        diagnosis: payvy_domain::purchase_orders::diagnose_auto_match(
            true,
            cover_cents,
            bill.po_reference.as_deref(),
            bill.service_address.as_deref(),
            bill.invoice_date,
            bill_policies.period_rule,
            &candidates,
        ),
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MatchRetry {
    bill_id: Uuid,
}

pub async fn match_retry(cx: &mut Cx<'_>, input: MatchRetry) -> Result<Value, CommandError> {
    let bill = store::get_bill(&mut cx.tx, input.bill_id)
        .await?
        .ok_or(CommandError::NotFound("bill"))?;
    if bill.state != payvy_domain::bills::State::Open || bill.released_at.is_some() {
        return Err(CommandError::Conflict(format!(
            "bill is {}; only open, unreleased bills can be matched",
            if bill.released_at.is_some() {
                "released"
            } else {
                bill.state.as_str()
            }
        )));
    }
    if !po_store::allocations_for_bill(&mut cx.tx, bill.id)
        .await?
        .is_empty()
    {
        return Err(CommandError::Conflict(
            "bill already has purchase order allocations".into(),
        ));
    }
    if !enabled(cx).await? {
        let diag = diagnose_bill(cx, &bill).await?;
        return Ok(json!({ "bill_id": bill.id, "matched": null, "diagnosis": diag }));
    }
    if let Some(matched) = place_bill(cx, bill.id, true).await? {
        let diag = payvy_domain::purchase_orders::MatchDiagnosis::Matched {
            po_number: matched["po_number"].as_str().unwrap_or_default().to_owned(),
            rule: matched["rule"].as_str().unwrap_or_default().to_owned(),
        };
        return Ok(json!({ "bill_id": bill.id, "matched": matched, "diagnosis": diag }));
    }
    let fresh = store::get_bill(&mut cx.tx, bill.id)
        .await?
        .ok_or(CommandError::NotFound("bill"))?;
    let diag = diagnose_bill(cx, &fresh).await?;
    Ok(json!({ "bill_id": fresh.id, "matched": null, "diagnosis": diag }))
}

#[derive(Default)]
struct EvidenceTags {
    examples: Vec<po_store::VendorFieldExample>,
    outcomes: Vec<Value>,
    first_error: Option<CommandError>,
}

impl EvidenceTags {
    fn refuse(&mut self, field: &str, reason: &str, error: CommandError) {
        self.outcomes
            .push(json!({"field":field,"status":"refused","reason":reason}));
        self.first_error.get_or_insert(error);
    }
}

async fn save_evidence_tags(
    cx: &mut Cx<'_>,
    bill: &store::Bill,
    allocated_pos: &[po_store::PurchaseOrder],
    evidence: &[EvidenceIn],
) -> Result<EvidenceTags, CommandError> {
    let mut tags = EvidenceTags::default();
    if evidence.is_empty() {
        return Ok(tags);
    }
    if cx.actor.kind != store::ActorKind::Person {
        return Err(CommandError::PersonOnly("po.match_tag"));
    }
    let (doc_id, ex, _) = bill_stored_extraction(cx, bill.id).await?;
    let source_pages: Vec<payvy_domain::invoice_evidence::SourcePage> = ex
        .as_ref()
        .and_then(|e| e.analysis.as_ref())
        .and_then(|a| serde_json::from_value(a["source_pages"].clone()).ok())
        .unwrap_or_default();

    let mut sites = store::sites::list(&mut cx.tx, bill.vendor_id).await?;

    let mut fill_po: Option<String> = None;
    let mut fill_addr: Option<String> = None;
    let mut learned_site = false;

    for item in evidence {
        let field = item.field.as_str();
        if !matches!(
            field,
            "po_reference" | "service_address" | "vendor_reference"
        ) {
            return Err(CommandError::Invalid(
                "field must be po_reference, service_address, or vendor_reference".into(),
            ));
        }
        let quote = text(Some(item.quote.clone()))
            .ok_or_else(|| CommandError::Invalid("quote cannot be empty".into()))?;
        if let Some(p) = item.page
            && p == 0
        {
            return Err(CommandError::Invalid("page must be >= 1".into()));
        }

        let normalized_value = evidence_key(field, &quote);
        let mut best = EvidenceFit::Differs;
        let mut matched = None;
        for po in allocated_pos {
            let site = sites
                .iter()
                .find(|s| Some(s.id) == po.site_id && s.retired_at.is_none());
            let fit = OrderIdentifiers::new(po, site).evidence(field, &normalized_value);
            if fit > best {
                best = fit;
                matched = Some(po);
            }
            if fit == EvidenceFit::Matches {
                break;
            }
        }
        let Some(matched_po) = matched else {
            let available: Vec<_> = allocated_pos
                .iter()
                .map(|po| {
                    if field == "service_address" {
                        format!(
                            "{}: {}",
                            po.po_number,
                            po.service_address.as_deref().unwrap_or("(no address)")
                        )
                    } else {
                        let site = sites
                            .iter()
                            .find(|s| Some(s.id) == po.site_id && s.retired_at.is_none());
                        std::iter::once(po.po_number.as_str())
                            .chain(po.vendor_reference.as_deref())
                            .chain(site.and_then(|s| s.vendor_reference.as_deref()))
                            .collect::<Vec<_>>()
                            .join(" / ")
                    }
                })
                .collect();
            tags.refuse(field, "differs", CommandError::Invalid(format!(
                "{field} {quote:?} does not match the allocated purchase order (allocated PO has: {})",
                available.join(", ")
            )));
            continue;
        };
        if po_store::has_live_vendor_field_example_on_bill(
            &mut cx.tx,
            bill.id,
            field,
            &normalized_value,
        )
        .await?
        {
            let error = CommandError::Conflict(format!(
                "a live {field} example with value {normalized_value:?} already exists on this bill"
            ));
            tags.refuse(field, "already_saved", error);
            continue;
        }
        let grounded =
            payvy_domain::invoice_evidence::quote_located(&quote, item.page, &source_pages);
        if best == EvidenceFit::Teaches {
            if !grounded {
                tags.refuse(field, "not_in_document", CommandError::ReferenceNotPrinted);
                continue;
            }
            let site = sites
                .iter_mut()
                .find(|s| Some(s.id) == matched_po.site_id)
                .expect("teaching requires a live site");
            super::sites::learn_reference(cx, site.id, &quote, bill.id).await?;
            site.vendor_reference = Some(quote.clone());
            site.reference_key = Some(normalized_value.clone());
            learned_site = true;
        }
        let example = po_store::insert_vendor_field_example(
            &mut cx.tx,
            cx.org,
            &po_store::NewVendorFieldExample {
                vendor_id: bill.vendor_id,
                bill_id: bill.id,
                document_id: doc_id,
                po_id: Some(matched_po.id),
                field,
                quote: &quote,
                value: &normalized_value,
                page: item.page.map(|p| p as i32),
                grounded,
                source: "person_tag",
                created_by: &cx.actor.name,
                created_at: cx.now,
            },
        )
        .await?;
        cx.emit(
            "vendor.field_example_added",
            bill.vendor_id,
            json!({
                "example_id": example.id,
                "vendor_id": bill.vendor_id,
                "bill_id": bill.id,
                "po_id": matched_po.id,
                "field": field,
                "quote": quote,
                "value": normalized_value,
                "grounded": grounded,
                "source": "person_tag",
            }),
        )
        .await?;
        if field == "po_reference" && bill.po_reference.is_none() && fill_po.is_none() {
            fill_po = Some(quote);
        } else if field == "service_address"
            && bill.service_address.is_none()
            && fill_addr.is_none()
        {
            fill_addr = Some(quote);
        }
        tags.examples.push(example);
        tags.outcomes.push(json!({"field":field,"status":"saved"}));
    }

    if fill_po.is_some() || fill_addr.is_some() {
        store::fill_bill_po_hints(
            &mut cx.tx,
            bill.id,
            fill_po.as_deref(),
            fill_addr.as_deref(),
        )
        .await?;
        let mut fields = Vec::new();
        if fill_po.is_some() {
            fields.push("po_reference");
        }
        if fill_addr.is_some() {
            fields.push("service_address");
        }
        cx.emit(
            "bill.po_hints_filled",
            bill.id,
            json!({
                "bill_id": bill.id,
                "fields": fields,
                "source": "person_tag",
                "po_reference": fill_po,
                "service_address": fill_addr,
            }),
        )
        .await?;
    }
    if learned_site {
        // The site's new reference is an identifier now: the vendor's other
        // waiting bills get another try, by the same plain rule.
        Box::pin(auto_match_vendor(cx, bill.vendor_id)).await?;
    }
    Ok(tags)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MatchTag {
    bill_id: Uuid,
    po_id: Option<Uuid>,
    evidence: Vec<EvidenceIn>,
}

pub async fn match_tag(cx: &mut Cx<'_>, input: MatchTag) -> Result<Value, CommandError> {
    ensure_enabled(cx).await?;
    if input.evidence.is_empty() {
        return Err(CommandError::Invalid("evidence must not be empty".into()));
    }
    po_store::lock_outside_payments(&mut cx.tx, cx.org).await?;
    let bill = store::get_bill(&mut cx.tx, input.bill_id)
        .await?
        .ok_or(CommandError::NotFound("bill"))?;
    let allocs = po_store::allocations_for_bill(&mut cx.tx, bill.id).await?;
    if allocs.is_empty() {
        return Err(CommandError::Conflict(
            "bill has no purchase order allocations to tag against".into(),
        ));
    }
    let mut po_ids: Vec<Uuid> = allocs.iter().map(|a| a.po_id).collect();
    if let Some(id) = input.po_id {
        if !po_ids.contains(&id) {
            return Err(CommandError::Conflict(
                "This bill has no allocation on the selected purchase order".into(),
            ));
        }
        po_ids = vec![id];
    }
    po_ids.sort();
    po_ids.dedup();
    let mut pos = Vec::with_capacity(po_ids.len());
    for id in po_ids {
        if let Some(po) = po_store::get_po(&mut cx.tx, id).await? {
            pos.push(po);
        }
    }
    let tags = save_evidence_tags(cx, &bill, &pos, &input.evidence).await?;
    if tags.examples.is_empty()
        && let Some(error) = tags.first_error
    {
        return Err(error);
    }
    Ok(json!({ "bill_id": bill.id, "examples": tags.examples, "outcomes":tags.outcomes }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExampleRetire {
    example_id: Uuid,
    reason: String,
}

pub async fn example_retire(cx: &mut Cx<'_>, input: ExampleRetire) -> Result<Value, CommandError> {
    ensure_enabled(cx).await?;
    let reason = text(Some(input.reason))
        .ok_or_else(|| CommandError::Invalid("a reason is required".into()))?;
    let ex = po_store::get_vendor_field_example(&mut cx.tx, input.example_id)
        .await?
        .ok_or(CommandError::NotFound("vendor field example"))?;
    if ex.retired_at.is_some() {
        return Err(CommandError::Conflict(
            "this example is already retired".into(),
        ));
    }
    let retired =
        po_store::retire_vendor_field_example(&mut cx.tx, ex.id, &cx.actor.name, &reason, cx.now)
            .await?;
    cx.emit(
        "vendor.field_example_retired",
        retired.vendor_id,
        json!({
            "example_id": retired.id,
            "vendor_id": retired.vendor_id,
            "reason": reason,
        }),
    )
    .await?;
    Ok(json!({ "example": retired }))
}

// ── Phase 2: model-located PO hints and suggestions ──────────────────────────

use payvy_domain::purchase_orders::MAX_SUGGEST_ATTEMPTS;
const MAX_PROMPT_EXAMPLES: usize = 5;

async fn reader_unavailable_note(cx: &mut Cx<'_>) -> Result<Option<String>, CommandError> {
    if let Err(CommandError::NotEntitled(_)) = cx.require(crate::entitlements::Need::Reader).await {
        return Ok(Some(
            "This company's plan does not include the built-in reader, so automatic PO matching runs in plain mode only.".into(),
        ));
    }
    if let Err(CommandError::NotConfigured(_)) = cx.reader().await {
        return Ok(Some(
            "No extraction model is configured, so automatic PO matching runs in plain mode only."
                .into(),
        ));
    }
    Ok(None)
}

async fn suggestion_view(
    cx: &mut Cx<'_>,
    s: &po_store::PoMatchSuggestion,
) -> Result<Value, CommandError> {
    let po_number = match s.po_id {
        Some(id) => po_store::get_po(&mut cx.tx, id).await?.map(|p| p.po_number),
        None => None,
    };
    let chosen_po_number = match s.chosen_po_id {
        Some(id) => po_store::get_po(&mut cx.tx, id).await?.map(|p| p.po_number),
        None => None,
    };
    let mut v = json!(s);
    v["po_number"] = json!(po_number);
    v["chosen_po_number"] = json!(chosen_po_number);
    Ok(v)
}

fn candidate_fingerprint(pos: &[po_store::PurchaseOrder]) -> String {
    use sha2::{Digest, Sha256};
    let mut entries: Vec<String> = pos
        .iter()
        .map(|p| {
            format!(
                "{}|{}|{}|{}|{}|{}|{}",
                p.id,
                p.po_number,
                p.vendor_reference.as_deref().unwrap_or(""),
                p.service_address.as_deref().unwrap_or(""),
                p.period_start.map(|d| d.to_string()).unwrap_or_default(),
                p.period_end.map(|d| d.to_string()).unwrap_or_default(),
                p.revision
                    .as_ref()
                    .map(|r| r.id.to_string())
                    .unwrap_or_default(),
            )
        })
        .collect();
    entries.sort();
    let mut hasher = Sha256::new();
    for e in &entries {
        hasher.update(e.as_bytes());
        hasher.update(b"\n");
    }
    hex::encode(hasher.finalize())
}

fn build_locate_context(
    pages: Option<&[u32]>,
    candidates: &[po_store::PurchaseOrder],
    examples: &[po_store::VendorFieldExample],
) -> String {
    let mut out = String::new();
    if let Some(p) = pages {
        let list: Vec<String> = p.iter().map(u32::to_string).collect();
        let word = if p.len() == 1 { "page" } else { "pages" };
        out.push_str(&format!(
            "Inspect only {word} {} of this file. Give page numbers as 1-based pages of the whole file.\n\n",
            list.join(", ")
        ));
    }
    out.push_str("Candidate purchase orders for this vendor (identifiers and periods only; do not choose one, only locate verbatim matching text if printed on the invoice):\n");
    for po in candidates {
        let mut parts = vec![format!("PO {}", po.po_number)];
        if let Some(vr) = &po.vendor_reference {
            parts.push(format!("vendor reference: {vr}"));
        }
        if let Some(addr) = &po.service_address {
            parts.push(format!("service address: {addr}"));
        }
        if po.period_start.is_some() || po.period_end.is_some() {
            parts.push(format!(
                "period: {} to {}",
                po.period_start
                    .map(|d| d.to_string())
                    .unwrap_or_else(|| "open".into()),
                po.period_end
                    .map(|d| d.to_string())
                    .unwrap_or_else(|| "open".into()),
            ));
        }
        out.push_str("- ");
        out.push_str(&parts.join("; "));
        out.push('\n');
    }
    if !examples.is_empty() {
        out.push_str(
            "\nIllustrations of where this vendor prints these fields on earlier invoices:\n",
        );
        for ex in examples {
            let page_str = ex.page.map(|p| format!(" (page {p})")).unwrap_or_default();
            out.push_str(&format!("- {}: \"{}\"{page_str}\n", ex.field, ex.quote));
        }
    }
    out
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MatchSuggest {
    bill_id: Uuid,
}

pub async fn match_suggest(cx: &mut Cx<'_>, input: MatchSuggest) -> Result<Value, CommandError> {
    let bill = store::get_bill(&mut cx.tx, input.bill_id)
        .await?
        .ok_or(CommandError::NotFound("bill"))?;
    if bill.state != payvy_domain::bills::State::Open || bill.released_at.is_some() {
        return Err(CommandError::Conflict(format!(
            "bill is {}; only open, unreleased bills can be matched",
            if bill.released_at.is_some() {
                "released"
            } else {
                bill.state.as_str()
            }
        )));
    }
    if !po_store::allocations_for_bill(&mut cx.tx, bill.id)
        .await?
        .is_empty()
    {
        return Err(CommandError::Conflict(
            "bill already has purchase order allocations".into(),
        ));
    }
    if !enabled(cx).await? {
        let diag = diagnose_bill(cx, &bill).await?;
        return Ok(json!({
            "bill_id": bill.id,
            "matched": null,
            "suggestion": null,
            "diagnosis": diag,
            "skipped_reason": "purchase_orders_off",
        }));
    }

    // Always run Phase 1's deterministic retry first.
    if let Some(matched) = place_bill(cx, bill.id, true).await? {
        let diag = payvy_domain::purchase_orders::MatchDiagnosis::Matched {
            po_number: matched["po_number"].as_str().unwrap_or_default().to_owned(),
            rule: matched["rule"].as_str().unwrap_or_default().to_owned(),
        };
        return Ok(json!({
            "bill_id": bill.id,
            "matched": matched,
            "suggestion": null,
            "diagnosis": diag,
        }));
    }

    let bill = store::get_bill(&mut cx.tx, bill.id)
        .await?
        .ok_or(CommandError::NotFound("bill"))?;
    let (policies, _) = policies_for_bill(cx, &bill).await?;
    let diag = diagnose_bill(cx, &bill).await?;

    if policies.matching == PoMatching::Plain {
        return Ok(json!({
            "bill_id": bill.id,
            "matched": null,
            "suggestion": null,
            "diagnosis": diag,
            "skipped_reason": "policy_plain",
        }));
    }

    // Where the plan excludes the reader or no model is configured, behave as
    // plain and explain why — never an error.
    if let Err(CommandError::NotEntitled(_)) = cx.require(crate::entitlements::Need::Reader).await {
        return Ok(json!({
            "bill_id": bill.id,
            "matched": null,
            "suggestion": null,
            "diagnosis": diag,
            "matching_note": "This company's plan does not include the built-in reader, so automatic PO matching runs in plain mode only.",
            "skipped_reason": "reader_not_entitled",
        }));
    }
    let extractor = match cx.reader().await {
        Ok(e) => e,
        Err(CommandError::NotConfigured(_)) => {
            return Ok(json!({
                "bill_id": bill.id,
                "matched": null,
                "suggestion": null,
                "diagnosis": diag,
                "matching_note": "No extraction model is configured, so automatic PO matching runs in plain mode only.",
                "skipped_reason": "no_model_configured",
            }));
        }
        Err(e) => return Err(e),
    };

    let active_pos: Vec<po_store::PurchaseOrder> =
        po_store::list_pos(&mut cx.tx, Some(bill.vendor_id))
            .await?
            .into_iter()
            .filter(|p| p.status == "active" && p.revision.is_some())
            .collect();
    if active_pos.is_empty() {
        return Ok(json!({
            "bill_id": bill.id,
            "matched": null,
            "suggestion": null,
            "diagnosis": diag,
            "skipped_reason": "no_active_po",
        }));
    }

    let fingerprint = candidate_fingerprint(&active_pos);
    let prior = po_store::list_po_match_suggestions_for_bill(&mut cx.tx, bill.id).await?;
    let open_existing = match prior.iter().find(|s| s.status == "open") {
        Some(s) => Some(suggestion_view(cx, s).await?),
        None => None,
    };
    if prior.len() >= MAX_SUGGEST_ATTEMPTS {
        return Ok(json!({
            "bill_id": bill.id,
            "matched": null,
            "suggestion": open_existing,
            "diagnosis": diag,
            "skipped_reason": "attempt_limit_reached",
        }));
    }
    if prior.iter().any(|s| s.candidate_fingerprint == fingerprint) {
        return Ok(json!({
            "bill_id": bill.id,
            "matched": null,
            "suggestion": open_existing,
            "diagnosis": diag,
            "skipped_reason": "already_attempted_for_candidates",
        }));
    }

    let documents = store::bill_documents(&mut cx.tx, bill.id).await?;
    let Some(doc) = documents.first().cloned() else {
        return Ok(json!({
            "bill_id": bill.id,
            "matched": null,
            "suggestion": open_existing,
            "diagnosis": diag,
            "skipped_reason": "no_document",
        }));
    };
    let Ok(storage) = cx.storage() else {
        return Ok(json!({
            "bill_id": bill.id,
            "matched": null,
            "suggestion": open_existing,
            "diagnosis": diag,
            "skipped_reason": "no_storage",
        }));
    };

    let arrangement = super::documents::current_arrangement(cx, doc.id).await?;
    let originals =
        super::reading_files::ReadingFiles::capture(cx, &doc, arrangement.as_ref()).await?;
    let (doc_pages, hint) = super::documents::pages_to_read(cx, &doc).await?;
    let stored_reading = super::extract::bill_reading(cx, &bill).await?;
    let reading_id = stored_reading.as_ref().map(|(_, ex)| ex.id);
    let stored_source_pages: Vec<payvy_domain::invoice_evidence::SourcePage> = stored_reading
        .as_ref()
        .and_then(|(_, ex)| ex.analysis.as_ref())
        .and_then(|a| serde_json::from_value(a["source_pages"].clone()).ok())
        .unwrap_or_default();

    let grounded_examples: Vec<po_store::VendorFieldExample> =
        po_store::list_live_vendor_field_examples(&mut cx.tx, bill.vendor_id)
            .await?
            .into_iter()
            .filter(|e| e.grounded)
            .take(MAX_PROMPT_EXAMPLES)
            .collect();

    let provider = extractor.label();
    if cx.preview {
        return Ok(json!({
            "would_suggest": bill.id,
            "provider": provider,
            "model": extractor.model(),
            "candidate_count": active_pos.len(),
            "diagnosis": diag,
        }));
    }

    let context = match originals.manifest() {
        Some(manifest) => format!(
            "{manifest}\n\n{}",
            build_locate_context(None, &active_pos, &grounded_examples)
        ),
        None => build_locate_context(hint.as_deref(), &active_pos, &grounded_examples),
    };
    let actor_kind = cx.actor.kind;

    // Release DB locks before external storage/OCR/model HTTP calls.
    let next = cx.store.begin(cx.org).await?;
    let prev = std::mem::replace(&mut cx.tx, next);
    prev.commit().await.map_err(anyhow::Error::from)?;

    let mut source_pages = stored_source_pages;
    let locate_res: Result<payvy_extract::LocateOutput, String> = async {
        let files = originals.fetch(storage).await?;
        if source_pages.is_empty() {
            let pages = hint.as_deref().unwrap_or(&doc_pages);
            source_pages = originals
                .source_text(&files, if pages.is_empty() { &[1] } else { pages })
                .await;
        }
        let attempt_id = {
            let mut utx = cx
                .store
                .begin(cx.org)
                .await
                .map_err(|e| format!("couldn't record usage attempt: {e:#}"))?;
            let id = store::start_ai_usage_attempt(
                &mut utx,
                cx.org,
                &store::NewAiUsageAttempt {
                    document_id: doc.id,
                    actor_kind,
                    actor_name: &cx.actor.name,
                    provider: &provider,
                    requested_model: extractor.model(),
                    started_at: (cx.clock)(),
                },
            )
            .await
            .map_err(|e| format!("couldn't record usage attempt: {e:#}"))?;
            utx.commit()
                .await
                .map_err(|e| format!("couldn't record usage attempt: {e:#}"))?;
            id
        };

        let attempt = extractor.locate_files_tracked(&files, &context).await;

        let err_msg = attempt.outcome.fixed_error_message();
        let priced_model = attempt
            .telemetry
            .actual_model
            .as_deref()
            .unwrap_or_else(|| extractor.model());
        let priced =
            payvy_domain::ai_usage::compute_cost_microcents(priced_model, &attempt.telemetry.usage);
        let (pricing_version, cost_microcents) = match priced {
            Some((v, c)) => (Some(v), Some(c)),
            None => (None, None),
        };
        if let Ok(mut utx) = cx.store.begin(cx.org).await {
            if let Err(e) = store::complete_ai_usage_attempt(
                &mut utx,
                attempt_id,
                &store::CompleteAiUsageAttempt {
                    outcome: attempt.outcome.as_str(),
                    actual_model: attempt.telemetry.actual_model.as_deref(),
                    provider_request_id: attempt.telemetry.provider_request_id.as_deref(),
                    error: err_msg,
                    usage: attempt.telemetry.usage,
                    pricing_version,
                    cost_microcents,
                    completed_at: (cx.clock)(),
                },
            )
            .await
            {
                tracing::warn!(attempt = %attempt_id, "couldn't complete usage attempt: {e:#}");
            } else if let Err(e) = utx.commit().await {
                tracing::warn!(attempt = %attempt_id, "couldn't commit usage attempt: {e:#}");
            }
        }
        attempt.result.map_err(|e| e.to_string())
    }
    .await;

    // Reacquire bill and verify state hasn't changed while calling the model.
    let bill = store::get_bill(&mut cx.tx, bill.id)
        .await?
        .ok_or(CommandError::NotFound("bill"))?;
    if bill.state != payvy_domain::bills::State::Open
        || bill.released_at.is_some()
        || !po_store::allocations_for_bill(&mut cx.tx, bill.id)
            .await?
            .is_empty()
    {
        return Ok(json!({
            "bill_id": bill.id,
            "matched": null,
            "suggestion": null,
            "skipped_reason": "bill_changed_during_call",
        }));
    }

    let out = match locate_res {
        Err(error) => {
            let ev = json!({ "locations": [], "discarded_ungrounded": 0 });
            let row = po_store::insert_po_match_suggestion(
                &mut cx.tx,
                cx.org,
                &po_store::NewPoMatchSuggestion {
                    bill_id: bill.id,
                    po_id: None,
                    verified: false,
                    evidence: &ev,
                    reason: Some("model_call_failed"),
                    status: "superseded",
                    decided_by: None,
                    decided_at: None,
                    candidate_fingerprint: &fingerprint,
                    provider: Some(&provider),
                    model: Some(extractor.model()),
                    reading_id,
                    error: Some(&error),
                    created_by: &cx.actor.name,
                    created_at: cx.now,
                },
            )
            .await?;
            cx.emit(
                "po.match_suggested",
                bill.id,
                json!({
                    "bill_id": bill.id,
                    "suggestion_id": row.id,
                    "po_id": null,
                    "verified": false,
                    "status": row.status,
                    "error": error,
                }),
            )
            .await?;
            let view = suggestion_view(cx, &row).await?;
            let diag = diagnose_bill(cx, &bill).await?;
            return Ok(json!({
                "bill_id": bill.id,
                "matched": null,
                "suggestion": view,
                "diagnosis": diag,
            }));
        }
        Ok(out) => out,
    };

    // Lock active POs and evaluate the model's quotes with the pure domain checker.
    let ids: Vec<Uuid> = po_store::list_pos(&mut cx.tx, Some(bill.vendor_id))
        .await?
        .into_iter()
        .filter(|p| p.status == "active" && p.revision.is_some())
        .map(|p| p.id)
        .collect();
    let locked: Vec<po_store::PurchaseOrder> = if ids.is_empty() {
        Vec::new()
    } else {
        po_store::lock_pos(&mut cx.tx, &ids)
            .await?
            .into_iter()
            .filter(|p| {
                p.status == "active"
                    && p.vendor_id == bill.vendor_id
                    && p.revision.is_some()
                    && p.currency == bill.currency
            })
            .collect()
    };
    let mut unbilled = Vec::with_capacity(locked.len());
    for po in &locked {
        let a = po_store::amounts(&mut cx.tx, po).await?;
        unbilled.push((a.authorized_cents - a.committed_cents()).max(0));
    }
    let site_refs = site_references(cx, bill.vendor_id).await?;
    let candidates: Vec<_> = locked
        .iter()
        .zip(&unbilled)
        .map(|(po, &left)| payvy_domain::purchase_orders::AutoCandidate {
            po_number: &po.po_number,
            vendor_reference: po.vendor_reference.as_deref(),
            site_reference: po
                .site_id
                .and_then(|id| site_refs.get(&id))
                .map(String::as_str),
            service_address: po.service_address.as_deref(),
            unbilled_cents: left,
            in_period: !payvy_domain::purchase_orders::outside_period(
                po.period_start,
                po.period_end,
                bill.invoice_date,
            ),
            period_start: po.period_start,
            period_end: po.period_end,
        })
        .collect();

    let cover_cents = super::bills::payable(cx, bill.id, bill.amount_cents)
        .await?
        .payable_cents;
    let checked = payvy_domain::purchase_orders::check_located_hints(
        cover_cents,
        bill.po_reference.as_deref(),
        bill.service_address.as_deref(),
        bill.invoice_date,
        policies.period_rule,
        &out.response.locations,
        &candidates,
        &source_pages,
    );
    let po_id = checked.candidate_index.map(|i| locked[i].id);
    let evidence_json = json!({
        "locations": checked.checked,
        "discarded_ungrounded": checked.discarded_ungrounded,
    });

    // Under `auto`, a verified location reserves immediately as `workflow`
    // with rule `model_located` and the justifying quote in the event.
    if checked.verified
        && policies.matching == PoMatching::Auto
        && let Some(idx) = checked.candidate_index
    {
        let po = &locked[idx];
        let rev = po
            .revision
            .as_ref()
            .expect("filtered to POs with a revision");
        let verified_quotes: Vec<&payvy_domain::purchase_orders::CheckedLocation> = checked
            .checked
            .iter()
            .filter(|c| c.status == "verified" && c.matched_po_index == Some(idx))
            .collect();
        let primary_quote = verified_quotes.first().map(|c| c.quote.clone());

        // Fill NULL bill hints from verified quotes.
        let mut fill_po = None;
        let mut fill_addr = None;
        for q in &verified_quotes {
            if matches!(q.field.as_str(), "po_reference" | "vendor_reference")
                && bill.po_reference.is_none()
                && fill_po.is_none()
            {
                fill_po = Some(q.quote.clone());
            } else if q.field == "service_address"
                && bill.service_address.is_none()
                && fill_addr.is_none()
            {
                fill_addr = Some(q.quote.clone());
            }
        }
        if fill_po.is_some() || fill_addr.is_some() {
            store::fill_bill_po_hints(
                &mut cx.tx,
                bill.id,
                fill_po.as_deref(),
                fill_addr.as_deref(),
            )
            .await?;
            let mut fields = Vec::new();
            if fill_po.is_some() {
                fields.push("po_reference");
            }
            if fill_addr.is_some() {
                fields.push("service_address");
            }
            cx.emit(
                "bill.po_hints_filled",
                bill.id,
                json!({
                    "bill_id": bill.id,
                    "fields": fields,
                    "source": "model_located",
                }),
            )
            .await?;
        }

        let alloc_id = po_store::insert_allocation(
            &mut cx.tx,
            cx.org,
            po.id,
            rev.id,
            Some(bill.id),
            cover_cents,
            "reserved",
            "match",
            AUTO_MATCHER,
            None,
            None,
            None,
            cx.now,
        )
        .await?;
        let triggered_by = cx.actor.name.clone();
        cx.emit_as(
            AUTO_MATCHER,
            "po.auto_matched",
            po.id,
            json!({
                "bill_id": bill.id,
                "allocation_id": alloc_id,
                "amount_cents": cover_cents,
                "rule": "model_located",
                "quote": primary_quote,
                "triggered_by": triggered_by,
            }),
        )
        .await?;

        let row = po_store::insert_po_match_suggestion(
            &mut cx.tx,
            cx.org,
            &po_store::NewPoMatchSuggestion {
                bill_id: bill.id,
                po_id: Some(po.id),
                verified: true,
                evidence: &evidence_json,
                reason: None,
                status: "applied",
                decided_by: Some(AUTO_MATCHER),
                decided_at: Some(cx.now),
                candidate_fingerprint: &fingerprint,
                provider: Some(&provider),
                model: Some(&out.model),
                reading_id,
                error: None,
                created_by: &cx.actor.name,
                created_at: cx.now,
            },
        )
        .await?;
        cx.emit(
            "po.match_suggested",
            bill.id,
            json!({
                "bill_id": bill.id,
                "suggestion_id": row.id,
                "po_id": po.id,
                "verified": true,
                "status": "applied",
                "quote": primary_quote,
            }),
        )
        .await?;
        let view = suggestion_view(cx, &row).await?;
        return Ok(json!({
            "bill_id": bill.id,
            "matched": {
                "allocation_id": alloc_id,
                "po_id": po.id,
                "po_number": po.po_number,
                "amount_cents": cover_cents,
                "rule": "model_located",
                "quote": primary_quote,
            },
            "suggestion": view,
            "diagnosis": payvy_domain::purchase_orders::MatchDiagnosis::Matched {
                po_number: po.po_number.clone(),
                rule: "model_located".into(),
            },
        }));
    }

    let status = if po_id.is_some() {
        "open"
    } else {
        "superseded"
    };
    let row = po_store::insert_po_match_suggestion(
        &mut cx.tx,
        cx.org,
        &po_store::NewPoMatchSuggestion {
            bill_id: bill.id,
            po_id,
            verified: checked.verified,
            evidence: &evidence_json,
            reason: checked.reason.as_deref(),
            status,
            decided_by: None,
            decided_at: None,
            candidate_fingerprint: &fingerprint,
            provider: Some(&provider),
            model: Some(&out.model),
            reading_id,
            error: None,
            created_by: &cx.actor.name,
            created_at: cx.now,
        },
    )
    .await?;
    cx.emit(
        "po.match_suggested",
        bill.id,
        json!({
            "bill_id": bill.id,
            "suggestion_id": row.id,
            "po_id": po_id,
            "verified": checked.verified,
            "reason": checked.reason,
            "status": status,
        }),
    )
    .await?;
    let view = suggestion_view(cx, &row).await?;
    let diag = diagnose_bill(cx, &bill).await?;
    Ok(json!({
        "bill_id": bill.id,
        "matched": null,
        "suggestion": view,
        "diagnosis": diag,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SuggestionAccept {
    suggestion_id: Uuid,
}

pub async fn suggestion_accept(
    cx: &mut Cx<'_>,
    input: SuggestionAccept,
) -> Result<Value, CommandError> {
    ensure_enabled(cx).await?;
    let suggestion = po_store::get_po_match_suggestion(&mut cx.tx, input.suggestion_id)
        .await?
        .ok_or(CommandError::NotFound("po match suggestion"))?;
    if suggestion.status != "open" {
        return Err(CommandError::Conflict(format!(
            "suggestion is {}; only an open suggestion can be accepted",
            suggestion.status
        )));
    }
    let Some(po_id) = suggestion.po_id else {
        return Err(CommandError::Conflict(
            "this suggestion has no purchase order to accept".into(),
        ));
    };
    let bill = store::get_bill(&mut cx.tx, suggestion.bill_id)
        .await?
        .ok_or(CommandError::NotFound("bill"))?;

    let payable = super::bills::payable(cx, bill.id, bill.amount_cents)
        .await?
        .payable_cents;
    // Reserve through the exact same code path as po.match_apply.
    let applied = match_apply(
        cx,
        Apply {
            bill_id: bill.id,
            allocations: vec![AllocIn {
                po_id,
                amount_cents: payable,
            }],
            evidence: Vec::new(),
        },
    )
    .await?;

    let decided = po_store::decide_po_match_suggestion(
        &mut cx.tx,
        suggestion.id,
        "accepted",
        &cx.actor.name,
        cx.now,
        None,
        Some(po_id),
    )
    .await?;

    // Save grounded locations that normalize to the accepted PO as vendor field examples.
    let mut saved_examples = Vec::new();
    if let Some(po) = po_store::get_po(&mut cx.tx, po_id).await? {
        let docs = store::bill_documents(&mut cx.tx, bill.id).await?;
        let doc_id = docs.first().map(|d| d.id);
        let locs: Vec<payvy_domain::purchase_orders::CheckedLocation> = suggestion
            .evidence
            .get("locations")
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default();
        let mut fill_po = None;
        let mut fill_addr = None;
        for loc in locs {
            if !loc.grounded {
                continue;
            }
            let normalized = match loc.field.as_str() {
                "po_reference" => {
                    let k = payvy_domain::purchase_orders::reference_key(&loc.quote);
                    let matches = !k.is_empty()
                        && (payvy_domain::purchase_orders::reference_key(&po.po_number) == k
                            || po
                                .vendor_reference
                                .as_deref()
                                .map(payvy_domain::purchase_orders::reference_key)
                                .as_deref()
                                == Some(k.as_str()));
                    matches.then_some(k)
                }
                "vendor_reference" => {
                    let k = payvy_domain::purchase_orders::reference_key(&loc.quote);
                    let matches = !k.is_empty()
                        && po
                            .vendor_reference
                            .as_deref()
                            .map(payvy_domain::purchase_orders::reference_key)
                            .as_deref()
                            == Some(k.as_str());
                    matches.then_some(k)
                }
                "service_address" => {
                    let k = payvy_domain::purchase_orders::street_key(&loc.quote);
                    let matches = k.is_some()
                        && po
                            .service_address
                            .as_deref()
                            .and_then(payvy_domain::purchase_orders::street_key)
                            == k;
                    matches.then_some(k).flatten()
                }
                _ => None,
            };
            let Some(val) = normalized else {
                continue;
            };
            if po_store::has_live_vendor_field_example_on_bill(
                &mut cx.tx, bill.id, &loc.field, &val,
            )
            .await?
            {
                continue;
            }
            let ex = po_store::insert_vendor_field_example(
                &mut cx.tx,
                cx.org,
                &po_store::NewVendorFieldExample {
                    vendor_id: bill.vendor_id,
                    bill_id: bill.id,
                    document_id: doc_id,
                    po_id: Some(po.id),
                    field: &loc.field,
                    quote: &loc.quote,
                    value: &val,
                    page: Some(loc.page as i32),
                    grounded: true,
                    source: "suggestion_accepted",
                    created_by: &cx.actor.name,
                    created_at: cx.now,
                },
            )
            .await?;
            cx.emit(
                "vendor.field_example_added",
                bill.vendor_id,
                json!({
                    "example_id": ex.id,
                    "vendor_id": bill.vendor_id,
                    "bill_id": bill.id,
                    "po_id": po.id,
                    "field": ex.field,
                    "quote": ex.quote,
                    "grounded": true,
                    "source": "suggestion_accepted",
                }),
            )
            .await?;
            if matches!(loc.field.as_str(), "po_reference" | "vendor_reference")
                && bill.po_reference.is_none()
                && fill_po.is_none()
            {
                fill_po = Some(loc.quote.clone());
            } else if loc.field == "service_address"
                && bill.service_address.is_none()
                && fill_addr.is_none()
            {
                fill_addr = Some(loc.quote.clone());
            }
            saved_examples.push(ex);
        }
        if fill_po.is_some() || fill_addr.is_some() {
            store::fill_bill_po_hints(
                &mut cx.tx,
                bill.id,
                fill_po.as_deref(),
                fill_addr.as_deref(),
            )
            .await?;
            let mut fields = Vec::new();
            if fill_po.is_some() {
                fields.push("po_reference");
            }
            if fill_addr.is_some() {
                fields.push("service_address");
            }
            cx.emit(
                "bill.po_hints_filled",
                bill.id,
                json!({
                    "bill_id": bill.id,
                    "fields": fields,
                    "source": "suggestion_accepted",
                }),
            )
            .await?;
        }
    }

    cx.emit(
        "po.suggestion_accepted",
        bill.id,
        json!({
            "bill_id": bill.id,
            "suggestion_id": decided.id,
            "po_id": po_id,
        }),
    )
    .await?;
    let view = suggestion_view(cx, &decided).await?;
    Ok(json!({
        "suggestion": view,
        "applied": applied,
        "examples": saved_examples,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SuggestionReject {
    suggestion_id: Uuid,
    reason: Option<String>,
    chosen_po_id: Option<Uuid>,
}

pub async fn suggestion_reject(
    cx: &mut Cx<'_>,
    input: SuggestionReject,
) -> Result<Value, CommandError> {
    ensure_enabled(cx).await?;
    let suggestion = po_store::get_po_match_suggestion(&mut cx.tx, input.suggestion_id)
        .await?
        .ok_or(CommandError::NotFound("po match suggestion"))?;
    if suggestion.status != "open" {
        return Err(CommandError::Conflict(format!(
            "suggestion is {}; only an open suggestion can be rejected",
            suggestion.status
        )));
    }
    let bill = store::get_bill(&mut cx.tx, suggestion.bill_id)
        .await?
        .ok_or(CommandError::NotFound("bill"))?;

    let applied = if let Some(chosen) = input.chosen_po_id {
        let payable = super::bills::payable(cx, bill.id, bill.amount_cents)
            .await?
            .payable_cents;
        Some(
            match_apply(
                cx,
                Apply {
                    bill_id: bill.id,
                    allocations: vec![AllocIn {
                        po_id: chosen,
                        amount_cents: payable,
                    }],
                    evidence: Vec::new(),
                },
            )
            .await?,
        )
    } else {
        None
    };

    let reason = text(input.reason);
    let decided = po_store::decide_po_match_suggestion(
        &mut cx.tx,
        suggestion.id,
        "rejected",
        &cx.actor.name,
        cx.now,
        reason.as_deref(),
        input.chosen_po_id,
    )
    .await?;
    cx.emit(
        "po.suggestion_rejected",
        bill.id,
        json!({
            "bill_id": bill.id,
            "suggestion_id": decided.id,
            "reason": reason,
            "chosen_po_id": input.chosen_po_id,
        }),
    )
    .await?;
    let view = suggestion_view(cx, &decided).await?;
    Ok(json!({
        "suggestion": view,
        "applied": applied,
    }))
}

pub(super) async fn bill_allocations(
    cx: &mut Cx<'_>,
    id: Uuid,
) -> Result<Vec<po_store::Allocation>, CommandError> {
    match &cx.bill_inputs {
        Some(f) => Ok(f.allocations.get(&id).cloned().unwrap_or_default()),
        None => Ok(po_store::allocations_for_bill(&mut cx.tx, id).await?),
    }
}
pub(super) async fn bill_po(
    cx: &mut Cx<'_>,
    id: Uuid,
) -> Result<Option<po_store::PurchaseOrder>, CommandError> {
    match &cx.bill_inputs {
        Some(f) => Ok(f.pos.get(&id).cloned()),
        None => Ok(po_store::get_po(&mut cx.tx, id).await?),
    }
}
