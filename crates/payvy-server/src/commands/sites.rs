use super::{CommandError, Cx, purchase_orders, requests, text};
use payvy_domain::purchase_orders::{reference_key, street_key};
use payvy_domain::sites::{Expectation, Period, PeriodPo};
use payvy_store::{
    self as store,
    sites::{self, PeriodRow, Site},
};
use serde::Deserialize;
use serde_json::{Value, json};
use sites::Json;
use std::collections::{BTreeMap, HashSet};
use uuid::Uuid;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Create {
    source_bill_id: Option<Uuid>,
    vendor_id: Uuid,
    name: String,
    service_address: String,
    vendor_reference: Option<String>,
    expectation: Option<Expectation>,
    ledger_segment_ids: Option<Vec<String>>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Edit {
    site_id: Uuid,
    name: Option<String>,
    #[serde(default, deserialize_with = "purchase_orders::some")]
    vendor_reference: Option<Option<String>>,
    #[serde(default, deserialize_with = "purchase_orders::some")]
    expectation: Option<Option<Expectation>>,
    ledger_segment_ids: Option<Vec<String>>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Id {
    site_id: Uuid,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VendorId {
    vendor_id: Uuid,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChangeState {
    site_id: Uuid,
    reason: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetPo {
    po_id: Uuid,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    site_id: Option<Uuid>,
    reason: String,
}

fn required(value: String, label: &str) -> Result<String, CommandError> {
    text(Some(value)).ok_or_else(|| CommandError::Invalid(format!("{label} is required")))
}
async fn load(cx: &mut Cx<'_>, id: Uuid) -> Result<Site, CommandError> {
    let site = sites::get(&mut cx.tx, id)
        .await?
        .ok_or(CommandError::NotFound("site"))?;
    requests::visible_vendor(cx, site.vendor_id).await?;
    Ok(site)
}
async fn write(
    cx: &mut Cx<'_>,
    site: &Site,
    event: &str,
    reason: Option<String>,
    source_bill_id: Option<Uuid>,
) -> Result<Value, CommandError> {
    if site.expectation.as_ref().is_some_and(|e| !e.valid()) {
        return Err(CommandError::Invalid(
            "expected_cents must be nonnegative and every_days must be 1 to 366".into(),
        ));
    }
    sites::save(&mut cx.tx, cx.org, site).await.map_err(|e| {
        if e.as_database_error()
            .is_some_and(|d| d.is_unique_violation())
        {
            CommandError::Conflict(
                "a live site already has this name or street address for this vendor".into(),
            )
        } else {
            CommandError::Internal(e.into())
        }
    })?;
    let mut payload = json!({"vendor_id":site.vendor_id,"site":site,"reason":reason});
    if let Some(id) = source_bill_id {
        payload["source_bill_id"] = json!(id);
    }
    cx.emit(event, site.id, payload).await?;
    Ok(json!({"site":site}))
}
async fn segments(
    cx: &mut Cx<'_>,
    site: &mut Site,
    mut ids: Vec<String>,
) -> Result<(), CommandError> {
    let c = store::ledger_connection_read(&mut cx.tx)
        .await?
        .ok_or(CommandError::Invalid(
            "connect a ledger before setting site coding defaults".into(),
        ))?;
    let records = store::ledger_records(&mut cx.tx, c.id).await?;
    let mut types = HashSet::new();
    ids.sort();
    for id in &ids {
        let segment = records
            .iter()
            .find(|r| r.kind == "segment" && &r.external_id == id)
            .and_then(|r| payvy_ledger::segment_rec(r.external_id.clone(), r.inactive, &r.detail))
            .filter(|s| s.usable)
            .ok_or_else(|| {
                CommandError::Invalid(format!(
                    "segment {id} must be active and accept postings in this ledger"
                ))
            })?;
        if !types.insert(segment.type_id) {
            return Err(CommandError::Invalid("choose one segment per type".into()));
        }
    }
    site.ledger_connection_id = (!ids.is_empty()).then_some(c.id);
    site.ledger_segment_ids = ids;
    Ok(())
}
pub async fn create(cx: &mut Cx<'_>, i: Create) -> Result<Value, CommandError> {
    // The locks `po.set_site` takes, in its order: creating a site can
    // attach purchase orders.
    store::purchase_orders::lock_outside_payments(&mut cx.tx, cx.org).await?;
    store::lock_bank(&mut cx.tx, cx.org).await?;
    requests::visible_vendor(cx, i.vendor_id).await?;
    if let Some(id) = i.source_bill_id {
        let bill = store::get_bill_read(&mut cx.tx, id)
            .await?
            .ok_or(CommandError::NotFound("bill"))?;
        if bill.vendor_id != i.vendor_id {
            return Err(CommandError::Invalid(
                "the source bill must belong to the site’s vendor".into(),
            ));
        }
    }
    let address = required(i.service_address, "service_address")?;
    let reference = text(i.vendor_reference);
    let mut site = Site {
        id: Uuid::new_v4(),
        vendor_id: i.vendor_id,
        name: required(i.name, "name")?,
        street_key: street_key(&address).ok_or(CommandError::Invalid(
            "a service address needs a street number and name".into(),
        ))?,
        service_address: address,
        reference_key: reference.as_deref().map(reference_key),
        vendor_reference: reference,
        expectation: i.expectation.map(Json),
        ledger_segment_ids: vec![],
        ledger_connection_id: None,
        retired_at: None,
        retired_by: None,
        retirement_reason: None,
    };
    if let Some(ids) = i.ledger_segment_ids {
        segments(cx, &mut site, ids).await?;
    }
    let mut out = write(cx, &site, "site.created", None, i.source_bill_id).await?;
    let mut joined = 0;
    // The vendor's purchase orders already at this address join the site,
    // by the same plain rule a new purchase order would.
    for po in store::purchase_orders::list_pos(&mut cx.tx, Some(site.vendor_id)).await? {
        if po.site_id.is_none()
            && !po.site_assigned_manually
            && attach(cx, &po, None).await? == Some(site.id)
        {
            joined += 1;
        }
    }
    out["joined_po_count"] = json!(joined);
    out["matched"] = json!(purchase_orders::auto_match_vendor(cx, site.vendor_id).await?);
    Ok(out)
}
pub async fn update(cx: &mut Cx<'_>, i: Edit) -> Result<Value, CommandError> {
    store::purchase_orders::lock_outside_payments(&mut cx.tx, cx.org).await?;
    let mut s = load(cx, i.site_id).await?;
    let old = json!(s);
    if let Some(n) = i.name {
        s.name = required(n, "name")?;
    }
    if let Some(v) = i.vendor_reference {
        s.vendor_reference = text(v);
        s.reference_key = s.vendor_reference.as_deref().map(reference_key);
    }
    if let Some(e) = i.expectation {
        s.expectation = e.map(Json);
    }
    if let Some(ids) = i.ledger_segment_ids {
        segments(cx, &mut s, ids).await?;
    }
    if json!(s) == old {
        return Err(CommandError::Conflict("site is unchanged".into()));
    }
    let reference_changed = old["reference_key"] != json!(s.reference_key);
    let mut out = write(cx, &s, "site.updated", None, None).await?;
    if reference_changed {
        // The reference is a matching identifier: bills waiting on it get
        // another try, by the same plain rule.
        out["matched"] = json!(purchase_orders::auto_match_vendor(cx, s.vendor_id).await?);
    }
    Ok(out)
}
pub async fn retirement(
    cx: &mut Cx<'_>,
    i: ChangeState,
    retire: bool,
) -> Result<Value, CommandError> {
    store::purchase_orders::lock_outside_payments(&mut cx.tx, cx.org).await?;
    let mut s = load(cx, i.site_id).await?;
    let reason = required(i.reason, "reason")?;
    if s.retired_at.is_some() == retire {
        return Err(CommandError::Conflict(
            "site already has this retirement state".into(),
        ));
    }
    s.retired_at = retire.then_some(cx.now);
    s.retired_by = retire.then(|| cx.actor.name.clone());
    s.retirement_reason = retire.then(|| reason.clone());
    write(
        cx,
        &s,
        if retire {
            "site.retired"
        } else {
            "site.reactivated"
        },
        Some(reason),
        None,
    )
    .await
}

/// A site made by mistake goes away only while nothing uses it. One with
/// purchase orders or a card has history and is retired instead.
pub async fn delete(cx: &mut Cx<'_>, i: Id) -> Result<Value, CommandError> {
    store::purchase_orders::lock_outside_payments(&mut cx.tx, cx.org).await?;
    let s = load(cx, i.site_id).await?;
    if !sites::unused(&mut cx.tx, s.id).await? {
        return Err(CommandError::Conflict(format!(
            "{} has purchase orders or a card; retire it instead",
            s.name
        )));
    }
    sites::delete(&mut cx.tx, s.id).await?;
    cx.emit(
        "site.deleted",
        s.id,
        json!({"vendor_id":s.vendor_id,"site":s}),
    )
    .await?;
    Ok(json!({"deleted":true,"site_id":s.id,"vendor_id":s.vendor_id}))
}

/// A present address always decides, even if it has no usable key.
pub fn plain_site<'a>(
    sites: &'a [Site],
    address: Option<&str>,
    reference: Option<&str>,
) -> Option<&'a Site> {
    let street = address.and_then(street_key);
    let reference = reference.map(reference_key).filter(|s| !s.is_empty());
    let mut found = sites.iter().filter(|s| {
        s.retired_at.is_none()
            && if address.is_some() {
                street.as_ref() == Some(&s.street_key)
            } else {
                reference.is_some() && reference == s.reference_key
            }
    });
    let first = found.next()?;
    found.next().is_none().then_some(first)
}
/// Editing an allocated PO can change the effective card even without a
/// card-scope command. Compare the existing resolver on both sides of the
/// change, under the release lock. A refusal rolls back the transaction.
async fn assign(
    cx: &mut Cx<'_>,
    po: Uuid,
    site: Option<Uuid>,
    manual: bool,
) -> Result<(), CommandError> {
    use super::cards::resolve_bill;
    let mut prior = Vec::new();
    for a in store::purchase_orders::allocations_for(&mut cx.tx, po).await? {
        if a.state == "released" {
            continue;
        }
        if let Some(id) = a.bill_id
            && let Some(b) = store::get_bill_read(&mut cx.tx, id).await?
            && b.state == payvy_domain::bills::State::Open
            && (b.released_at.is_some() || cx.actor.kind == store::ActorKind::Agent)
        {
            let before = resolve_bill(cx, &b).await?.ids();
            prior.push((b, before));
        }
    }
    sites::set_po(&mut cx.tx, po, site, manual).await?;
    for (bill, before) in prior {
        if resolve_bill(cx, &bill).await?.ids() != before {
            return Err(CommandError::Conflict(if bill.released_at.is_some() {
                format!(
                    "site assignment would change the card for released invoice {}",
                    bill.invoice_number
                )
            } else {
                format!(
                    "a person must change the card for invoice {}",
                    bill.invoice_number
                )
            }));
        }
    }
    Ok(())
}
pub async fn attach(
    cx: &mut Cx<'_>,
    po: &store::purchase_orders::PurchaseOrder,
    explicit: Option<Uuid>,
) -> Result<Option<Uuid>, CommandError> {
    if explicit.is_none() && po.site_assigned_manually {
        return Ok(po.site_id);
    }
    let id = if let Some(id) = explicit {
        let s = load(cx, id).await?;
        if s.vendor_id != po.vendor_id || s.retired_at.is_some() {
            return Err(CommandError::Invalid(
                "choose a live site belonging to the PO vendor".into(),
            ));
        }
        Some(id)
    } else {
        let candidates = sites::list(&mut cx.tx, po.vendor_id).await?;
        plain_site(
            &candidates,
            po.service_address.as_deref(),
            po.vendor_reference.as_deref(),
        )
        .map(|s| s.id)
    };
    if id != po.site_id {
        match assign(cx, po.id, id, explicit.is_some()).await {
            Ok(()) => {}
            // Attaching by the plain rule is a convenience. When it would
            // change which card pays a bill, leave the PO as it was for a
            // person (`po.set_site`) instead of failing the sender's call.
            Err(CommandError::Conflict(_)) if explicit.is_none() => {
                sites::set_po(&mut cx.tx, po.id, po.site_id, po.site_assigned_manually).await?;
                return Ok(po.site_id);
            }
            Err(e) => return Err(e),
        }
        let event =
            json!({"from":po.site_id,"to":id,"caller":cx.actor.name,"vendor_id":po.vendor_id});
        if explicit.is_some() {
            cx.emit("po.site_set", po.id, event).await?;
        } else {
            cx.emit_as("workflow", "po.site_set", po.id, event).await?;
        }
    }
    Ok(id)
}
pub async fn set_po(cx: &mut Cx<'_>, i: SetPo) -> Result<Value, CommandError> {
    store::purchase_orders::lock_outside_payments(&mut cx.tx, cx.org).await?;
    purchase_orders::ensure_enabled(cx).await?;
    let reason = required(i.reason, "reason")?;
    store::lock_bank(&mut cx.tx, cx.org).await?;
    let po = store::purchase_orders::lock_pos(&mut cx.tx, &[i.po_id])
        .await?
        .pop()
        .ok_or(CommandError::NotFound("purchase order"))?;
    if i.site_id == po.site_id {
        return Err(CommandError::Conflict("PO site is unchanged".into()));
    }
    if let Some(id) = i.site_id {
        let s = load(cx, id).await?;
        if s.vendor_id != po.vendor_id || s.retired_at.is_some() {
            return Err(CommandError::Invalid(
                "choose a live site belonging to the PO vendor".into(),
            ));
        }
    }
    assign(cx, po.id, i.site_id, true).await?;
    cx.emit(
        "po.site_set",
        po.id,
        json!({"from":po.site_id,"to":i.site_id,"reason":reason}),
    )
    .await?;
    Ok(json!({"po_id":po.id,"vendor_id":po.vendor_id,"site_id":i.site_id}))
}
async fn allocated_sites(cx: &mut Cx<'_>, bill: Uuid) -> Result<Vec<Option<Uuid>>, CommandError> {
    let mut ids = Vec::new();
    for a in purchase_orders::bill_allocations(cx, bill).await? {
        ids.push(
            purchase_orders::bill_po(cx, a.po_id)
                .await?
                .and_then(|p| p.site_id),
        );
    }
    Ok(ids)
}
pub fn periods(
    s: &Site,
    rows: &[PeriodRow],
    today: chrono::NaiveDate,
    grace: i32,
    tolerance: i64,
) -> Vec<Period> {
    let Some(e) = &s.expectation else {
        return vec![];
    };
    let mut pos = BTreeMap::new();
    for r in rows.iter().filter(|r| r.site_id == s.id) {
        let (Some(start), Some(end)) = (r.period_start, r.period_end) else {
            continue;
        };
        let po = pos.entry(r.po_id).or_insert_with(|| PeriodPo {
            id: r.po_id,
            start,
            end,
            bills: vec![],
        });
        if let (Some(id), Some(amount)) = (r.bill_id, r.amount_cents) {
            po.bills.push((id, amount));
        }
    }
    e.periods(
        s.retired_at.map_or(today, |d| today.min(d.date_naive())),
        grace,
        tolerance,
        &pos.into_values().collect::<Vec<_>>(),
    )
}
async fn view(
    cx: &mut Cx<'_>,
    s: &Site,
    rows: &[PeriodRow],
    settings: Option<&sites::SiteSettings>,
    detail: bool,
) -> Result<Value, CommandError> {
    let Some(settings) = settings else {
        return Ok(
            json!({"id":s.id,"vendor_id":s.vendor_id,"name":s.name,"service_address":s.service_address,"vendor_reference":s.vendor_reference,"retired_at":s.retired_at,"findings":[],"periods":[],"entries":[]}),
        );
    };
    let periods = periods(
        s,
        rows,
        cx.now.date_naive(),
        settings.grace,
        settings.tolerance,
    );
    let mut v = json!(s);
    let next = s.expectation.as_ref().and_then(|e| {
        if s.retired_at.is_some() {
            return None;
        }
        match periods.first() {
            Some(p) if p.bill_ids.is_empty() => Some(p.start),
            Some(p) => p.end.succ_opt(),
            None => Some(e.anchor_date),
        }
    });
    v["next_period_start"] = json!(next);
    v["findings"] = json!(
        periods
            .iter()
            .filter(|p| p.missing || p.extra || !p.amount_differs.is_empty())
            .collect::<Vec<_>>()
    );
    v["card_last_four"] = json!(settings.last_four);
    v["deletable"] = json!(sites::unused(&mut cx.tx, s.id).await?);
    if detail {
        v["periods"] = json!(periods);
        let mut entries = Vec::new();
        let mut outcomes = BTreeMap::new();
        for r in rows.iter().filter(|r| r.site_id == s.id) {
            let mut entry = json!(r);
            if let Some(id) = r.bill_id {
                if !outcomes.contains_key(&id)
                    && let Some(bill) = store::get_bill_read(&mut cx.tx, id).await?
                {
                    let status = super::bills::evaluated_status_name(cx, &bill).await?;
                    let payments = store::bill_payments(&mut cx.tx, id).await?;
                    outcomes.insert(id,json!({"status":status,"payment":payments.first().map(|p|json!({"method":p.method,"status":p.status})), "paid_reference":bill.paid_reference}));
                }
                entry["outcome"] = outcomes.get(&id).cloned().unwrap_or(Value::Null);
            }
            entries.push(entry);
        }
        v["entries"] = json!(entries);
    }
    Ok(v)
}
pub async fn list(cx: &mut Cx<'_>, i: VendorId) -> Result<Value, CommandError> {
    requests::visible_vendor(cx, i.vendor_id).await?;
    let sites = sites::list(&mut cx.tx, i.vendor_id).await?;
    let ids: Vec<_> = sites.iter().map(|site| site.id).collect();
    let (settings, rows) = if requests::company_wide(cx) && !ids.is_empty() {
        (
            sites::settings(&mut cx.tx, &ids).await?,
            sites::period_rows(&mut cx.tx, &ids).await?,
        )
    } else {
        Default::default()
    };
    let mut out = Vec::new();
    for s in sites {
        out.push(view(cx, &s, &rows, settings.get(&s.id), false).await?);
    }
    let mut segments = Vec::new();
    if cx.can("site.update")
        && let Some(c) = store::ledger_connection_read(&mut cx.tx).await?
    {
        for r in store::ledger_records(&mut cx.tx, c.id).await? {
            if r.kind == "segment"
                && payvy_ledger::segment_rec(r.external_id.clone(), r.inactive, &r.detail)
                    .is_some_and(|s| s.usable)
            {
                segments.push(json!({"value":r.external_id,"label":r.name}));
            }
        }
    }
    Ok(json!({"sites":out,"segments":segments}))
}
pub async fn get(cx: &mut Cx<'_>, i: Id) -> Result<Value, CommandError> {
    let s = load(cx, i.site_id).await?;
    let (settings, rows) = if requests::company_wide(cx) {
        (
            sites::settings(&mut cx.tx, &[s.id]).await?,
            sites::period_rows(&mut cx.tx, &[s.id]).await?,
        )
    } else {
        Default::default()
    };
    Ok(json!({"site":view(cx,&s,&rows,settings.get(&s.id),true).await?}))
}
pub async fn suggest(cx: &mut Cx<'_>, i: VendorId) -> Result<Value, CommandError> {
    requests::visible_vendor(cx, i.vendor_id).await?;
    let existing = sites::list(&mut cx.tx, i.vendor_id).await?;
    let mut addresses = BTreeMap::new();
    for p in store::purchase_orders::list_pos(&mut cx.tx, Some(i.vendor_id)).await? {
        if p.site_id.is_none()
            && let Some(a) = p.service_address
            && let Some(key) = street_key(&a)
            && !existing
                .iter()
                .any(|s| s.retired_at.is_none() && s.street_key == key)
        {
            let (_, n) = addresses.entry(key).or_insert((a, 0));
            *n += 1;
        }
    }
    Ok(
        json!({"suggestions":addresses.into_values().filter(|(_,n)|*n>=2).map(|(a,n)|json!({"service_address":a,"po_count":n})).collect::<Vec<_>>()}),
    )
}

pub async fn bill_findings(
    cx: &mut Cx<'_>,
    bill: &store::Bill,
    grace: i32,
    tolerance: i64,
) -> Result<Vec<purchase_orders::Exception>, CommandError> {
    let ids: std::collections::BTreeSet<_> = allocated_sites(cx, bill.id)
        .await?
        .into_iter()
        .flatten()
        .collect();
    if ids.is_empty() {
        return Ok(vec![]);
    }
    let ids = ids.into_iter().collect::<Vec<_>>();
    let (sites, rows) = if let Some(f) = &cx.bill_inputs {
        (
            ids.iter()
                .filter_map(|id| f.sites.get(id).cloned())
                .collect(),
            ids.iter()
                .filter_map(|id| f.site_rows.get(id))
                .flatten()
                .cloned()
                .collect(),
        )
    } else {
        (
            sites::by_ids(&mut cx.tx, &ids).await?,
            sites::period_rows(&mut cx.tx, &ids).await?,
        )
    };
    let mut grouped: BTreeMap<&'static str, Vec<(String, String)>> = BTreeMap::new();
    for s in sites {
        let Some(e) = &s.expectation else { continue };
        for p in periods(&s, &rows, cx.now.date_naive(), grace, tolerance) {
            if !p.bill_ids.contains(&bill.id) {
                continue;
            }
            if p.extra {
                grouped.entry("extra").or_default().push((
                    format!("{}:{}:{:?}", s.id, p.start, p.bill_ids),
                    format!(
                        "{} has {} invoices for {} through {}",
                        s.name,
                        p.bill_ids.len(),
                        p.start,
                        p.end
                    ),
                ));
            }
            if p.amount_differs.contains(&bill.id) {
                let actual = rows
                    .iter()
                    .find(|r| r.bill_id == Some(bill.id))
                    .and_then(|r| r.amount_cents)
                    .unwrap_or_default();
                grouped.entry("amount_differs").or_default().push((
                    format!("{}:{}:{}:{}", s.id, p.start, e.expected_cents, actual),
                    format!(
                        "{} expected {} for {} through {}, and this bill pays {}",
                        s.name,
                        payvy_domain::workflow::dollars(e.expected_cents),
                        p.start,
                        p.end,
                        payvy_domain::workflow::dollars(actual)
                    ),
                ));
            }
        }
    }
    Ok(grouped
        .into_iter()
        .map(|(kind, mut findings)| {
            findings.sort();
            purchase_orders::Exception {
                kind,
                excess_cents: 0,
                scope: findings
                    .iter()
                    .map(|(s, _)| s.as_str())
                    .collect::<Vec<_>>()
                    .join("|"),
                detail: findings
                    .iter()
                    .map(|(_, d)| d.as_str())
                    .collect::<Vec<_>>()
                    .join(". "),
            }
        })
        .collect())
}

pub async fn waiting(cx: &mut Cx<'_>) -> Result<Vec<Value>, CommandError> {
    let expected = sites::expected(&mut cx.tx).await?;
    if expected.is_empty() {
        return Ok(vec![]);
    }
    let ids: Vec<_> = expected.iter().map(|s| s.id).collect();
    let rows = sites::period_rows(&mut cx.tx, &ids).await?;
    let settings = sites::settings(&mut cx.tx, &ids).await?;
    let mut notices = Vec::new();
    for site in expected {
        let Some(policy) = settings.get(&site.id) else {
            continue;
        };
        let periods = periods(
            &site,
            &rows,
            cx.now.date_naive(),
            policy.grace,
            policy.tolerance,
        );
        for p in periods
            .into_iter()
            .filter(|p| p.missing || p.extra || !p.amount_differs.is_empty())
        {
            notices.push(
                json!({"site_id":site.id,"vendor_id":site.vendor_id,"name":site.name,"period":p}),
            );
        }
    }
    Ok(notices)
}

/// A person's hand match names the vendor's own reference for a site that
/// has none yet. Refused when another live site of the vendor already uses
/// it: a reference on two sites would match nothing.
pub async fn learn_reference(
    cx: &mut Cx<'_>,
    site_id: Uuid,
    reference: &str,
    bill_id: Uuid,
) -> Result<(), CommandError> {
    store::purchase_orders::lock_outside_payments(&mut cx.tx, cx.org).await?;
    let mut site = sites::get(&mut cx.tx, site_id)
        .await?
        .ok_or(CommandError::NotFound("site"))?;
    let key = reference_key(reference);
    if let Some(other) = sites::list(&mut cx.tx, site.vendor_id)
        .await?
        .into_iter()
        .find(|s| {
            s.id != site.id && s.retired_at.is_none() && s.reference_key.as_deref() == Some(&key)
        })
    {
        return Err(CommandError::Conflict(format!(
            "{} already uses the reference {reference:?}",
            other.name
        )));
    }
    site.vendor_reference = Some(reference.to_owned());
    site.reference_key = Some(key);
    write(
        cx,
        &site,
        "site.updated",
        Some(format!("learned from bill {bill_id}")),
        None,
    )
    .await?;
    Ok(())
}
