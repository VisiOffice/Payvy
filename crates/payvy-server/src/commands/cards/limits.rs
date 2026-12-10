//! A release authorizes an absolute limit. Commit the authorization and its unknown
//! attempt before HTTP. Reacquire both payment locks and derive it again before writing.
use super::{VendorCard, funded};
use crate::commands::provider::Capability;
use crate::commands::{CommandError, Cx, bank, bills, payments, purchase_orders};
use crate::entitlements::Need;
use payvy_domain::cards::{FundingTarget, funding_target};
use payvy_pay::{
    BankError,
    mercury_cards::{Interval, SpendLimit},
};
use payvy_store::{self as store, cards::funding as db};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

#[derive(Default)]
pub(crate) enum Change {
    #[default]
    Reconcile,
    Sync(Result<SpendLimit, BankError>),
    Convert(SpendLimit),
    Release {
        bill_id: Uuid,
        automatic: bool,
    },
}
/// Why a per-bill card with no recorded start cannot have its limit
/// changed. Shared so `flush` can tell this one-card failure from a
/// failure that must stop the whole command, and so the reason shown
/// on the card matches the error a single-card command returns.
pub(crate) const MISSING_PER_BILL_SINCE: &str = "This card follows released bills, but when it started is not recorded, so Payvy cannot work out its limit and will not change it. To fix it, change the card's funding to \u{201c}Limit set at the bank\u{201d}, then change it back to \u{201c}Limit follows released bills\u{201d}.";

pub(crate) async fn target(cx: &mut Cx<'_>, card: Uuid) -> Result<FundingTarget, CommandError> {
    Ok(target_with_count(cx, card).await?.0)
}

async fn target_with_count(
    cx: &mut Cx<'_>,
    card: Uuid,
) -> Result<(FundingTarget, usize), CommandError> {
    let amounts = db::waiting(&mut cx.tx, card).await?;
    let count = amounts.len();
    // A per-bill card should always carry when it started following
    // bills (migration 0087 backfilled the ones that predate the
    // column, and its CHECK keeps new per-bill cards from lacking
    // one). If it does not, Payvy cannot tell prior spend from a
    // stray since it followed bills, so it will not change this
    // card's limit rather than guessing a start.
    let following_since = store::cards::vendor_card(&mut cx.tx, card)
        .await?
        .and_then(|k| k.per_bill_since)
        .ok_or_else(|| CommandError::Conflict(MISSING_PER_BILL_SINCE.into()))?;
    let (charges, refunds) = db::charges(&mut cx.tx, card).await?;
    let target = funding_target(amounts, charges, refunds, (cx.clock)(), following_since)
        .ok_or_else(|| {
            CommandError::Conflict("Card funding amounts exceed the supported range".into())
        })?;
    Ok((target, count))
}

pub(crate) async fn release_checks(
    cx: &mut Cx<'_>,
    bill: &store::Bill,
    automatic: bool,
) -> Result<(), CommandError> {
    cx.require(Need::Payments).await?;
    if let Some(reason) = purchase_orders::funding_block_reason(cx, bill).await? {
        return Err(CommandError::Conflict(reason));
    }
    purchase_orders::ensure_no_outside_payment_for_submit(cx, bill, automatic).await?;
    bills::ensure_no_pending_revision(cx, bill).await?;
    if store::bill_payments(&mut cx.tx, bill.id)
        .await?
        .iter()
        .any(|p| payments::is_live(&p.status))
    {
        return Err(CommandError::Conflict(
            "This bill already has a live bank payment".into(),
        ));
    }
    if automatic {
        payments::within_auto_pay_limit(cx, bill).await?;
        let amounts = bills::payable(cx, bill.id, bill.amount_cents).await?;
        if amounts.disputed_cents > 0
            || amounts.credited_cents > 0
            || purchase_orders::payable_by_override(cx, bill).await?
        {
            return Err(CommandError::Conflict(
                "A person must release this bill".into(),
            ));
        }
    }
    Ok(())
}

pub(crate) async fn release_plan(
    cx: &mut Cx<'_>,
    k: &VendorCard,
    bill: &store::Bill,
    automatic: bool,
) -> Result<Value, CommandError> {
    db::released_to(&mut cx.tx, bill.id, k.id).await?;
    let mut plan = super::plan(k, &bill.vendor_name);
    if k.funding == "per_bill" {
        let target = target(cx, k.id).await?;
        cx.card_updates.insert(
            k.id,
            Change::Release {
                bill_id: bill.id,
                automatic,
            },
        );
        plan["funding"] = json!("per_bill");
        plan["amount_cents"] = json!(
            bills::payable(cx, bill.id, bill.amount_cents)
                .await?
                .payable_cents
        );
        plan["target"] = json!(target);
    }
    Ok(plan)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Reconcile {
    vendor_card_id: Uuid,
}

pub async fn reconcile(cx: &mut Cx<'_>, input: Reconcile) -> Result<Value, CommandError> {
    managed(cx, input.vendor_card_id).await?;
    super::refresh(cx, Some(input.vendor_card_id)).await?;
    let k = managed(cx, input.vendor_card_id).await?;
    Ok(json!({"card":super::shown(&k),"target":target(cx,k.id).await?}))
}

async fn managed(cx: &mut Cx<'_>, id: Uuid) -> Result<VendorCard, CommandError> {
    store::cards::vendor_card(&mut cx.tx, id)
        .await?
        .filter(|k| k.status == "active" && k.funding == "per_bill")
        .ok_or(CommandError::NotFound("active per-bill card"))
}

fn yearly(cents: i64) -> SpendLimit {
    SpendLimit {
        amount_cents: cents,
        interval: Interval::Yearly,
    }
}

/// Resolve an old attempt from a fresh observation. A release whose instruction
/// failed goes back to a person. Reconciliation cannot retry that automatic release.
async fn finish(cx: &mut Cx<'_>, a: &db::Attempt, applied: bool) -> Result<(), CommandError> {
    let state = if applied { "applied" } else { "failed" };
    db::finish(&mut cx.tx, a.id, state).await?;
    if let Some(id) = a.bill_id {
        if !applied
            && db::bill_attempt(&mut cx.tx, id)
                .await?
                .is_some_and(|active| active.id == a.id)
            && let Some(b) = store::get_bill(&mut cx.tx, id).await?
            && b.state == payvy_domain::bills::State::Open
        {
            store::unrelease_bill(&mut cx.tx, id).await?;
        }
        cx.emit(
            if applied {
                "card.funded"
            } else {
                "card.funding_failed"
            },
            id,
            json!({"attempt_id":a.id,"vendor_card_id":a.vendor_card_id,"limit_cents":a.new_target}),
        )
        .await?;
    }
    if applied {
        cx.emit(
            "card.limit_set",
            a.vendor_card_id,
            json!({"attempt_id":a.id,"old_cents":a.old_target,"limit_cents":a.new_target}),
        )
        .await?;
    }
    Ok(())
}

/// The card's own connection, while it is live (#242).
async fn client(cx: &mut Cx<'_>, k: &VendorCard) -> Result<payvy_pay::Mercury, CommandError> {
    let Some(c) = store::live_paying_connection_by_id(&mut cx.tx, k.connection_id).await? else {
        return Err(CommandError::Conflict(
            "The card's Mercury connection changed".into(),
        ));
    };
    bank::mercury(cx, &c, Capability::Cards)
}

/// Inspect the bank and reconcile earlier unknown results. An observed no-op
/// can acknowledge a release without sending another limit instruction.
async fn prepare(
    cx: &mut Cx<'_>,
    id: Uuid,
    change: Change,
    result: &mut Value,
) -> Result<Option<db::Attempt>, CommandError> {
    let (bill_id, purpose) = match change {
        Change::Release {
            bill_id,
            automatic: true,
        } => (Some(bill_id), "auto_release"),
        Change::Release {
            bill_id,
            automatic: false,
        } => (Some(bill_id), "release"),
        Change::Convert(_) => (None, "mode_change"),
        Change::Reconcile | Change::Sync(_) => (None, "reconcile"),
    };
    let k = managed(cx, id).await?;
    let bank = client(cx, &k).await?;
    let converting = matches!(change, Change::Convert(_));
    let pending = db::pending(&mut cx.tx, id).await?;
    for a in &pending {
        if !db::claim(&mut cx.tx, a.id).await? {
            // The boundary worker and a manual sync can observe the same expiry.
            // The sender already owns this exact limit. Let it finish without
            // holding its payment lock or mistaking its pending POST for refusal.
            if matches!(change, Change::Sync(_))
                && target(cx, id).await?.limit_cents == a.new_target
            {
                result["card_reconcile_pending"] = json!(true);
                return Ok(None);
            }
            return Err(CommandError::Conflict(
                "A card limit update is in progress. Try again when it finishes.".into(),
            ));
        }
    }
    let last = db::latest_applied(&mut cx.tx, id).await?;
    let snapshot = match change {
        // A pre-lock read can confirm a no-op. Never use it to settle an
        // uncertain POST or authorize a change that raced the feed.
        Change::Sync(Err(e)) => Err(e),
        Change::Sync(Ok(limit))
            if pending.is_empty()
                && last == Some(limit.amount_cents)
                && limit == yearly(target(cx, id).await?.limit_cents)
                && db::latest_state(&mut cx.tx, id).await?.as_deref() == Some("applied") =>
        {
            return Ok(None);
        }
        Change::Convert(before) => Ok(before),
        _ => bank.get_card(&k.card_id).await.map(|c| c.limit),
    };
    let observed = match snapshot {
        Ok(limit) => limit,
        Err(e) if bill_id.is_some() => {
            let id = bill_id.expect("release attempt");
            if purpose == "auto_release" {
                store::unrelease_bill(&mut cx.tx, id).await?;
                cx.emit("card.funding_failed",id,json!({"vendor_card_id":k.id,"reason":"Mercury could not confirm the current limit"})).await?;
                return Ok(None);
            }
            return Err(e.into());
        }
        Err(_) => {
            if pending.is_empty()
                && let Some(old) = last
            {
                let wanted = target(cx, id).await?.limit_cents;
                if wanted != old {
                    let a = db::Attempt {
                        id: Uuid::new_v4(),
                        vendor_card_id: id,
                        bill_id: None,
                        old_target: old,
                        new_target: wanted,
                        state: "unknown".into(),
                        purpose: "reconcile".into(),
                        created_at: cx.now,
                    };
                    db::record(&mut cx.tx, cx.org, &a, "yearly", &cx.actor.name).await?;
                }
            }
            result["card_reconcile_pending"] = json!(true);
            return Ok(None);
        }
    };
    if pending.is_empty() && last.is_some_and(|v| observed != yearly(v)) {
        let expected_cents = target(cx, id).await?.limit_cents;
        // Only the interval differs, at the expected amount, on a daily
        // limit: that is the planned move to yearly, not drift.
        if observed.interval == Interval::Daily && observed.amount_cents == expected_cents {
            cx.emit(
                "card.limit_converted",
                id,
                json!({"observed":observed,"previous_target_cents":last,"target_cents":expected_cents,"from_interval":"daily","to_interval":"yearly"}),
            )
            .await?;
        } else {
            cx.emit(
                "card.limit_drift",
                id,
                json!({"observed":observed,"previous_target_cents":last,"target_cents":expected_cents}),
            )
            .await?;
        }
    }
    for a in pending {
        finish(cx, &a, observed == yearly(a.new_target)).await?;
    }
    let wanted = target(cx, id).await?.limit_cents;
    if bill_id.is_none()
        && !converting
        && last == Some(wanted)
        && observed == yearly(wanted)
        && db::latest_state(&mut cx.tx, id).await?.as_deref() == Some("applied")
    {
        return Ok(None);
    }
    // An entitlement lapse never stops lowering. Reconciliation preserves
    // the bank's lower limit until the company can fund again.
    if wanted > observed.amount_cents && cx.require(Need::Payments).await.is_err() {
        if bill_id.is_some() {
            return Err(CommandError::NotEntitled(Need::Payments.refusal()));
        }
        return Ok(None);
    }
    let a = db::Attempt {
        id: Uuid::new_v4(),
        vendor_card_id: id,
        bill_id,
        purpose: purpose.into(),
        old_target: observed.amount_cents,
        new_target: wanted,
        state: "unknown".into(),
        created_at: cx.now,
    };
    let interval = serde_json::to_value(observed.interval).map_err(anyhow::Error::from)?;
    db::record(
        &mut cx.tx,
        cx.org,
        &a,
        interval.as_str().unwrap_or("yearly"),
        &cx.actor.name,
    )
    .await?;
    if observed == yearly(wanted) {
        finish(cx, &a, true).await?;
        Ok(None)
    } else {
        Ok(Some(a))
    }
}

/// Apply only a still-current checkpoint. The bank receives an absolute limit.
async fn apply(cx: &mut Cx<'_>, a: &db::Attempt) -> Result<(), CommandError> {
    if !db::pending(&mut cx.tx, a.vendor_card_id)
        .await?
        .iter()
        .any(|p| p.id == a.id)
    {
        return Ok(());
    }
    let k = managed(cx, a.vendor_card_id).await?;
    let bank = client(cx, &k).await?;
    let Ok(current) = bank.get_card(&k.card_id).await else {
        return Ok(());
    };
    if target(cx, k.id).await?.limit_cents != a.new_target {
        finish(cx, a, false).await?;
        return Ok(());
    }
    if let Some(id) = a.bill_id
        && let Some(bill) = store::get_bill(&mut cx.tx, id).await?
        && (db::card_for_release(&mut cx.tx, id).await? != Some(k.id)
            || release_checks(cx, &bill, a.purpose == "auto_release")
                .await
                .is_err())
    {
        finish(cx, a, false).await?;
        return Ok(());
    }
    let desired = yearly(a.new_target);
    if current.limit == desired {
        finish(cx, a, true).await?;
        return Ok(());
    }
    if desired.amount_cents > current.limit.amount_cents
        && cx.require(Need::Payments).await.is_err()
    {
        finish(cx, a, false).await?;
        return Ok(());
    }
    match bank.set_card_limit(&k.card_id, desired).await {
        Ok(_) => finish(cx, a, true).await?,
        Err(BankError::Unclear(_)) => (),
        Err(_) => finish(cx, a, false).await?,
    }
    Ok(())
}

/// Stage changes only once the complete business command has succeeded.
pub(crate) async fn flush(cx: &mut Cx<'_>, result: &mut Value) -> Result<(), CommandError> {
    if cx.card_updates.is_empty() || cx.preview {
        return Ok(());
    }
    funded::lock(cx).await?;
    let mut staged = Vec::new();
    for (id, change) in std::mem::take(&mut cx.card_updates) {
        // A sync or reconcile touches many cards: one card whose start
        // at following bills is not recorded must not stop the others.
        // Skip only that card's limit change; the reason is surfaced
        // on the card itself (see `described_card`) and listed here.
        // A release or mode change for that one card still fails.
        let skippable = matches!(change, Change::Sync(_) | Change::Reconcile);
        match prepare(cx, id, change, result).await {
            Ok(Some(attempt)) => staged.push(attempt),
            Ok(None) => {}
            Err(e) if skippable && e.to_string() == MISSING_PER_BILL_SINCE => {
                let skipped = result
                    .as_object_mut()
                    .and_then(|o| {
                        o.entry("card_limit_skipped")
                            .or_insert_with(|| json!([]))
                            .as_array_mut()
                    })
                    .map(|skipped| {
                        skipped.push(json!({
                            "vendor_card_id": id,
                            "reason": MISSING_PER_BILL_SINCE,
                        }));
                    });
                if skipped.is_none() {
                    return Err(e);
                }
            }
            Err(e) => return Err(e),
        }
    }
    if !staged.is_empty() {
        let mut next = cx.store.begin(cx.org).await?;
        for a in &staged {
            if !db::claim(&mut next, a.id).await? {
                return Err(CommandError::Conflict(
                    "Another command has claimed the card update".into(),
                ));
            }
        }
        std::mem::replace(&mut cx.tx, next)
            .commit()
            .await
            .map_err(anyhow::Error::from)?;
        funded::lock(cx).await?;
        for attempt in staged {
            apply(cx, &attempt).await?;
        }
    }
    if result["funding"] == "per_bill"
        && let Some(id) = result["card"]["id"]
            .as_str()
            .and_then(|s| Uuid::parse_str(s).ok())
    {
        result["limit_state"] = json!(db::latest_state(&mut cx.tx, id).await?);
    }
    if let Some(id) = result["bill"]["id"]
        .as_str()
        .and_then(|s| Uuid::parse_str(s).ok())
    {
        result["card_funding"] = json!(db::bill_attempt(&mut cx.tx, id).await?);
        if result["card_plan"]["funding"] == "per_bill" {
            let bill = store::get_bill(&mut cx.tx, id)
                .await?
                .ok_or(CommandError::NotFound("bill"))?;
            if bill.released_at.is_none() {
                let detail = bills::get(cx, bills::Get { bill_id: id }).await?;
                result["progress"] = detail["progress"].clone();
                result["can_release"] = detail["can_release"].clone();
                result["next"] = json!("A person must review and release the bill again");
            }
            result["bill"]["released_at"] = json!(bill.released_at);
            result["bill"]["release_by_person"] = json!(bill.release_by_person);
            result["card_plan"]["state"] =
                json!(result["card_funding"]["state"].as_str().unwrap_or("failed"));
        }
    }
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetFunding {
    vendor_card_id: Uuid,
    funding: String,
}
async fn card_to_change(cx: &mut Cx<'_>, input: &SetFunding) -> Result<VendorCard, CommandError> {
    let k = store::cards::vendor_card(&mut cx.tx, input.vendor_card_id)
        .await?
        .filter(|k| k.status == "active")
        .ok_or(CommandError::NotFound("active vendor card"))?;
    if !matches!(input.funding.as_str(), "open" | "per_bill") {
        return Err(CommandError::Invalid("Choose open or per_bill".into()));
    }
    if k.funding == input.funding {
        return Err(CommandError::Conflict(
            "Card funding mode is unchanged".into(),
        ));
    }
    Ok(k)
}

pub async fn set_funding(cx: &mut Cx<'_>, input: SetFunding) -> Result<Value, CommandError> {
    let feed = if input.funding == "per_bill" {
        card_to_change(cx, &input).await?;
        let feed = super::fetch_feed_for_funding(cx, input.vendor_card_id).await?;
        db::lock_mode_change(&mut cx.tx, cx.org).await?;
        feed
    } else {
        None
    };
    funded::lock(cx).await?;
    let k = card_to_change(cx, &input).await?;
    let bank = client(cx, &k).await?;
    let old = bank.get_card(&k.card_id).await?;
    let mut after = old.limit;
    let mut released_bill_count = None;
    let mut released_waiting_cents = None;
    let mut chargeable_cents = None;
    let mut funding_target = None;
    if input.funding == "per_bill" {
        let feed = feed
            .filter(|f| f.connection == k.connection_id && f.links.contains(&k.id))
            .ok_or(CommandError::Conflict(
                "The card link changed. Preview funding again.".into(),
            ))?;
        // Stamp the switch before reading the feed, so charges from
        // before this moment record as prior history and the target
        // below splits spend at the switch.
        db::set_mode(&mut cx.tx, k.id, "per_bill", cx.now).await?;
        super::record_feed(cx, feed).await?;
        // Legacy releases predate the recorded card id. Only adopt a release
        // whose event explicitly identifies this card and whose route still agrees.
        for (id, route) in super::released_routes(cx, k.vendor_id).await? {
            if route == [k.id]
                && store::cards::funding::legacy_release_on(&mut cx.tx, id, &k.last_four).await?
            {
                db::released_to(&mut cx.tx, id, k.id).await?;
            }
        }
        let (target, count) = target_with_count(cx, k.id).await?;
        after = yearly(target.limit_cents);
        released_bill_count = Some(count);
        released_waiting_cents = Some(target.waiting_cents);
        chargeable_cents = Some(target.chargeable_cents);
        funding_target = Some(target);
        if after.amount_cents > 0 {
            cx.require(Need::Payments).await?
        }
        cx.card_updates.insert(k.id, Change::Convert(old.limit));
    } else if !db::pending(&mut cx.tx, k.id).await?.is_empty() {
        return Err(CommandError::Conflict(
            "Reconcile the uncertain card limit before changing its funding mode".into(),
        ));
    }
    db::set_mode(&mut cx.tx, k.id, &input.funding, cx.now).await?;
    cx.emit(
        "card.funding_changed",
        k.id,
        json!({"from":k.funding,"to":input.funding,"before":old.limit,"after":after}),
    )
    .await?;
    let mut card = super::shown(&k);
    card["funding"] = json!(input.funding);
    if input.funding == "per_bill" {
        card["per_bill_since"] = json!(cx.now);
    }
    Ok(
        json!({"card":card,"funding":input.funding,"before":old.limit,"after":after,
              "released_bill_count":released_bill_count,
              "released_waiting_cents":released_waiting_cents,
              "chargeable_cents": chargeable_cents, "target": funding_target}),
    )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WaitDays {
    days: i32,
}
pub async fn wait_settings(cx: &mut Cx<'_>) -> Result<Value, CommandError> {
    Ok(json!({"days":db::wait_days(&mut cx.tx,cx.org).await?}))
}
pub async fn set_wait_days(cx: &mut Cx<'_>, input: WaitDays) -> Result<Value, CommandError> {
    if input.days < 1 {
        return Err(CommandError::Invalid(
            "Enter a positive number of days".into(),
        ));
    }
    if !db::set_wait_days(&mut cx.tx, cx.org, input.days).await? {
        return Err(CommandError::Conflict(
            "The waiting period is unchanged".into(),
        ));
    }
    cx.emit("card.wait_days_changed", cx.org, json!({"days":input.days}))
        .await?;
    wait_settings(cx).await
}
