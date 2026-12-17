//! Cards on file. A vendor that keeps one of the company's cards charges it
//! itself, so Payvy never sends these vendors a payment: a release means
//! "approved for the vendor to charge". Payvy reads the card's charges from
//! the bank, pairs a charge with a bill only when the answer is plain
//! (`payvy_domain::cards::plain_matches`), and marks the bill paid once it
//! is cleared — with the bank's transaction as the reference, never a
//! person's say-so. Everything else waits for a person. Payvy keeps the
//! bank's card id and the last four, never a card number. See docs/cards.md.

pub(super) mod funded;
pub(super) mod limits;

use std::collections::{BTreeSet, HashMap, HashSet};

use chrono::{DateTime, Duration, NaiveDate, Utc};
use payvy_domain::Cents;
use payvy_domain::cards::{
    ChargeStatus, OpenBill, OpenCharge, Resolution, ScopedCard, plain_matches,
    plain_receipt_charge, plain_set_matches, resolve, set_candidates_exceed_bound,
};
use payvy_domain::extraction::{Confidence, Draft, Kind, VendorMatch};
use payvy_pay::cards::{CardClient, CardRoom};
use payvy_pay::{BankError, Card};
use payvy_store::cards::{self as cards, NewVendorCard, SeenCharge, VendorCard};
use payvy_store::{self as store, BankConnection};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use super::provider::{Capability, Provider};
use super::{CommandError, Cx, bank, text};

/// The actor recorded when Payvy pairs a charge with a bill on its own.
pub(super) const MATCHER: &str = "bank";

/// How far back a newly linked card's charges count, unless the person
/// linking it says otherwise.
const DEFAULT_LOOKBACK_DAYS: i64 = 30;

/// The paying bank that holds cards: the named one, else the default when it
/// can, else the first that can (#242). A card on file keeps its own connection.
pub(super) async fn card_connection(
    cx: &mut Cx<'_>,
    connection_id: Option<Uuid>,
) -> Result<BankConnection, CommandError> {
    bank::pick(cx, connection_id, Capability::Cards).await
}

/// Builds the unified card client for `c` by exhaustive match on [`Provider`].
pub(super) async fn card_client(
    cx: &mut Cx<'_>,
    c: &BankConnection,
) -> Result<CardClient, CommandError> {
    match super::provider::require(c, Capability::Cards)? {
        Provider::Mercury => Ok(CardClient::Mercury(bank::mercury(
            cx,
            c,
            Capability::Cards,
        )?)),
        Provider::Airwallex => Ok(CardClient::Airwallex(
            super::airwallex::client(cx, c).await?,
        )),
        p @ (Provider::Rho | Provider::Ramp | Provider::Nacha) => {
            Err(p.unsupported(Capability::Cards))
        }
    }
}

fn card_error(provider: Provider, e: BankError) -> CommandError {
    match (provider, e) {
        (Provider::Mercury, BankError::Unauthorized(m)) => CommandError::Bank(format!(
            "Mercury won't show this token the company's cards ({m}). The token needs permission \
             to read cards; Mercury can't add it to an existing token, so make a new one and \
             reconnect with bank.connect"
        )),
        (Provider::Airwallex, BankError::Unauthorized(m)) => CommandError::Bank(format!(
            "Airwallex refused this key for cards ({m}). The API key needs Issuing: Cardholders \
             Read/Write, Cards Read/Write, and Authorizations and Transactions Read (PAN Tokens \
             and Digital Wallet Tokens are not needed). Replace the key with bank.replace_token"
        )),
        (_, e) => e.into(),
    }
}

async fn fetch_cards(cx: &mut Cx<'_>, c: &BankConnection) -> Result<Vec<Card>, CommandError> {
    let provider = Provider::of(c)?;
    card_client(cx, c)
        .await?
        .list_cards()
        .await
        .map_err(|e| card_error(provider, e))
}

/// What a vendor's card looks like to people and in events.
pub(super) fn shown(k: &VendorCard) -> Value {
    json!({ "id": k.id, "connection_id": k.connection_id, "last_four": k.last_four,
            "nickname": k.nickname, "kind": k.kind,
            "charges_from": k.charges_from, "general": k.general, "funding": k.funding,
            "per_bill_since": k.per_bill_since,
            "linked_by": k.linked_by, "linked_at": k.linked_at })
}

/// A card with the purchase orders it is scoped to, for showing a person.
pub(super) async fn described_card(cx: &mut Cx<'_>, k: &VendorCard) -> Result<Value, CommandError> {
    let pos = cards::card_pos(&mut cx.tx, k.id).await?;
    let mut v = shown(k);
    if let Some(c) = store::get_connection(&mut cx.tx, k.connection_id).await? {
        let provider = Provider::of(&c)?;
        v["provider"] = json!(provider.as_str());
        v["provider_name"] = json!(provider.name());
        v["limit_interval"] = json!(match provider {
            Provider::Mercury => "yearly",
            Provider::Airwallex => "all_time",
            Provider::Rho | Provider::Ramp | Provider::Nacha => "yearly",
        });
    }
    if k.funding == "per_bill" {
        // One card that cannot work out its limit must not fail the
        // whole vendor (or card) read: show the reason on this card
        // and leave its target out, and let the other cards show.
        match limits::target(cx, k.id).await {
            Ok(target) => v["target"] = json!(target),
            Err(e) if e.to_string() == limits::MISSING_PER_BILL_SINCE => {
                v["target"] = json!(null);
                v["limit_error"] = json!(e.to_string());
            }
            Err(e) => return Err(e),
        }
        v["last_limit_cents"] = json!(cards::funding::latest_applied(&mut cx.tx, k.id).await?);
        v["limit_state"] = json!(cards::funding::latest_state(&mut cx.tx, k.id).await?);
        v["limit_pending"] = json!(!cards::funding::pending(&mut cx.tx, k.id).await?.is_empty());
        v["last_drift"] = json!(
            store::list_events_filtered(&mut cx.tx, Some(k.id), &["card.limit_drift".into()], 1)
                .await?
                .first()
        );
        v["last_mismatch"] = json!(
            store::list_events_filtered(&mut cx.tx, Some(k.id), &["card.limit_mismatch".into()], 1)
                .await?
                .first()
        );
    }
    let sites = store::sites::card_scope(&mut cx.tx, k.id).await?;
    v["site_ids"] = json!(sites.iter().map(|(id, _)| id).collect::<Vec<_>>());
    v["sites"] = json!(
        sites
            .iter()
            .map(|(id, name)| json!({"id":id,"name":name}))
            .collect::<Vec<_>>()
    );
    v["pos"] = json!(
        pos.iter()
            .map(|(id, number, address)| json!({
        "po_id": id, "po_number": number, "service_address": address }))
            .collect::<Vec<_>>()
    );
    Ok(v)
}

/// The vendor's active cards on live paying connections. Each card stays
/// tied to the connection that issued or linked it (#242).
async fn live_cards(cx: &mut Cx<'_>, vendor_id: Uuid) -> Result<Vec<VendorCard>, CommandError> {
    if let Some(f) = &cx.bill_inputs {
        return Ok(f.cards.get(&vendor_id).cloned().unwrap_or_default());
    }
    let live: Vec<Uuid> = store::live_paying_connections(&mut cx.tx)
        .await?
        .iter()
        .map(|c| c.id)
        .collect();
    if live.is_empty() {
        return Ok(Vec::new());
    }
    let all = cards::active_vendor_cards(&mut cx.tx, vendor_id).await?;
    Ok(all
        .into_iter()
        .filter(|k| live.contains(&k.connection_id))
        .collect())
}

/// Which card a bill belongs to, resolved live.
#[derive(Debug)]
pub(super) enum Resolved {
    One(Box<VendorCard>),
    Ambiguous(Vec<VendorCard>),
    None,
}

impl Resolved {
    pub(super) fn ids(self) -> Vec<Uuid> {
        match self {
            Self::One(c) => vec![c.id],
            Self::Ambiguous(cs) => cs.into_iter().map(|c| c.id).collect(),
            Self::None => vec![],
        }
    }
}

pub(super) async fn resolve_bill(
    cx: &mut Cx<'_>,
    bill: &store::Bill,
) -> Result<Resolved, CommandError> {
    let live = live_cards(cx, bill.vendor_id).await?;
    if live.is_empty() {
        return Ok(Resolved::None);
    }
    if bill.released_at.is_some()
        && let Some(id) = bill.released_vendor_card_id
        && let Some(card) = live.iter().find(|k| k.id == id && k.funding == "per_bill")
    {
        return Ok(Resolved::One(Box::new(card.clone())));
    }
    let allocs = super::purchase_orders::bill_allocations(cx, bill.id).await?;
    let bill_pos: Vec<Uuid> = {
        let mut seen = Vec::new();
        for a in &allocs {
            if !seen.contains(&a.po_id) {
                seen.push(a.po_id);
            }
        }
        seen
    };
    let mut scoped = Vec::new();
    for k in &live {
        scoped.push(ScopedCard {
            general: k.general,
            site_ids: match &cx.bill_inputs {
                Some(f) => f.card_sites.get(&k.id).cloned().unwrap_or_default(),
                None => store::sites::card_sites(&mut cx.tx, k.id).await?,
            },
            po_ids: match &cx.bill_inputs {
                Some(f) => f.card_pos.get(&k.id).cloned().unwrap_or_default(),
                None => cards::card_po_ids(&mut cx.tx, k.id).await?,
            },
        });
    }
    let mut sites = Vec::new();
    if scoped.iter().any(|c| !c.site_ids.is_empty()) {
        for id in &bill_pos {
            sites.push(
                super::purchase_orders::bill_po(cx, *id)
                    .await?
                    .and_then(|p| p.site_id),
            );
        }
    }
    Ok(match resolve(&scoped, &bill_pos, &sites) {
        Resolution::One(i) => Resolved::One(Box::new(live[i].clone())),
        Resolution::Ambiguous(ix) => {
            Resolved::Ambiguous(ix.into_iter().map(|i| live[i].clone()).collect())
        }
        Resolution::None => Resolved::None,
    })
}

/// The reason a bill with several cards on its POs waits for a person,
/// naming the cards and the POs, or None when it resolves plainly.
pub(super) async fn card_conflict(
    cx: &mut Cx<'_>,
    bill: &store::Bill,
) -> Result<Option<String>, CommandError> {
    match resolve_bill(cx, bill).await? {
        Resolved::Ambiguous(cards) => {
            let allocs = super::purchase_orders::bill_allocations(cx, bill.id).await?;
            let mut numbers = Vec::new();
            for a in &allocs {
                if let Some(po) = super::purchase_orders::bill_po(cx, a.po_id).await?
                    && !numbers.contains(&po.po_number)
                {
                    numbers.push(po.po_number);
                }
            }
            let names = cards
                .iter()
                .map(|k| format!("••{}", k.last_four))
                .collect::<Vec<_>>()
                .join(" and ");
            Ok(Some(if cards.len() == 1 {
                format!(
                    "card {names} is scoped to one of this bill's sites, and the bill also covers other work ({}); a person decides how each part is paid",
                    numbers.join(", ")
                )
            } else {
                format!(
                    "cards {names} are both scoped to this bill's purchase orders or their sites ({}); a person decides which card the vendor charges",
                    numbers.join(", ")
                )
            }))
        }
        _ => Ok(None),
    }
}

/// The vendor's first card on file at the live paying connection, if
/// it has one. A card linked under a replaced connection doesn't count.
/// (Resolution of which card a bill belongs to is `resolve_bill`.)
pub(super) async fn on_file(
    cx: &mut Cx<'_>,
    vendor_id: Uuid,
) -> Result<Option<VendorCard>, CommandError> {
    Ok(live_cards(cx, vendor_id).await?.into_iter().next())
}

/// What a release of a card vendor's bill does, for its preview and event.
pub(super) fn plan(k: &VendorCard, vendor: &str) -> Value {
    json!({ "card": format!("••{}", k.last_four), "nickname": k.nickname,
            "then": format!("{vendor} charges the card on file; Payvy marks the bill paid when the charge posts") })
}

// ── Reading ─────────────────────────────────────────────────────────────────

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
pub struct ListCards {
    connection_id: Option<Uuid>,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
pub struct Holders {
    connection_id: Option<Uuid>,
    include_accounts: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateCardholder {
    connection_id: Option<Uuid>,
    email: String,
}

pub async fn card_holders(cx: &mut Cx<'_>, input: Holders) -> Result<Value, CommandError> {
    let c = card_connection(cx, input.connection_id).await?;
    let provider = Provider::of(&c)?;
    match provider {
        Provider::Mercury => {
            let client = bank::mercury(cx, &c, Capability::Cards)?;
            let holders = client.list_card_holders().await?;
            let mut out = json!({
                "provider": provider.as_str(),
                "connection_id": c.id,
                "holders": holders,
            });
            if input.include_accounts {
                out["checking_accounts"] = json!(client.card_checking_accounts().await?);
            }
            Ok(out)
        }
        Provider::Airwallex => {
            let client = super::airwallex::client(cx, &c).await?;
            let all = client
                .list_cardholders()
                .await
                .map_err(|e| card_error(provider, e))?;
            let ready: Vec<_> = all.into_iter().filter(|h| h.is_ready_delegate()).collect();
            let stored = store::airwallex::get(&mut cx.tx, c.id)
                .await?
                .and_then(|d| d.delegate_cardholder_id);
            let delegate_cardholder_id = stored
                .filter(|id| ready.iter().any(|h| &h.cardholder_id == id))
                .or_else(|| ready.first().map(|h| h.cardholder_id.clone()));
            Ok(json!({
                "provider": provider.as_str(),
                "connection_id": c.id,
                "holders": ready,
                "delegate_cardholder_id": delegate_cardholder_id,
            }))
        }
        p @ (Provider::Rho | Provider::Ramp | Provider::Nacha) => {
            Err(p.unsupported(Capability::Cards))
        }
    }
}

/// Person-only: finds an existing READY DELEGATE cardholder on the Airwallex
/// connection, or creates one. Stores only its cardholder id.
pub async fn create_cardholder(
    cx: &mut Cx<'_>,
    input: CreateCardholder,
) -> Result<Value, CommandError> {
    let email = input.email.trim();
    if email.is_empty() || !email.contains('@') {
        return Err(CommandError::Invalid(
            "Enter a valid email address for the delegate cardholder".into(),
        ));
    }
    let c = bank::pick_kind(
        cx,
        input.connection_id,
        Capability::Cards,
        Some(Provider::Airwallex),
    )
    .await?;
    let provider = Provider::of(&c)?;
    match provider {
        Provider::Airwallex => {}
        p @ (Provider::Mercury | Provider::Rho | Provider::Ramp | Provider::Nacha) => {
            return Err(CommandError::Conflict(format!(
                "Creating a delegate cardholder is only used for Airwallex, not {}",
                p.name()
            )));
        }
    }
    let client = super::airwallex::client(cx, &c).await?;
    let existing = client
        .list_cardholders()
        .await
        .map_err(|e| card_error(provider, e))?;
    let stored = store::airwallex::get(&mut cx.tx, c.id)
        .await?
        .and_then(|d| d.delegate_cardholder_id);
    if let Some(id) = &stored
        && existing
            .iter()
            .any(|h| &h.cardholder_id == id && h.is_ready_delegate())
    {
        return Err(CommandError::Conflict(
            "This Airwallex connection already has a READY DELEGATE cardholder configured".into(),
        ));
    }
    let (holder, reused) = if let Some(found) = existing.into_iter().find(|h| h.is_ready_delegate())
    {
        (found, true)
    } else {
        let created = client
            .create_delegate_cardholder(email)
            .await
            .map_err(|e| card_error(provider, e))?;
        (created, false)
    };
    store::lock_bank(&mut cx.tx, cx.org).await?;
    if store::live_paying_connection_by_id(&mut cx.tx, c.id)
        .await?
        .is_none()
    {
        return Err(CommandError::Conflict(
            "The Airwallex connection changed meanwhile; try again".into(),
        ));
    }
    store::airwallex::set_delegate_cardholder(&mut cx.tx, c.id, &holder.cardholder_id).await?;
    cx.emit(
        if reused {
            "bank.cardholder_configured"
        } else {
            "bank.cardholder_created"
        },
        c.id,
        json!({
            "connection_id": c.id,
            "cardholder_id": holder.cardholder_id,
            "status": holder.status,
            "reused": reused,
        }),
    )
    .await?;
    Ok(json!({
        "connection_id": c.id,
        "cardholder_id": holder.cardholder_id,
        "status": holder.status,
        "reused": reused,
    }))
}

/// The company's cards at the connected bank, and which vendor each is on
/// file with.
pub async fn list_cards(cx: &mut Cx<'_>, input: ListCards) -> Result<Value, CommandError> {
    let c = card_connection(cx, input.connection_id).await?;
    let provider = Provider::of(&c)?;
    let found = fetch_cards(cx, &c).await?;
    let linked = cards::vendor_cards_at(&mut cx.tx, c.id).await?;
    let mut out = Vec::new();
    for card in found {
        let mut v = json!(card);
        if let Some(k) = linked.iter().find(|k| k.card_id == card.id) {
            let vendor = store::get_vendor(&mut cx.tx, k.vendor_id).await?;
            v["on_file_with"] = json!({ "vendor_id": k.vendor_id,
                                        "vendor_name": vendor.map(|v| v.name) });
        }
        out.push(v);
    }
    Ok(json!({
        "connection_id": c.id,
        "provider": provider.as_str(),
        "provider_name": provider.name(),
        "account_name": c.account_name,
        "cards": out,
    }))
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
pub struct ListCharges {
    vendor_id: Option<Uuid>,
    open: bool,
    limit: Option<i64>,
}

pub async fn list_charges(cx: &mut Cx<'_>, input: ListCharges) -> Result<Value, CommandError> {
    let limit = input.limit.unwrap_or(100).clamp(1, 500);
    let charges = cards::list_charges(&mut cx.tx, input.vendor_id, input.open, limit).await?;
    Ok(json!({ "charges": described_charges(cx, charges).await? }))
}

/// Describes a list of charges, noting when an unmatched posted charge was
/// left for a person because its card had too many open released bills to
/// search subsets automatically.
pub(super) async fn described_charges(
    cx: &mut Cx<'_>,
    list: Vec<cards::CardCharge>,
) -> Result<Vec<Value>, CommandError> {
    // Cache per-vendor released candidate bills resolved by card only when needed.
    let mut per_vendor_card: HashMap<(Uuid, Uuid), Vec<OpenBill>> = HashMap::new();
    let mut loaded_vendors: HashSet<Uuid> = HashSet::new();
    let mut out = Vec::with_capacity(list.len());
    for c in list {
        let too_many = if c.status == "posted" && c.dismissed_at.is_none() && !c.is_matched() {
            if loaded_vendors.insert(c.vendor_id) {
                let open = cards::bills_awaiting_a_charge(&mut cx.tx, c.vendor_id).await?;
                for (bill_id, amount_cents, invoice_date, released) in open {
                    if !released {
                        continue;
                    }
                    let Some(bill) = store::get_bill(&mut cx.tx, bill_id).await? else {
                        continue;
                    };
                    if let Resolved::One(k) = resolve_bill(cx, &bill).await? {
                        let payable = super::bills::payable(cx, bill_id, amount_cents)
                            .await?
                            .payable_cents;
                        per_vendor_card
                            .entry((c.vendor_id, k.id))
                            .or_default()
                            .push(OpenBill {
                                amount_cents: payable,
                                invoice_date,
                            });
                    }
                }
            }
            per_vendor_card
                .get(&(c.vendor_id, c.vendor_card_id))
                .is_some_and(|bills| {
                    set_candidates_exceed_bound(
                        &OpenCharge {
                            amount_cents: c.amount_cents,
                            charged_on: cx.date_of(c.charged_at),
                        },
                        bills,
                    )
                })
        } else {
            false
        };
        out.push(described_with_hint(c, too_many));
    }
    Ok(out)
}

/// A charge, with what is left for a person to do about it.
pub(super) fn described(c: cards::CardCharge) -> Value {
    described_with_hint(c, false)
}

fn described_with_hint(c: cards::CardCharge, too_many_candidates: bool) -> Value {
    let needs = if c.status == "reversed" || c.dismissed_at.is_some() {
        None
    } else if !c.is_matched() {
        Some(if c.status == "pending" {
            "pending at the bank; matched once it posts"
        } else if too_many_candidates {
            "too many open released bills on this card to match automatically: match it to its bills, or dismiss it"
        } else {
            "pays no bill Payvy can tell: match it to a bill, or dismiss it"
        })
    } else if c.has_open_bills() {
        Some(if c.bills.len() == 1 {
            "charged before the bill was released: the bill is marked paid once it is released"
        } else {
            "charged before all of its bills were released: each bill is marked paid once it is released"
        })
    } else {
        None
    };
    let mut v = json!(c);
    v["needs"] = json!(needs);
    v
}

// ── Linking ─────────────────────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Link {
    vendor_id: Uuid,
    connection_id: Option<Uuid>,
    card_id: String,
    issue_attempt_id: Option<Uuid>,
    charges_from: Option<NaiveDate>,
    reason: Option<String>,
    /// Purchase orders this card is scoped to. Without them the card is
    /// the vendor's general card and replaces the previous one.
    po_ids: Option<Vec<Uuid>>,
    site_ids: Option<Vec<Uuid>>,
}

/// The POs named for a card scope: all of this vendor's, or a refusal.
async fn scoped_pos(
    cx: &mut Cx<'_>,
    vendor: &store::Vendor,
    po_ids: &[Uuid],
) -> Result<Vec<store::purchase_orders::PurchaseOrder>, CommandError> {
    let mut out = Vec::new();
    for id in po_ids {
        let po = store::purchase_orders::get_po(&mut cx.tx, *id)
            .await?
            .ok_or(CommandError::NotFound("purchase order"))?;
        if po.vendor_id != vendor.id {
            return Err(CommandError::Invalid(format!(
                "purchase order {} belongs to another vendor; a card can only be scoped to {}'s own purchase orders",
                po.po_number, vendor.name
            )));
        }
        out.push(po);
    }
    Ok(out)
}

pub async fn link(cx: &mut Cx<'_>, input: Link) -> Result<Value, CommandError> {
    let vendor = store::get_vendor(&mut cx.tx, input.vendor_id)
        .await?
        .ok_or(CommandError::NotFound("vendor"))?;
    let connection_id = match (input.connection_id, input.issue_attempt_id) {
        (Some(id), _) => Some(id),
        (None, Some(attempt_id)) => cards::pending_issue_by_id(&mut cx.tx, attempt_id, vendor.id)
            .await?
            .map(|(cid, _)| cid),
        (None, None) => None,
    };
    let c = card_connection(cx, connection_id).await?;
    // Ask the bank first, then take the lock and check nothing moved.
    let card = fetch_cards(cx, &c)
        .await?
        .into_iter()
        .find(|k| k.id == input.card_id)
        .ok_or(CommandError::NotFound("card at the connected bank"))?;
    if let Some(id) = input.issue_attempt_id {
        if input.charges_from.is_some() || input.po_ids.is_some() || input.site_ids.is_some() {
            return Err(CommandError::Invalid(
                "Recover the card using its original scope.".into(),
            ));
        }
        return funded::recover(cx, id, &vendor, &c, card.id.as_str()).await;
    }
    link_known(cx, input, &vendor, &c, &card, "open").await
}

async fn link_known(
    cx: &mut Cx<'_>,
    input: Link,
    vendor: &store::Vendor,
    c: &BankConnection,
    card: &Card,
    funding: &str,
) -> Result<Value, CommandError> {
    if !matches!(card.status.as_str(), "active" | "frozen") {
        return Err(CommandError::Conflict(format!(
            "card ••{} is {}; a vendor can't charge it",
            card.last_four, card.status
        )));
    }
    store::purchase_orders::lock_outside_payments(&mut cx.tx, cx.org).await?;
    store::lock_bank(&mut cx.tx, cx.org).await?;
    if funding == "open"
        && let Some((id, _)) = cards::pending_issue(&mut cx.tx, vendor.id, c.id).await?
    {
        let bank_name = Provider::of(c)?.name();
        return Err(CommandError::Conflict(format!(
            "Card issuance is uncertain. Select the issued card in {bank_name} and recover it with issue_attempt_id {id}."
        )));
    }
    if store::live_paying_connection_by_id(&mut cx.tx, c.id)
        .await?
        .is_none()
    {
        return Err(CommandError::Conflict(
            "the bank connection changed meanwhile; try again".into(),
        ));
    }
    if let Some(other) = cards::vendor_card_by_card(&mut cx.tx, c.id, &card.id).await?
        && other.vendor_id != vendor.id
    {
        let name = store::get_vendor(&mut cx.tx, other.vendor_id)
            .await?
            .map(|v| v.name)
            .unwrap_or_default();
        return Err(CommandError::Conflict(format!(
            "card ••{} is already on file with {name}; one card can't say which vendor a charge paid. \
             Remove it there first, or give this vendor its own card",
            card.last_four
        )));
    }
    let po_ids: Vec<Uuid> = {
        let mut v: Vec<Uuid> = input.po_ids.clone().unwrap_or_default();
        v.sort();
        v.dedup();
        v
    };
    let mut site_ids = input.site_ids.unwrap_or_default();
    site_ids.sort();
    site_ids.dedup();
    if !site_ids.is_empty() && !po_ids.is_empty() {
        return Err(CommandError::Invalid(
            "choose either purchase orders or sites for the card".into(),
        ));
    }
    validate_sites(cx, vendor.id, None, &site_ids).await?;
    let released = if site_ids.is_empty() && funding != "per_bill" {
        None
    } else {
        Some(released_routes(cx, vendor.id).await?)
    };
    let scoped = !po_ids.is_empty() || !site_ids.is_empty();
    if scoped {
        for po in scoped_pos(cx, vendor, &po_ids).await? {
            if let Some(holder) = cards::card_for_po(&mut cx.tx, po.id).await? {
                return Err(CommandError::Conflict(format!(
                    "purchase order {} already has card ••{} on file; a purchase order has one card",
                    po.po_number, holder.last_four
                )));
            }
        }
    }
    let previous = if scoped {
        None
    } else {
        if let Some(existing) = cards::vendor_card_by_card(&mut cx.tx, c.id, &card.id).await?
            && existing.vendor_id == vendor.id
        {
            return Err(CommandError::Conflict(format!(
                "card ••{} is already on file with {}",
                card.last_four, vendor.name
            )));
        }
        cards::general_vendor_card(&mut cx.tx, vendor.id).await?
    };
    if let Some(p) = &previous
        && p.card_id == card.id
        && p.connection_id == c.id
    {
        return Err(CommandError::Conflict(format!(
            "card ••{} is already on file with {}",
            card.last_four, vendor.name
        )));
    }
    if scoped
        && let Some(existing) = cards::vendor_card_by_card(&mut cx.tx, c.id, &card.id).await?
        && existing.vendor_id == vendor.id
    {
        return Err(CommandError::Conflict(format!(
            "card ••{} is already on file with {}",
            card.last_four, vendor.name
        )));
    }
    let today = cx.today();
    let charges_from = input
        .charges_from
        .unwrap_or(today - Duration::days(DEFAULT_LOOKBACK_DAYS));
    if charges_from > today {
        return Err(CommandError::Invalid(
            "charges_from can't be in the future".into(),
        ));
    }
    if let Some(p) = &previous {
        if p.funding == "per_bill" {
            return Err(CommandError::Conflict(
                "Confirm a return to bank-managed funding before replacing this card".into(),
            ));
        }
        cards::remove_vendor_card(&mut cx.tx, p.id, &cx.actor.name, cx.now).await?;
    }
    let reason = text(input.reason);
    let linked = cards::insert_vendor_card(
        &mut cx.tx,
        cx.org,
        &NewVendorCard {
            vendor_id: vendor.id,
            connection_id: c.id,
            card_id: &card.id,
            last_four: &card.last_four,
            nickname: card.nickname.as_deref(),
            kind: &card.kind,
            charges_from,
            general: !scoped,
            funding,
            per_bill_since: if funding == "per_bill" {
                Some(cx.now)
            } else {
                None
            },
            reason: reason.as_deref(),
            linked_by: &cx.actor.name,
            linked_at: cx.now,
        },
    )
    .await?;
    if !site_ids.is_empty() {
        cards::set_card_sites(&mut cx.tx, cx.org, linked.id, &site_ids).await?;
    } else if scoped {
        cards::set_card_pos(&mut cx.tx, cx.org, linked.id, &po_ids).await?;
    }
    if let Some(before) = released
        && before != released_routes(cx, vendor.id).await?
    {
        return Err(CommandError::Conflict(
            "this site scope would change the payment route of a released, unpaid bill".into(),
        ));
    }
    // A card on file is used before any bank transfer, whichever bank.
    let payee = store::active_payees(&mut cx.tx, vendor.id)
        .await?
        .into_iter()
        .next();
    cx.emit(
        "vendor.card_linked",
        vendor.id,
        json!({ "vendor_id": vendor.id, "card": shown(&linked), "reason": reason,
                "general": !scoped, "po_ids": po_ids,"site_ids":site_ids,
                "replaced": previous.as_ref().map(shown),
                "transfers_stop": payee.is_some() }),
    )
    .await?;
    Ok(json!({
        "card": shown(&linked),
        "note": format!(
            "{} charges card ••{} itself. Releasing its bills sends no payment{}; Payvy reads the card's \
             charges from {} on and marks a bill paid when one plainly pays it.",
            vendor.name, linked.last_four,
            if payee.is_some() { " (its payee is no longer used while the card is on file)" } else { "" },
            charges_from,
        ),
    }))
}

async fn released_routes(
    cx: &mut Cx<'_>,
    vendor: Uuid,
) -> Result<Vec<(Uuid, Vec<Uuid>)>, CommandError> {
    let mut routes = Vec::new();
    for bill in store::released_unpaid_bills(&mut cx.tx)
        .await?
        .into_iter()
        .filter(|b| b.vendor_id == vendor)
    {
        routes.push((bill.id, resolve_bill(cx, &bill).await?.ids()));
    }
    Ok(routes)
}

/// Refuse while an open bill that resolves to this card is released
/// and not yet paid: changing the card under it would change what the
/// release meant.
async fn ensure_no_released_unpaid(cx: &mut Cx<'_>, card: &VendorCard) -> Result<(), CommandError> {
    let bills = store::released_unpaid_bills(&mut cx.tx).await?;
    let mut held = Vec::new();
    for bill in bills.iter().filter(|b| b.vendor_id == card.vendor_id) {
        if let Resolved::One(k) = resolve_bill(cx, bill).await?
            && k.id == card.id
            && super::bills::evaluated_status_name(cx, bill).await? == "released"
        {
            held.push(bill.invoice_number.clone());
        }
    }
    if !held.is_empty() {
        return Err(CommandError::Conflict(format!(
            "card ••{} is the card for released bills {} that aren't paid yet; wait until they are paid, or match their charges first",
            card.last_four,
            held.join(", ")
        )));
    }
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Unlink {
    vendor_id: Uuid,
    reason: String,
    /// Which card, when the vendor has several. Without it, the input
    /// works as before when the vendor has exactly one card.
    vendor_card_id: Option<Uuid>,
}

pub async fn unlink(cx: &mut Cx<'_>, input: Unlink) -> Result<Value, CommandError> {
    let reason = text(Some(input.reason))
        .ok_or_else(|| CommandError::Invalid("reason can't be empty".into()))?;
    store::purchase_orders::lock_outside_payments(&mut cx.tx, cx.org).await?;
    store::lock_bank(&mut cx.tx, cx.org).await?;
    let all = cards::active_vendor_cards(&mut cx.tx, input.vendor_id).await?;
    let k = match input.vendor_card_id {
        Some(id) => all
            .iter()
            .find(|k| k.id == id)
            .ok_or(CommandError::NotFound("card on file for this vendor"))?,
        None if all.len() == 1 => &all[0],
        None if all.is_empty() => {
            return Err(CommandError::NotFound("card on file for this vendor"));
        }
        None => {
            return Err(CommandError::Conflict(format!(
                "this vendor has {} cards on file; name the one to remove with vendor_card_id",
                all.len()
            )));
        }
    }
    .clone();
    ensure_no_released_unpaid(cx, &k).await?;
    if k.funding == "per_bill" {
        return Err(CommandError::Conflict(
            "Confirm a return to bank-managed funding before unlinking this card".into(),
        ));
    }
    let old_sites = store::sites::card_sites(&mut cx.tx, k.id).await?;
    let old_pos = cards::card_po_ids(&mut cx.tx, k.id).await?;
    cards::remove_vendor_card(&mut cx.tx, k.id, &cx.actor.name, cx.now).await?;
    cx.emit(
        "vendor.card_removed",
        k.vendor_id,
        json!({ "vendor_id": k.vendor_id, "card": shown(&k), "reason": reason,
                "from": { "general": k.general, "po_ids": old_pos,"site_ids":old_sites }, "to": null }),
    )
    .await?;
    Ok(json!({ "removed": shown(&k),
               "note": "Charges already seen stay. Releasing this vendor's bills pays its payee again, if it has one." }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetPos {
    vendor_card_id: Uuid,
    po_ids: Vec<Uuid>,
}

/// Change which purchase orders a card is scoped to. An empty list
/// makes it the vendor's general card (refused when another general
/// card is active); a non-empty list scopes it to those POs.
pub async fn set_pos(cx: &mut Cx<'_>, input: SetPos) -> Result<Value, CommandError> {
    set_scope(cx, input.vendor_card_id, input.po_ids, Vec::new()).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetSites {
    vendor_card_id: Uuid,
    site_ids: Vec<Uuid>,
}

pub async fn set_sites(cx: &mut Cx<'_>, input: SetSites) -> Result<Value, CommandError> {
    set_scope(cx, input.vendor_card_id, Vec::new(), input.site_ids).await
}

async fn validate_sites(
    cx: &mut Cx<'_>,
    vendor: Uuid,
    current: Option<Uuid>,
    ids: &[Uuid],
) -> Result<(), CommandError> {
    for id in ids {
        let s = store::sites::get(&mut cx.tx, *id)
            .await?
            .filter(|s| s.vendor_id == vendor && s.retired_at.is_none())
            .ok_or(CommandError::Invalid(
                "scope a card to live sites of its own vendor".into(),
            ))?;
        let holder = store::sites::card_id(&mut cx.tx, *id).await?;
        if holder.is_some() && holder != current {
            return Err(CommandError::Conflict(format!(
                "{} already has a scoped card",
                s.name
            )));
        }
    }
    Ok(())
}

async fn set_scope(
    cx: &mut Cx<'_>,
    card: Uuid,
    mut po_ids: Vec<Uuid>,
    mut site_ids: Vec<Uuid>,
) -> Result<Value, CommandError> {
    store::purchase_orders::lock_outside_payments(&mut cx.tx, cx.org).await?;
    store::lock_bank(&mut cx.tx, cx.org).await?;
    let k = cards::vendor_card(&mut cx.tx, card)
        .await?
        .filter(|k| k.status == "active")
        .ok_or(CommandError::NotFound("card on file"))?;
    let vendor = store::get_vendor(&mut cx.tx, k.vendor_id)
        .await?
        .ok_or(CommandError::NotFound("vendor"))?;
    ensure_no_released_unpaid(cx, &k).await?;
    let from = json!({ "general": k.general, "po_ids": cards::card_po_ids(&mut cx.tx, k.id).await?, "site_ids":store::sites::card_sites(&mut cx.tx,k.id).await? });
    let check_sites =
        !site_ids.is_empty() || from["site_ids"].as_array().is_some_and(|a| !a.is_empty());
    let released = if check_sites {
        Some(released_routes(cx, vendor.id).await?)
    } else {
        None
    };
    site_ids.sort();
    site_ids.dedup();
    po_ids.sort();
    po_ids.dedup();
    if from["site_ids"] == json!(site_ids)
        && from["po_ids"] == json!(po_ids)
        && k.general == (po_ids.is_empty() && site_ids.is_empty())
    {
        return Err(CommandError::Conflict("card scope is unchanged".into()));
    }
    if !site_ids.is_empty() {
        validate_sites(cx, k.vendor_id, Some(k.id), &site_ids).await?;
        cards::set_card_sites(&mut cx.tx, cx.org, k.id, &site_ids).await?;
    } else if po_ids.is_empty() {
        if let Some(other) = cards::general_vendor_card(&mut cx.tx, k.vendor_id).await?
            && other.id != k.id
        {
            return Err(CommandError::Conflict(format!(
                "card ••{} is already {}'s general card; unlink it first, or scope it to purchase orders",
                other.last_four, vendor.name
            )));
        }
        cards::set_card_general(&mut cx.tx, k.id).await?;
    } else {
        for po in scoped_pos(cx, &vendor, &po_ids).await? {
            if let Some(holder) = cards::card_for_po(&mut cx.tx, po.id).await?
                && holder.id != k.id
            {
                return Err(CommandError::Conflict(format!(
                    "purchase order {} already has card ••{} on file; a purchase order has one card",
                    po.po_number, holder.last_four
                )));
            }
        }
        cards::set_card_pos(&mut cx.tx, cx.org, k.id, &po_ids).await?;
    }
    if let Some(before) = released
        && before != released_routes(cx, vendor.id).await?
    {
        return Err(CommandError::Conflict(
            "this site scope would change the payment route of a released, unpaid bill".into(),
        ));
    }
    let fresh = cards::vendor_card(&mut cx.tx, k.id)
        .await?
        .ok_or(CommandError::NotFound("card on file"))?;
    cx.emit(
        "vendor.card_scope_changed",
        k.vendor_id,
        json!({ "vendor_id": k.vendor_id, "card": shown(&fresh),
                "from": from, "to": { "general": fresh.general, "po_ids": po_ids,"site_ids":site_ids } }),
    )
    .await?;
    Ok(json!({ "card": described_card(cx, &fresh).await? }))
}

// ── Reading charges and matching them ──────────────────────────────────────

fn timestamp(s: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(s)
        .or_else(|_| DateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S%.f%z"))
        .or_else(|_| DateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S%z"))
        .ok()
        .map(|t| t.with_timezone(&Utc))
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
pub struct Sync {
    vendor_card_id: Option<Uuid>,
}

/// Reads the charges on every card on file (or one named card) from the bank,
/// records them, pairs the plain ones with bills and marks cleared bills paid.
/// The payment worker runs it every few minutes as the agent `bank`; anyone
/// may run it to check now.
pub async fn sync(cx: &mut Cx<'_>, input: Sync) -> Result<Value, CommandError> {
    refresh(cx, input.vendor_card_id).await
}

pub(super) struct Feed {
    connection: Uuid,
    provider: Provider,
    links: BTreeSet<Uuid>,
    synced_cards: Vec<Uuid>,
    transactions: Vec<payvy_pay::CardTransaction>,
    versions: HashMap<String, String>,
    limits: HashMap<Uuid, Result<CardRoom, BankError>>,
}

/// One feed per live paying connection that holds cards (#242), each
/// with only its own cards; `only` keeps the one card.
async fn fetch_feeds(
    cx: &mut Cx<'_>,
    only: Option<Uuid>,
    observe_limits: bool,
    window_for: Option<Uuid>,
) -> Result<Vec<Feed>, CommandError> {
    let mut feeds = Vec::new();
    for c in store::live_paying_connections(&mut cx.tx).await? {
        let Ok(provider) = Provider::of(&c) else {
            continue;
        };
        if !provider.can(Capability::Cards) {
            continue;
        }
        let links: Vec<_> = cards::vendor_cards_at(&mut cx.tx, c.id)
            .await?
            .into_iter()
            .filter(|k| only.is_none_or(|id| k.id == id))
            .collect();
        if only.is_some() && links.is_empty() {
            continue;
        }
        let mut feed = Feed {
            connection: c.id,
            provider,
            links: links.iter().map(|k| k.id).collect(),
            synced_cards: Vec::new(),
            transactions: Vec::new(),
            versions: HashMap::new(),
            limits: HashMap::new(),
        };
        if links.is_empty() {
            feeds.push(feed);
            continue;
        }
        let client = card_client(cx, &c).await?;
        match provider {
            Provider::Mercury => {
                // A per-bill card's yearly limit offsets prior spend the bank
                // still counts, so its feed reaches back to the start of the
                // window even when charges_from is nearer. record_feed files
                // that earlier spend as history only. The year is read only for
                // per-bill cards, by card id: reading a year for the whole
                // connection would let one card's history push the bank's
                // ascending, capped pages past another card's recent charges,
                // and a truncation there would drop the newest charges first.
                // Two calls per connection keep each card's window its own.
                let window_start =
                    cx.today() - Duration::days(payvy_domain::cards::FUNDING_WINDOW_DAYS);
                let (long, short): (Vec<_>, Vec<_>) = links
                    .iter()
                    .partition(|k| k.funding == "per_bill" || window_for == Some(k.id));
                for (group, since) in [
                    (
                        long,
                        links
                            .iter()
                            .filter(|k| k.funding == "per_bill" || window_for == Some(k.id))
                            .map(|k| k.charges_from.min(window_start))
                            .min(),
                    ),
                    (
                        short,
                        links
                            .iter()
                            .filter(|k| k.funding != "per_bill" && window_for != Some(k.id))
                            .map(|k| k.charges_from)
                            .min(),
                    ),
                ] {
                    if group.is_empty() {
                        continue;
                    }
                    let Some(since) = since else { continue };
                    let start = cx.start_of_day(since)?;
                    let ids: Vec<_> = group.iter().map(|k| k.card_id.clone()).collect();
                    feed.versions
                        .extend(cards::charge_versions(&mut cx.tx, c.id, &ids, start).await?);
                    // Mercury takes a whole UTC date. record_feed checks the exact local date per card.
                    let since_date = start.format("%Y-%m-%d").to_string();
                    feed.transactions
                        .extend(client.list_transactions(&ids, Some(&since_date)).await?);
                }
            }
            Provider::Airwallex => {
                for k in &links {
                    let since: Option<DateTime<Utc>> = if window_for == Some(k.id)
                        || (k.funding == "per_bill" && k.last_synced_at.is_none())
                    {
                        // ALL_TIME limit counts lifetime spend: read the full card
                        // history on first sync or when enabling per-bill funding.
                        None
                    } else if let Some(last) = k.last_synced_at {
                        let earliest_pending =
                            cards::earliest_pending_charge_at(&mut cx.tx, k.id).await?;
                        let skew_safe = last - Duration::minutes(5);
                        Some(earliest_pending.map_or(skew_safe, |p| p.min(skew_safe)))
                    } else {
                        Some(cx.start_of_day(k.charges_from)?)
                    };
                    let ids = [k.card_id.clone()];
                    feed.versions
                        .extend(cards::charge_versions_opt(&mut cx.tx, c.id, &ids, since).await?);
                    let since_rfc = since.map(|t| t.to_rfc3339());
                    feed.transactions
                        .extend(client.list_transactions(&ids, since_rfc.as_deref()).await?);
                    feed.synced_cards.push(k.id);
                }
            }
            Provider::Rho | Provider::Ramp | Provider::Nacha => continue,
        }
        for k in links
            .iter()
            .filter(|k| observe_limits && k.funding == "per_bill")
        {
            feed.limits.insert(k.id, client.read_room(&k.card_id).await);
        }
        feeds.push(feed);
    }
    Ok(feeds)
}

/// The feed of the connection holding card `only` (or of the first card
/// bank, without one).
async fn fetch_feed(
    cx: &mut Cx<'_>,
    only: Option<Uuid>,
    observe_limits: bool,
) -> Result<Option<Feed>, CommandError> {
    Ok(fetch_feeds(cx, only, observe_limits, None)
        .await?
        .into_iter()
        .next())
}

/// Like `fetch_feed`, but the one card's feed reaches back a full
/// window: a card about to follow bills needs its prior spend recorded.
pub(super) async fn fetch_feed_for_funding(
    cx: &mut Cx<'_>,
    only: Uuid,
) -> Result<Option<Feed>, CommandError> {
    Ok(fetch_feeds(cx, Some(only), false, Some(only))
        .await?
        .into_iter()
        .next())
}

/// A funded release already holds the payment lock and will read the limit
/// under it when staging the release. Only the transactions are needed here.
pub(super) async fn refresh_for_release(cx: &mut Cx<'_>, id: Uuid) -> Result<(), CommandError> {
    let feed = fetch_feed(cx, Some(id), false)
        .await?
        .filter(|f| f.links.contains(&id))
        .ok_or(CommandError::NotFound("linked card"))?;
    store::lock_bank(&mut cx.tx, cx.org).await?;
    record_feed(cx, feed).await?;
    Ok(())
}

/// Reads charges on every live connection that holds cards, each against
/// its own cards, and adds up what was found.
async fn refresh(cx: &mut Cx<'_>, only: Option<Uuid>) -> Result<Value, CommandError> {
    let feeds: Vec<Feed> = fetch_feeds(cx, only, true, None)
        .await?
        .into_iter()
        .filter(|f| !f.links.is_empty())
        .collect();
    if feeds.is_empty() {
        return Ok(if only.is_none() && !any_card_bank(cx).await? {
            json!({ "cards": 0, "note": "no card-issuing bank connection" })
        } else {
            json!({ "cards": 0 })
        });
    }
    cards::funding::lock_payments_if_funded(&mut cx.tx, cx.org).await?;
    store::lock_bank(&mut cx.tx, cx.org).await?;
    let mut total =
        json!({ "cards": 0, "charges_seen": 0, "recorded": 0, "matched": 0, "paid": 0 });
    for feed in feeds {
        let one = record_feed(cx, feed).await?;
        for key in ["cards", "charges_seen", "recorded", "matched", "paid"] {
            total[key] = json!(total[key].as_u64().unwrap_or(0) + one[key].as_u64().unwrap_or(0));
        }
        if let Some(note) = one.get("note") {
            total["note"] = note.clone();
        }
    }
    Ok(total)
}

async fn any_card_bank(cx: &mut Cx<'_>) -> Result<bool, CommandError> {
    Ok(store::live_paying_connections(&mut cx.tx)
        .await?
        .iter()
        .any(|c| Provider::of(c).is_ok_and(|p| p.can(Capability::Cards))))
}

/// Check the original connection and link IDs under the bank lock. Even a new
/// link to the same bank card must wait for its own feed.
async fn record_feed(cx: &mut Cx<'_>, mut feed: Feed) -> Result<Value, CommandError> {
    if store::live_paying_connection_by_id(&mut cx.tx, feed.connection)
        .await?
        .is_none()
    {
        return Ok(json!({ "cards": 0, "note": "bank connection changed" }));
    }
    let links: HashMap<String, VendorCard> = cards::vendor_cards_at(&mut cx.tx, feed.connection)
        .await?
        .into_iter()
        .filter(|k| feed.links.contains(&k.id))
        .map(|k| (k.card_id.clone(), k))
        .collect();
    for k in links.values().filter(|k| k.funding == "per_bill") {
        // A card converted after the read needs a fresh limit observation.
        let change = feed
            .limits
            .remove(&k.id)
            .map(limits::Change::Sync)
            .unwrap_or_default();
        cx.card_updates.insert(k.id, change);
    }
    let seen = feed.transactions;
    let mut recorded = 0;
    let mut vendors = BTreeSet::new();
    for t in &seen {
        // Charges pay bills; a refund (credit) pays none, but on a
        // per-bill card it is recorded history-only with a negative
        // amount so the yearly limit can subtract it from its offsets.
        let Some(k) = links.get(&t.card_id) else {
            continue;
        };
        let is_refund = t.amount_cents > 0;
        if t.amount_cents == 0 || (is_refund && k.funding != "per_bill") {
            continue;
        }
        let Some(charged_at) = timestamp(&t.created_at) else {
            continue;
        };
        // Before the day a person said to count charges from, spend is
        // history Payvy leaves alone — except prior spend a per-bill
        // card's limit must offset while the bank still counts it
        // (365-day window on Mercury, lifetime on Airwallex ALL_TIME).
        // That is recorded as history only, never matched or shown.
        let counts_as_prior = match feed.provider {
            Provider::Mercury => {
                charged_at > cx.now - Duration::days(payvy_domain::cards::FUNDING_WINDOW_DAYS)
            }
            Provider::Airwallex => true,
            Provider::Rho | Provider::Ramp | Provider::Nacha => false,
        };
        let history_only = is_refund
            || (cx.date_of(charged_at) < k.charges_from
                && k.funding == "per_bill"
                && k.per_bill_since.is_some_and(|since| charged_at < since)
                && counts_as_prior);
        if cx.date_of(charged_at) < k.charges_from && !history_only {
            continue;
        }
        let Some(status) = (match feed.provider {
            Provider::Mercury => Some(ChargeStatus::from_mercury(&t.status)),
            Provider::Airwallex => ChargeStatus::from_airwallex(&t.status),
            Provider::Rho | Provider::Ramp | Provider::Nacha => None,
        }) else {
            continue;
        };
        if !history_only {
            vendors.insert(k.vendor_id);
        }
        let Some((id, before)) = cards::record_charge(
            &mut cx.tx,
            cx.org,
            &SeenCharge {
                connection_id: feed.connection,
                vendor_card_id: k.id,
                vendor_id: k.vendor_id,
                transaction_id: &t.id,
                amount_cents: -t.amount_cents,
                status: status.as_str(),
                counterparty: t.counterparty.as_deref(),
                charged_at,
                posted_at: t.posted_at.as_deref().and_then(timestamp),
                link: t.link.as_deref(),
                history_only,
            },
            cx.now,
            feed.versions.get(&t.id).map(String::as_str),
        )
        .await?
        else {
            continue;
        };
        let previous_status = before.as_ref().map(|(s, _)| s.as_str());
        let amount_changed = k.funding == "per_bill"
            && before
                .as_ref()
                .is_some_and(|(_, cents)| *cents != -t.amount_cents);
        if previous_status == Some(status.as_str()) && !amount_changed {
            continue;
        }
        if history_only {
            // The row now carries the spend for the limit; no event, no
            // matching, nothing for a person to decide.
            continue;
        }
        recorded += 1;
        let charge = cards::get_charge(&mut cx.tx, id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("charge {id} vanished"))?;
        let bill_ids: Vec<Uuid> = charge.bills.iter().map(|b| b.bill_id).collect();
        cx.emit(
            &format!("card.charge_{}", status.as_str()),
            k.vendor_id,
            json!({ "charge_id": id, "vendor_id": k.vendor_id, "card": format!("••{}", k.last_four),
                    "amount_cents": charge.amount_cents, "transaction_id": t.id,
                    "from": previous_status, "to": status.as_str(),
                    "bill_id": charge.bill_id, "bill_ids": bill_ids }),
        )
        .await?;
        if status == ChargeStatus::Reversed {
            unpair(
                cx,
                &charge,
                "the card charge was reversed or cancelled at the bank",
            )
            .await?;
        } else if amount_changed {
            if charge.is_matched() {
                let mut total_payable: Cents = 0;
                let mut valid = true;
                for cb in &charge.bills {
                    if let Some(bill) = store::get_bill(&mut cx.tx, cb.bill_id).await? {
                        total_payable += super::bills::payable(cx, bill.id, bill.amount_cents)
                            .await?
                            .payable_cents;
                    } else {
                        valid = false;
                        break;
                    }
                }
                if !valid || total_payable != charge.amount_cents {
                    unpair(
                        cx,
                        &charge,
                        "the bank corrected the charge to a different amount",
                    )
                    .await?;
                }
            }
            if charge.dismissed_at.is_some() {
                cards::funding::reopen_dismissal(&mut cx.tx, charge.id).await?;
            }
            cx.emit("card.charge_amount_changed",k.vendor_id,json!({"charge_id":charge.id,"previous_cents":before.map(|(_,c)|c),"amount_cents":charge.amount_cents})).await?;
        }
    }
    if feed.provider == Provider::Airwallex {
        for card_id in feed.synced_cards {
            if links.values().any(|k| k.id == card_id) {
                cards::set_last_synced_at(&mut cx.tx, card_id, cx.now).await?;
            }
        }
    }
    let mut matched = 0;
    let mut paid = 0;
    for vendor_id in vendors {
        matched += match_vendor(cx, vendor_id).await?;
        paid += settle_vendor(cx, vendor_id).await?;
        auto_file_receipts_for_vendor(cx, vendor_id).await?;
    }
    Ok(
        json!({ "cards": links.len(), "charges_seen": seen.len(), "recorded": recorded,
               "matched": matched, "paid": paid }),
    )
}

/// A charge that paid one or several bills and then didn't go (cancelled,
/// reversed): every bill it paid is open again and waits for a person, like
/// a returned ACH.
async fn unpair(
    cx: &mut Cx<'_>,
    charge: &cards::CardCharge,
    reason: &str,
) -> Result<(), CommandError> {
    if !charge.is_matched() {
        return Ok(());
    }
    cards::clear_charge_bills(&mut cx.tx, charge.id).await?;
    for cb in &charge.bills {
        let bill = store::get_bill(&mut cx.tx, cb.bill_id)
            .await?
            .ok_or(CommandError::NotFound("bill"))?;
        if bill.state == payvy_domain::bills::State::Paid
            && bill.paid_reference.as_deref() == Some(charge.transaction_id.as_str())
        {
            if cards::funding::card_for_release(&mut cx.tx, bill.id).await?
                == Some(charge.vendor_card_id)
            {
                if !super::purchase_orders::recall_card_if_funding_lost(
                    cx,
                    &bill,
                    charge.vendor_card_id,
                )
                .await?
                {
                    cards::funding::reopen_funded(&mut cx.tx, bill.id).await?;
                }
            } else {
                store::reopen_returned_bill(&mut cx.tx, bill.id).await?;
            }
            super::ledger::on_payment_returned(cx, bill.id).await?;
            cx.emit(
                "bill.payment_returned",
                bill.id,
                json!({ "bill_id": bill.id, "charge_id": charge.id, "via": "card",
                        "failure": reason }),
            )
            .await?;
        } else if bill.state == payvy_domain::bills::State::Open
            && cards::funding::active_card_for_release(&mut cx.tx, bill.id).await?
                == Some(charge.vendor_card_id)
        {
            // A pending paired charge was reversed before posting: do not
            // restore card room if PO funding was already lost after release.
            super::purchase_orders::recall_card_if_funding_lost(cx, &bill, charge.vendor_card_id)
                .await?;
        }
    }
    Ok(())
}

/// Pairs this vendor's unmatched posted charges with its open bills, where
/// plain. Runs per card: one-to-one `plain_matches` runs first over all open
/// bills resolved to the card, then `plain_set_matches` runs over the
/// remaining unmatched charges and remaining unpaired **released** bills on
/// that card.
async fn match_vendor(cx: &mut Cx<'_>, vendor_id: Uuid) -> Result<usize, CommandError> {
    let charges = cards::unmatched_posted_charges(&mut cx.tx, vendor_id).await?;
    if charges.is_empty() {
        return Ok(0);
    }
    let open = cards::bills_awaiting_a_charge(&mut cx.tx, vendor_id).await?;
    // Resolve card and payable amount once per open bill.
    let mut resolves: HashMap<Uuid, Option<Uuid>> = HashMap::new();
    let mut payables: Vec<Cents> = Vec::with_capacity(open.len());
    for (bill_id, amount_cents, _, _) in &open {
        let bill = store::get_bill(&mut cx.tx, *bill_id)
            .await?
            .ok_or(CommandError::NotFound("bill"))?;
        resolves.insert(
            *bill_id,
            match resolve_bill(cx, &bill).await? {
                Resolved::One(k) => Some(k.id),
                _ => None,
            },
        );
        payables.push(
            super::bills::payable(cx, *bill_id, *amount_cents)
                .await?
                .payable_cents,
        );
    }
    let mut one_to_one: Vec<(usize, usize)> = Vec::new();
    let mut sets: Vec<(usize, Vec<usize>)> = Vec::new();
    {
        let mut by_card: HashMap<Uuid, Vec<usize>> = HashMap::new();
        for (ci, c) in charges.iter().enumerate() {
            by_card.entry(c.vendor_card_id).or_default().push(ci);
        }
        for (card_id, cis) in by_card {
            let bis: Vec<usize> = open
                .iter()
                .enumerate()
                .filter(|(_, (bill_id, _, _, _))| resolves.get(bill_id) == Some(&Some(card_id)))
                .map(|(bi, _)| bi)
                .collect();
            let card_charges: Vec<OpenCharge> = cis
                .iter()
                .map(|&ci| OpenCharge {
                    amount_cents: charges[ci].amount_cents,
                    charged_on: cx.date_of(charges[ci].charged_at),
                })
                .collect();
            let card_bills: Vec<OpenBill> = bis
                .iter()
                .map(|&bi| OpenBill {
                    amount_cents: payables[bi],
                    invoice_date: open[bi].2,
                })
                .collect();
            let sub = plain_matches(&card_charges, &card_bills);
            let mut matched_cis: HashSet<usize> = HashSet::new();
            let mut matched_bis: HashSet<usize> = HashSet::new();
            for (sci, sbi) in sub {
                matched_cis.insert(sci);
                matched_bis.insert(sbi);
                one_to_one.push((cis[sci], bis[sbi]));
            }
            // Second pass: exact, unique sets of released bills for charges still unmatched.
            let rem_cis: Vec<usize> = cis
                .iter()
                .enumerate()
                .filter(|(sci, _)| !matched_cis.contains(sci))
                .map(|(_, &ci)| ci)
                .collect();
            let rem_bis: Vec<usize> = bis
                .iter()
                .enumerate()
                .filter(|(sbi, bi)| !matched_bis.contains(sbi) && open[**bi].3)
                .map(|(_, &bi)| bi)
                .collect();
            if !rem_cis.is_empty() && rem_bis.len() >= 2 {
                let rem_charges: Vec<OpenCharge> = rem_cis
                    .iter()
                    .map(|&ci| OpenCharge {
                        amount_cents: charges[ci].amount_cents,
                        charged_on: cx.date_of(charges[ci].charged_at),
                    })
                    .collect();
                let rem_bills: Vec<OpenBill> = rem_bis
                    .iter()
                    .map(|&bi| OpenBill {
                        amount_cents: payables[bi],
                        invoice_date: open[bi].2,
                    })
                    .collect();
                for (rci, rbis) in plain_set_matches(&rem_charges, &rem_bills) {
                    sets.push((rem_cis[rci], rbis.into_iter().map(|i| rem_bis[i]).collect()));
                }
            }
        }
    }
    for &(ci, bi) in &one_to_one {
        let charge = &charges[ci];
        let bill_id = open[bi].0;
        let amount_cents = payables[bi];
        cards::set_charge_bills(
            &mut cx.tx,
            cx.org,
            charge.id,
            &[(bill_id, amount_cents)],
            "amount",
            MATCHER,
            cx.now,
        )
        .await?;
        cx.emit_as(
            MATCHER,
            "card.charge_matched",
            bill_id,
            json!({ "charge_id": charge.id, "bill_id": bill_id, "bill_ids": [bill_id],
                    "bills": [{ "bill_id": bill_id, "amount_cents": amount_cents }],
                    "rule": "amount", "amount_cents": charge.amount_cents,
                    "card": format!("••{}", charge.last_four),
                    "transaction_id": charge.transaction_id, "triggered_by": cx.actor.name }),
        )
        .await?;
    }
    for (ci, bis) in &sets {
        let charge = &charges[*ci];
        let pairs: Vec<(Uuid, Cents)> = bis.iter().map(|&bi| (open[bi].0, payables[bi])).collect();
        let sum: Cents = pairs.iter().map(|(_, amt)| *amt).sum();
        debug_assert_eq!(sum, charge.amount_cents);
        if sum != charge.amount_cents {
            continue;
        }
        cards::set_charge_bills(
            &mut cx.tx, cx.org, charge.id, &pairs, "set", MATCHER, cx.now,
        )
        .await?;
        let bill_ids: Vec<Uuid> = pairs.iter().map(|(id, _)| *id).collect();
        let bill_entries: Vec<Value> = pairs
            .iter()
            .map(|(id, amt)| json!({ "bill_id": id, "amount_cents": amt }))
            .collect();
        cx.emit_as(
            MATCHER,
            "card.charge_matched",
            charge.vendor_id,
            json!({ "charge_id": charge.id, "bill_ids": bill_ids, "bills": bill_entries,
                    "rule": "set", "amount_cents": charge.amount_cents,
                    "card": format!("••{}", charge.last_four),
                    "transaction_id": charge.transaction_id, "triggered_by": cx.actor.name }),
        )
        .await?;
    }
    Ok(one_to_one.len() + sets.len())
}

/// Marks paid every cleared bill of this vendor that a posted charge pays.
async fn settle_vendor(cx: &mut Cx<'_>, vendor_id: Uuid) -> Result<usize, CommandError> {
    let mut paid = 0;
    for charge in cards::charges_paying_open_bills(&mut cx.tx, vendor_id).await? {
        paid += super::bills::settle_by_card(cx, &charge).await?;
    }
    Ok(paid)
}

/// After a card vendor's bill is released: if a posted charge already pays
/// it, it is paid now.
pub(super) async fn settle_bill(cx: &mut Cx<'_>, bill_id: Uuid) -> Result<bool, CommandError> {
    match cards::charge_for_bill(&mut cx.tx, bill_id).await? {
        Some(c) if c.status == "posted" => {
            super::bills::settle_by_card(cx, &c).await?;
            Ok(store::get_bill(&mut cx.tx, bill_id)
                .await?
                .is_some_and(|b| b.state == payvy_domain::bills::State::Paid))
        }
        _ => Ok(false),
    }
}

// ── A person decides ────────────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MatchCharge {
    charge_id: Uuid,
    bill_id: Option<Uuid>,
    bill_ids: Option<Vec<Uuid>>,
    /// The person's choice not to email a remittance when this charge
    /// pays the bill(s) (absent or true sends one).
    send_remittance: Option<bool>,
}

pub async fn match_charge(cx: &mut Cx<'_>, input: MatchCharge) -> Result<Value, CommandError> {
    let mut requested_ids = match (input.bill_id, input.bill_ids) {
        (Some(id), None) => vec![id],
        (None, Some(ids)) if !ids.is_empty() => ids,
        (Some(_), Some(_)) => {
            return Err(CommandError::Invalid(
                "pass either bill_id or bill_ids, not both".into(),
            ));
        }
        _ => {
            return Err(CommandError::Invalid(
                "name at least one bill with bill_id or bill_ids".into(),
            ));
        }
    };
    let unique_count = requested_ids.iter().copied().collect::<HashSet<_>>().len();
    if unique_count != requested_ids.len() {
        return Err(CommandError::Invalid(
            "bill_ids cannot list the same bill twice".into(),
        ));
    }
    requested_ids.sort();

    funded::lock(cx).await?;
    let charge = cards::get_charge(&mut cx.tx, input.charge_id)
        .await?
        .ok_or(CommandError::NotFound("charge"))?;
    if charge.status == "reversed" {
        return Err(CommandError::Conflict(
            "this charge was reversed at the bank; it pays nothing".into(),
        ));
    }
    if charge.dismissed_at.is_some() {
        return Err(CommandError::Conflict("this charge was dismissed".into()));
    }
    if charge.is_matched() {
        let existing: Vec<String> = charge.bills.iter().map(|b| b.bill_id.to_string()).collect();
        return Err(CommandError::Conflict(if existing.len() == 1 {
            format!("this charge already pays bill {}", existing[0])
        } else {
            format!("this charge already pays bills {}", existing.join(", "))
        }));
    }

    let mut bills_to_match: Vec<(store::Bill, Cents)> = Vec::with_capacity(requested_ids.len());
    let mut total_payable: Cents = 0;
    for id in &requested_ids {
        let bill = store::get_bill(&mut cx.tx, *id)
            .await?
            .ok_or(CommandError::NotFound("bill"))?;
        if bill.vendor_id != charge.vendor_id {
            return Err(CommandError::Invalid(format!(
                "this charge is on {}'s card; the bill is {}'s",
                charge.vendor_name, bill.vendor_name
            )));
        }
        if bill.state != payvy_domain::bills::State::Open {
            return Err(CommandError::Conflict(format!(
                "this bill is {}",
                bill.state.as_str()
            )));
        }
        if bill.currency != "USD" {
            return Err(CommandError::Invalid(format!(
                "bill {} is in {}; card charges pay USD bills",
                bill.invoice_number, bill.currency
            )));
        }
        if let Some(other) = cards::charge_for_bill(&mut cx.tx, bill.id).await? {
            return Err(CommandError::Conflict(format!(
                "this bill is already paid by the {} charge of {}",
                payvy_domain::workflow::dollars(other.amount_cents),
                cx.date_of(other.charged_at)
            )));
        }
        let payable = super::bills::payable(cx, bill.id, bill.amount_cents)
            .await?
            .payable_cents;
        total_payable += payable;
        bills_to_match.push((bill, payable));
    }

    if total_payable != charge.amount_cents {
        if bills_to_match.len() == 1 {
            return Err(CommandError::Invalid(format!(
                "the charge is {} and the bill is {}: one charge pays one whole bill. If the vendor charged \
                 a different amount, correct the bill first",
                payvy_domain::workflow::dollars(charge.amount_cents),
                payvy_domain::workflow::dollars(total_payable)
            )));
        }
        return Err(CommandError::Invalid(format!(
            "these bills add up to {}; the charge is {}",
            payvy_domain::workflow::dollars(total_payable),
            payvy_domain::workflow::dollars(charge.amount_cents)
        )));
    }

    let pairs: Vec<(Uuid, Cents)> = bills_to_match.iter().map(|(b, amt)| (b.id, *amt)).collect();
    cards::set_charge_bills(
        &mut cx.tx,
        cx.org,
        charge.id,
        &pairs,
        "person",
        &cx.actor.name,
        cx.now,
    )
    .await?;
    if input.send_remittance == Some(false) {
        cards::set_charge_remittance_suppression(&mut cx.tx, charge.id, Some(&cx.actor.name))
            .await?;
    }
    // A person may pair across cards; the event records that it did.
    let mut crossed = false;
    for (bill, _) in &bills_to_match {
        if !matches!(resolve_bill(cx, bill).await?, Resolved::One(k) if k.id == charge.vendor_card_id)
        {
            crossed = true;
            break;
        }
    }
    let bill_ids: Vec<Uuid> = pairs.iter().map(|(id, _)| *id).collect();
    let bill_entries: Vec<Value> = pairs
        .iter()
        .map(|(id, amt)| json!({ "bill_id": id, "amount_cents": amt }))
        .collect();
    let entity = if bill_ids.len() == 1 {
        bill_ids[0]
    } else {
        charge.vendor_id
    };
    let mut payload = json!({
        "charge_id": charge.id,
        "bill_ids": bill_ids,
        "bills": bill_entries,
        "rule": "person",
        "amount_cents": charge.amount_cents,
        "card": format!("••{}", charge.last_four),
        "transaction_id": charge.transaction_id,
        "crossed_cards": crossed,
    });
    if bill_ids.len() == 1 {
        payload["bill_id"] = json!(bill_ids[0]);
    }
    cx.emit("card.charge_matched", entity, payload).await?;

    let matched_charge = cards::get_charge(&mut cx.tx, charge.id)
        .await?
        .ok_or(CommandError::NotFound("charge"))?;
    let bills_paid = super::bills::settle_by_card(cx, &matched_charge).await?;
    if let Some(k) = cards::vendor_card(&mut cx.tx, charge.vendor_card_id).await?
        && k.funding == "per_bill"
        && k.status == "active"
    {
        cx.card_updates.entry(k.id).or_default();
    }
    let now = cards::get_charge(&mut cx.tx, charge.id)
        .await?
        .ok_or(CommandError::NotFound("charge"))?;
    let all_paid = now.is_matched() && !now.has_open_bills();
    Ok(json!({
        "charge": described(now),
        "bill_paid": all_paid,
        "bills_paid": bills_paid,
        "next": if all_paid {
            None
        } else if bill_ids.len() == 1 {
            Some("the bill is marked paid once it is released and the charge has posted")
        } else {
            Some("each bill is marked paid once it is released and the charge has posted")
        }
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Dismiss {
    charge_id: Uuid,
    reason: String,
}

pub async fn dismiss(cx: &mut Cx<'_>, input: Dismiss) -> Result<Value, CommandError> {
    let reason = text(Some(input.reason))
        .ok_or_else(|| CommandError::Invalid("reason can't be empty".into()))?;
    funded::lock(cx).await?;
    let charge = cards::get_charge(&mut cx.tx, input.charge_id)
        .await?
        .ok_or(CommandError::NotFound("charge"))?;
    if charge.is_matched() {
        let ids: Vec<String> = charge.bills.iter().map(|b| b.bill_id.to_string()).collect();
        return Err(CommandError::Conflict(if ids.len() == 1 {
            format!("this charge pays bill {}; it can't be dismissed", ids[0])
        } else {
            format!(
                "this charge pays bills {}; it can't be dismissed",
                ids.join(", ")
            )
        }));
    }
    if charge.dismissed_at.is_some() {
        return Err(CommandError::Conflict(
            "this charge is already dismissed".into(),
        ));
    }
    cards::dismiss_charge(&mut cx.tx, charge.id, &cx.actor.name, &reason, cx.now).await?;
    cx.emit(
        "card.charge_dismissed",
        charge.vendor_id,
        json!({ "charge_id": charge.id, "vendor_id": charge.vendor_id, "reason": reason,
                "amount_cents": charge.amount_cents, "transaction_id": charge.transaction_id }),
    )
    .await?;
    if let Some(k) = cards::vendor_card(&mut cx.tx, charge.vendor_card_id).await?
        && k.funding == "per_bill"
        && k.status == "active"
    {
        cx.card_updates.entry(k.id).or_default();
    }
    let now = cards::get_charge(&mut cx.tx, charge.id)
        .await?
        .ok_or(CommandError::NotFound("charge"))?;
    Ok(json!({ "charge": described(now) }))
}

// ── Receipts ────────────────────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReceiptLink {
    charge_id: Uuid,
    document_id: Uuid,
}

pub async fn attach_receipt(cx: &mut Cx<'_>, input: ReceiptLink) -> Result<Value, CommandError> {
    let charge = cards::get_charge(&mut cx.tx, input.charge_id)
        .await?
        .ok_or(CommandError::NotFound("charge"))?;
    let doc = store::get_document(&mut cx.tx, input.document_id)
        .await?
        .ok_or(CommandError::NotFound("document"))?;
    if doc.status == "vendor_document" {
        return Err(CommandError::Conflict(
            "This file is a vendor document and cannot be attached to a card charge".into(),
        ));
    }
    if doc.status != "inbox" {
        return Err(CommandError::Conflict(format!(
            "This document is {}, so it cannot be attached from the inbox",
            doc.status
        )));
    }
    if let Some(existing) = charge.receipt_document_id {
        return Err(CommandError::Conflict(format!(
            "This charge already has receipt document {existing}"
        )));
    }
    if !cards::attach_receipt(&mut cx.tx, charge.id, doc.id).await? {
        return Err(CommandError::Conflict(
            "Could not attach this document as a receipt for this charge".into(),
        ));
    }
    if doc.page_count.is_none() {
        super::documents::page_count(cx, &doc).await?;
    }
    emit_receipt_attached(cx, &cx.actor.name.clone(), &charge, &doc, false).await?;
    let now = cards::get_charge(&mut cx.tx, charge.id)
        .await?
        .ok_or(CommandError::NotFound("charge"))?;
    Ok(json!({ "charge": described(now), "document_id": doc.id }))
}

pub async fn detach_receipt(cx: &mut Cx<'_>, input: ReceiptLink) -> Result<Value, CommandError> {
    let charge = cards::get_charge(&mut cx.tx, input.charge_id)
        .await?
        .ok_or(CommandError::NotFound("charge"))?;
    let doc = store::get_document(&mut cx.tx, input.document_id)
        .await?
        .ok_or(CommandError::NotFound("document"))?;
    if !cards::detach_receipt(&mut cx.tx, charge.id, doc.id).await? {
        return Err(CommandError::Conflict(
            "This document is not attached as a receipt for this charge".into(),
        ));
    }
    let payload = json!({
        "charge_id": charge.id,
        "vendor_id": charge.vendor_id,
        "document_id": doc.id,
        "filename": doc.filename,
    });
    cx.emit("card.receipt_detached", charge.vendor_id, payload.clone())
        .await?;
    cx.emit("document.unfiled", doc.id, payload).await?;
    let now = cards::get_charge(&mut cx.tx, charge.id)
        .await?
        .ok_or(CommandError::NotFound("charge"))?;
    Ok(json!({ "charge": described(now), "document_id": doc.id }))
}

async fn emit_receipt_attached(
    cx: &mut Cx<'_>,
    actor: &str,
    charge: &cards::CardCharge,
    doc: &store::Document,
    automatic: bool,
) -> Result<(), CommandError> {
    let payload = json!({
        "charge_id": charge.id,
        "vendor_id": charge.vendor_id,
        "document_id": doc.id,
        "filename": doc.filename,
        "automatic": automatic,
    });
    cx.emit_as(
        actor,
        "card.receipt_attached",
        charge.vendor_id,
        payload.clone(),
    )
    .await?;
    cx.emit_as(actor, "document.filed", doc.id, payload).await?;
    Ok(())
}

/// Automatically files a freshly-read inbox receipt document onto the vendor's
/// sole matching card charge (exact amount, within 3 days, no receipt yet),
/// recorded as agent `workflow`. Anything ambiguous stays in the inbox.
pub(super) async fn auto_file_receipt_from_extraction(
    cx: &mut Cx<'_>,
    doc_id: Uuid,
    extraction: &store::Extraction,
    stale: bool,
) -> Result<Option<Uuid>, CommandError> {
    if stale || extraction.status != "read" {
        return Ok(None);
    }
    let Some(draft_val) = &extraction.draft else {
        return Ok(None);
    };
    let Ok(draft) = serde_json::from_value::<Draft>(draft_val.clone()) else {
        return Ok(None);
    };
    if draft.kind != Kind::Receipt {
        return Ok(None);
    }
    let (Some(total_cents), Some(receipt_date)) = (draft.total_cents, draft.invoice_date) else {
        return Ok(None);
    };
    if total_cents <= 0 {
        return Ok(None);
    }
    let Some(vm_val) = &extraction.vendor_match else {
        return Ok(None);
    };
    let Ok(VendorMatch::Matched {
        vendor_id,
        confidence: Confidence::High | Confidence::Medium,
        ..
    }) = serde_json::from_value::<VendorMatch<Uuid>>(vm_val.clone())
    else {
        return Ok(None);
    };
    let Some(doc) = store::get_document(&mut cx.tx, doc_id).await? else {
        return Ok(None);
    };
    if doc.status != "inbox" {
        return Ok(None);
    }
    let charges = cards::unreceipted_charges_for_vendor(&mut cx.tx, vendor_id).await?;
    let open: Vec<OpenCharge> = charges
        .iter()
        .map(|c| OpenCharge {
            amount_cents: c.amount_cents,
            charged_on: cx.date_of(c.charged_at),
        })
        .collect();
    let Some(ci) = plain_receipt_charge(total_cents, receipt_date, &open) else {
        return Ok(None);
    };
    // Also ensure no other unfiled receipt of this vendor competes for the same charge.
    let other_receipts = cards::unfiled_receipts_for_vendor(&mut cx.tx, vendor_id).await?;
    let target = &open[ci];
    let competing = other_receipts
        .iter()
        .any(|&(other_id, other_cents, other_date)| {
            other_id != doc.id
                && other_cents == target.amount_cents
                && (target.charged_on - other_date).num_days().abs()
                    <= payvy_domain::cards::RECEIPT_DATE_WINDOW_DAYS
        });
    if competing {
        return Ok(None);
    }
    let charge = &charges[ci];
    // Lock charge row before attaching.
    let Some(locked) = cards::get_charge(&mut cx.tx, charge.id).await? else {
        return Ok(None);
    };
    if locked.receipt_document_id.is_some() {
        return Ok(None);
    }
    if cards::attach_receipt(&mut cx.tx, locked.id, doc.id).await? {
        emit_receipt_attached(cx, "workflow", &locked, &doc, true).await?;
        return Ok(Some(locked.id));
    }
    Ok(None)
}

/// After `card.sync` records charges for a vendor, files any waiting inbox
/// receipt that now has a plain, unique matching charge.
async fn auto_file_receipts_for_vendor(
    cx: &mut Cx<'_>,
    vendor_id: Uuid,
) -> Result<usize, CommandError> {
    let receipts = cards::unfiled_receipts_for_vendor(&mut cx.tx, vendor_id).await?;
    if receipts.is_empty() {
        return Ok(0);
    }
    let charges = cards::unreceipted_charges_for_vendor(&mut cx.tx, vendor_id).await?;
    if charges.is_empty() {
        return Ok(0);
    }
    let open: Vec<OpenCharge> = charges
        .iter()
        .map(|c| OpenCharge {
            amount_cents: c.amount_cents,
            charged_on: cx.date_of(c.charged_at),
        })
        .collect();
    let mut hits: Vec<(Uuid, usize)> = Vec::new();
    let mut claim_count: HashMap<usize, usize> = HashMap::new();
    for &(doc_id, total_cents, receipt_date) in &receipts {
        // Count every charge this receipt could fit; only attach if 1-to-1 both ways.
        if let Some(ci) = plain_receipt_charge(total_cents, receipt_date, &open) {
            hits.push((doc_id, ci));
            *claim_count.entry(ci).or_default() += 1;
        } else {
            // Even an ambiguous receipt contests any charge it fits.
            for (ci, oc) in open.iter().enumerate() {
                if oc.amount_cents == total_cents
                    && (oc.charged_on - receipt_date).num_days().abs()
                        <= payvy_domain::cards::RECEIPT_DATE_WINDOW_DAYS
                {
                    *claim_count.entry(ci).or_default() += 1;
                }
            }
        }
    }
    let mut filed = 0;
    for (doc_id, ci) in hits {
        if claim_count.get(&ci).copied().unwrap_or(0) != 1 {
            continue;
        }
        let Some(doc) = store::get_document(&mut cx.tx, doc_id).await? else {
            continue;
        };
        if doc.status != "inbox" {
            continue;
        }
        let Some(locked) = cards::get_charge(&mut cx.tx, charges[ci].id).await? else {
            continue;
        };
        if locked.receipt_document_id.is_some() {
            continue;
        }
        if cards::attach_receipt(&mut cx.tx, locked.id, doc.id).await? {
            emit_receipt_attached(cx, "workflow", &locked, &doc, true).await?;
            filed += 1;
        }
    }
    Ok(filed)
}
