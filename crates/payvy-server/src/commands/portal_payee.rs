//! Payment details from the vendor portal (#184, #213, #234).
//!
//! Changing where a vendor is paid is the classic AP fraud, and a vendor's
//! mailbox can be taken over. A vendor contact's details become a payee
//! proposal. By default (#234) that proposal is accepted at once, in the
//! same transaction, by the vendor contact itself: nobody at the company
//! accepts it, so the two-person payee rule doesn't apply
//! ([`bank::Acceptor::VendorContact`]). The safety net is that the vendor's
//! other portal contacts and its remittance address are always emailed, and
//! the company is told in Waiting on you ("<vendor> changed where it is
//! paid", old and new last four). A company that turns on
//! `require_payee_approval` (`vendor_portal.configure`) has a person accept
//! them instead (`vendor.accept_payee` or `vendor.accept_portal_details`),
//! under the two-person rule. Payments already released keep their payee.
//! Which way the details go follows how the company pays:
//!
//! - **Mercury** (`bank_invite`): Mercury emails the signed-in contact its
//!   own page for the details, through the same invitation a person sends
//!   (`payee_invites::start`/`send`, never resent). The numbers never reach
//!   Payvy. The invitation checker proposes the payee with `originated_by`
//!   the vendor contact, and accepts it as that contact unless a person
//!   must ([`accepts_invite_as`]).
//! - **Airwallex** (`held`): the contact fills in Airwallex's own
//!   beneficiary form (#212), Airwallex validates it (creating nothing),
//!   and the values are sealed under `PAYVY_SECRETS_KEY`, bound to the
//!   company and the submission. Only the masked display, the last four
//!   and the destination fingerprint are kept in the clear. Payvy then
//!   creates the beneficiary from them ([`create_from_held`], #213): at
//!   once, or when a person accepts them if the company requires that.
//!   Creating is sent once: the attempt is recorded and the sealed values
//!   deleted, and committed, before Airwallex is asked, so an unclear
//!   answer leaves the submission in Waiting on you and is never retried.
//!   A person may decline held details (deleted at once), or accept a payee
//!   with the same fingerprint (entered after a phone call), which closes
//!   them as accepted. A newer submission replaces them; after 30 days they
//!   expire.
//! - Any other bank: unavailable; the vendor contacts the company.
//!
//! Every portal read and write goes through the vendor contact's scope
//! (`portal_commands::enter`). Submissions are limited per vendor per day.
//! When any payee is accepted, the vendor's other portal contacts and its
//! remittance address are told, with no link ([`accepted`]), unless the
//! person accepting unticks "Email the vendor". A vendor contact's own
//! change always emails them.

use std::collections::BTreeMap;

use chrono::Duration;
use payvy_domain::portal_payee::{self, DetailsFacts, DetailsStatus, Route};
use payvy_pay::Method;
use payvy_store::portal::PortalScope;
use payvy_store::portal_payment_details::{
    self as details, NewChangeNotice, NewPaymentDetails, PaymentDetails,
};
use payvy_store::{self as store, BankConnection, PayeeInvite};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use super::airwallex_beneficiaries::HeldCreate;
use super::bank::{self, Acceptor};
use super::provider::{self, Capability, Provider};
use super::{
    CommandError, Cx, Empty, airwallex, airwallex_beneficiaries, payee_invites, portal_commands,
};

/// What sealed held details are bound to, with the company.
pub(crate) fn sealed_as(id: Uuid) -> String {
    format!("portal_payment_details:{id}")
}

/// How a vendor gives details now, from how the company pays.
enum Way {
    BankInvite(Box<BankConnection>),
    Held(Box<BankConnection>),
    Unavailable,
}

impl Way {
    fn as_str(&self) -> &'static str {
        match self {
            Way::BankInvite(_) => "bank_invite",
            Way::Held(_) => "form",
            Way::Unavailable => "unavailable",
        }
    }
}

/// The bank a vendor's portal details go to (#242): the vendor's preferred
/// bank, else the company's default (else, with no default chosen, the
/// oldest paying bank).
async fn details_bank(
    cx: &mut Cx<'_>,
    vendor_id: Uuid,
) -> Result<Option<BankConnection>, CommandError> {
    if let Some(id) = store::vendor_preferred_connection(&mut cx.tx, vendor_id).await?
        && let Some(c) = store::live_paying_connection_by_id(&mut cx.tx, id).await?
    {
        return Ok(Some(c));
    }
    Ok(store::live_paying_connections(&mut cx.tx)
        .await?
        .into_iter()
        .next())
}

async fn way(cx: &mut Cx<'_>, vendor_id: Uuid) -> Result<Way, CommandError> {
    let Some(c) = details_bank(cx, vendor_id).await? else {
        return Ok(Way::Unavailable);
    };
    // The bank's own page where it has one (an invitation), else its own
    // form, held for a person.
    Ok(match Provider::of(&c)? {
        p @ Provider::Mercury if p.can(Capability::InvitePayees) => Way::BankInvite(Box::new(c)),
        p @ Provider::Airwallex if p.can(Capability::CreatePayees) => {
            // A key Airwallex refused Beneficiaries Write can't check the
            // details either: a person replaces it first.
            match store::airwallex::get(&mut cx.tx, c.id).await? {
                Some(d) if d.beneficiaries_write == "refused" => Way::Unavailable,
                _ => Way::Held(Box::new(c)),
            }
        }
        Provider::Mercury
        | Provider::Airwallex
        | Provider::Rho
        | Provider::Ramp
        | Provider::Nacha => Way::Unavailable,
    })
}

fn status_of(d: &PaymentDetails) -> DetailsStatus {
    portal_payee::public_status(&DetailsFacts {
        route: Route::parse(&d.route).unwrap_or(Route::Held),
        invite_status: d.invite_status.as_deref(),
        proposal_status: d.proposal_status.as_deref(),
        outcome: d.outcome.as_deref(),
    })
}

/// The last four digits of a masked destination (`…4821`, `USD ACH
/// ••4821`): exactly four digits, else nothing.
fn last_four_of(destination: &str) -> Option<String> {
    let digits: String = destination.chars().filter(char::is_ascii_digit).collect();
    (digits.len() == 4).then_some(digits)
}

/// `••4821` from a masked destination.
fn mask(destination: &str) -> Option<String> {
    last_four_of(destination).map(|d| format!("••{d}"))
}

/// What the vendor sees: when, how, the public status, and the masked
/// account once accepted. Never who decided, why, or anything internal.
fn public_view(d: &PaymentDetails, company: &str) -> Value {
    let status = status_of(d);
    let account = (status == DetailsStatus::Accepted)
        .then(|| {
            d.proposal_destination
                .as_deref()
                .and_then(mask)
                .or_else(|| d.last_four.as_deref().and_then(mask))
        })
        .flatten();
    let mut view = json!({
        "id": d.id,
        "submitted_at": d.created_at,
        "method": payvy_domain::portal_invoice::public_method(&d.method),
        "status": status,
        "label": status.label(company),
    });
    if let Some(account) = account {
        view["account"] = json!(account);
    }
    view
}

/// What a person at the company sees.
pub(crate) fn company_view(d: &PaymentDetails) -> Value {
    let status = status_of(d);
    json!({
        "id": d.id, "vendor_id": d.vendor_id, "contact_id": d.contact_id,
        "route": d.route, "method": d.method, "entity_type": d.entity_type,
        "destination": d.destination, "last_four": d.last_four,
        "status": status, "outcome": d.outcome, "holding": d.holding,
        "invite_id": d.invite_id, "invite_status": d.invite_status,
        "proposal_id": d.proposal_id, "proposal_status": d.proposal_status,
        "submitted_at": d.created_at, "submitted_by": d.created_by,
        "expires_at": d.expires_at, "closed_at": d.closed_at, "closed_by": d.closed_by,
        "create_attempt": d.create_attempt,
        "can_decline": d.route == "held" && d.outcome.is_none(),
        "can_accept": d.route == "held" && d.outcome.is_none() && d.holding
            && d.create_attempt.is_none(),
    })
}

const LIST: i64 = 50;

/// `portal.payment_details`.
pub(super) async fn list(cx: &mut Cx<'_>, _: Empty) -> Result<Value, CommandError> {
    let scope = portal_commands::enter(cx).await?;
    let company = company_name(cx, &scope).await?;
    let rows = scope.payment_details(&mut cx.tx, LIST).await?;
    let way = way(cx, scope.vendor_id()).await?;
    let used = scope
        .payment_details_since(&mut cx.tx, cx.now - Duration::days(1))
        .await?;
    let open = rows.iter().find(|d| status_of(d).open()).map(|d| d.id);
    Ok(json!({
        "details": rows.iter().map(|d| public_view(d, &company)).collect::<Vec<_>>(),
        "way": way.as_str(),
        "open": open,
        "remaining_today": (portal_payee::PER_DAY - used).max(0),
    }))
}

async fn company_name(cx: &mut Cx<'_>, scope: &PortalScope) -> Result<String, CommandError> {
    Ok(scope
        .whoami(&mut cx.tx)
        .await?
        .ok_or(CommandError::NotFound("vendor"))?
        .company)
}

/// Locks the vendor and refuses a submission past the day's limit.
async fn within_limit(cx: &mut Cx<'_>, scope: &PortalScope) -> Result<(), CommandError> {
    scope.lock_vendor(&mut cx.tx).await?;
    let used = scope
        .payment_details_since(&mut cx.tx, cx.now - Duration::days(1))
        .await?;
    if used >= portal_payee::PER_DAY {
        return Err(CommandError::Conflict(format!(
            "payment details can be sent {} times a day; try again tomorrow",
            portal_payee::PER_DAY
        )));
    }
    Ok(())
}

fn unavailable(company: &str) -> CommandError {
    CommandError::Conflict(format!(
        "{company} can't take payment details in the portal right now; contact them"
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Form {
    entity_type: Option<String>,
}

/// `portal.payment_details_form`: the fields of the bank's own form.
pub(super) async fn form(cx: &mut Cx<'_>, input: Form) -> Result<Value, CommandError> {
    let scope = portal_commands::enter(cx).await?;
    let company = company_name(cx, &scope).await?;
    let Way::Held(c) = way(cx, scope.vendor_id()).await? else {
        return Err(unavailable(&company));
    };
    let (entity, fields) =
        airwallex_beneficiaries::portal_form(cx, &c, input.entity_type.as_deref())
            .await
            .map_err(|e| for_vendor(e, &company))?;
    Ok(
        json!({ "method": "ACH", "entity_type": entity, "country": "US", "currency": "USD",
               "fields": fields }),
    )
}

/// Words a refusal for the vendor: what it typed wrong passes through;
/// anything only the company can fix (its bank's permissions, an
/// unclear answer) says to try later or contact them.
fn for_vendor(e: CommandError, company: &str) -> CommandError {
    match e {
        CommandError::Invalid(m) => CommandError::Invalid(m),
        CommandError::Bank(_) => CommandError::Bank(
            "the bank didn't answer clearly; nothing was saved. Try again later".into(),
        ),
        CommandError::Forbidden(m) => CommandError::Forbidden(m),
        _ => unavailable(company),
    }
}

/// `portal.payment_details_invite`: the company's bank (Mercury) emails the
/// signed-in contact its own page for the details.
pub(super) async fn invite(cx: &mut Cx<'_>, _: Empty) -> Result<Value, CommandError> {
    let scope = portal_commands::enter(cx).await?;
    let me = scope
        .whoami(&mut cx.tx)
        .await?
        .ok_or(CommandError::NotFound("vendor"))?;
    let Way::BankInvite(c) = way(cx, scope.vendor_id()).await? else {
        return Err(unavailable(&me.company));
    };
    within_limit(cx, &scope).await?;
    if let Some(open) = scope
        .payment_details(&mut cx.tx, LIST)
        .await?
        .iter()
        .find(|d| status_of(d).open())
    {
        return Err(CommandError::Conflict(format!(
            "your earlier details are still open ({}); wait for them first",
            status_of(open).label(&me.company)
        )));
    }
    let started = payee_invites::start(
        cx,
        scope.vendor_id(),
        &me.contact_email,
        Method::Ach,
        Some(c.id),
    )
    .await
    .map_err(|e| match e {
        // Another invitation for this vendor is open (a person at the
        // company sent one): the vendor waits for that.
        CommandError::Conflict(_) => CommandError::Conflict(format!(
            "{} has already asked its bank for your details; check your email, or contact them",
            me.company
        )),
        e => for_vendor(e, &me.company),
    })?
    .ok_or_else(|| anyhow::anyhow!("a portal command is never a preview"))?;
    let id = Uuid::new_v4();
    scope
        .insert_payment_details(
            &mut cx.tx,
            &NewPaymentDetails {
                id,
                connection_id: started.invite.connection_id,
                route: Route::BankInvite.as_str(),
                method: Method::Ach.as_str(),
                invite_id: Some(started.invite.id),
                entity_type: None,
                destination: None,
                last_four: None,
                fingerprint: None,
                details_sealed: None,
                expires_at: None,
                created_at: cx.now,
                created_by: &cx.actor.name,
            },
        )
        .await?;
    cx.emit(
        "vendor.portal_payment_details_submitted",
        scope.vendor_id(),
        json!({ "vendor_id": scope.vendor_id(), "details_id": id, "contact_id": scope.contact_id(),
                "route": Route::BankInvite, "method": "ach", "invite_id": started.invite.id }),
    )
    .await?;
    // Commits the above, then asks Mercury once.
    payee_invites::send(cx, started).await?;
    let row = scope
        .payment_details(&mut cx.tx, LIST)
        .await?
        .into_iter()
        .find(|d| d.id == id)
        .ok_or(CommandError::NotFound("payment details"))?;
    Ok(json!({ "details": public_view(&row, &me.company) }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Submit {
    entity_type: Option<String>,
    fields: BTreeMap<String, String>,
}

/// No form asks for more.
const MAX_FIELDS: usize = 60;

/// `portal.payment_details_submit`: details for the company's bank's form
/// (Airwallex), checked with the bank, sealed and held for a person.
pub(super) async fn submit(cx: &mut Cx<'_>, input: Submit) -> Result<Value, CommandError> {
    let scope = portal_commands::enter(cx).await?;
    let company = company_name(cx, &scope).await?;
    let Way::Held(c) = way(cx, scope.vendor_id()).await? else {
        return Err(unavailable(&company));
    };
    if input.fields.len() > MAX_FIELDS {
        return Err(CommandError::Invalid(format!(
            "at most {MAX_FIELDS} fields"
        )));
    }
    within_limit(cx, &scope).await?;
    // Payvy already sent earlier details to the bank and has no clear
    // answer: a person looks before anything more goes.
    if scope
        .payment_details(&mut cx.tx, LIST)
        .await?
        .iter()
        .any(|d| {
            d.route == Route::Held.as_str() && d.outcome.is_none() && d.create_attempt.is_some()
        })
    {
        return Err(CommandError::Conflict(format!(
            "{company} is checking your earlier details with its bank; contact them"
        )));
    }
    let vendor = store::get_vendor(&mut cx.tx, scope.vendor_id())
        .await?
        .ok_or(CommandError::NotFound("vendor"))?;
    let (entity, new) = airwallex_beneficiaries::portal_check(
        cx,
        &c,
        &vendor,
        input.entity_type.as_deref(),
        input.fields,
    )
    .await
    .map_err(|e| for_vendor(e, &company))?;
    let id = Uuid::new_v4();
    let destination = new.display();
    let last_four = new.last_four();
    let fingerprint = new.fingerprint();
    let sealed = {
        let held = json!({ "method": "ach", "entity_type": entity, "values": new.values });
        cx.bank()?
            .sealer
            .seal(cx.org, &sealed_as(id), &held.to_string())?
    };
    drop(new);
    let replaced = scope
        .replace_held(&mut cx.tx, cx.now, &cx.actor.name)
        .await?;
    if let Some(old) = replaced {
        cx.emit(
            "vendor.portal_payment_details_replaced",
            vendor.id,
            json!({ "vendor_id": vendor.id, "details_id": old, "replaced_by": id }),
        )
        .await?;
    }
    let row = scope
        .insert_payment_details(
            &mut cx.tx,
            &NewPaymentDetails {
                id,
                connection_id: c.id,
                route: Route::Held.as_str(),
                method: Method::Ach.as_str(),
                invite_id: None,
                entity_type: Some(entity.as_str().to_ascii_lowercase().as_str()),
                destination: Some(&destination),
                last_four: last_four.as_deref(),
                fingerprint: Some(&fingerprint),
                details_sealed: Some(&sealed),
                expires_at: Some(cx.now + Duration::days(portal_payee::HOLD_DAYS)),
                created_at: cx.now,
                created_by: &cx.actor.name,
            },
        )
        .await?;
    cx.emit(
        "vendor.portal_payment_details_submitted",
        vendor.id,
        json!({ "vendor_id": vendor.id, "details_id": id, "contact_id": scope.contact_id(),
                "route": Route::Held, "method": "ach", "destination": destination,
                "replaced": replaced }),
    )
    .await?;
    // No person needs to accept them: the beneficiary is created now and
    // becomes the vendor's payee, accepted as this contact.
    let Some(contact) = accepts_as(cx, vendor.id, scope.contact_id()).await? else {
        return Ok(json!({ "details": public_view(&row, &company) }));
    };
    let held = details::lock(&mut cx.tx, id)
        .await?
        .ok_or(CommandError::NotFound("payment details"))?;
    match create_from_held(cx, &c, &held, Acceptor::VendorContact(&contact)).await? {
        FromHeld::Accepted(_) | FromHeld::Unclear => {}
        FromHeld::Refused { key: true, .. } => return Err(unavailable(&company)),
        FromHeld::Refused { why, key: false } => return Err(CommandError::Invalid(why)),
    }
    let row = scope
        .payment_details(&mut cx.tx, LIST)
        .await?
        .into_iter()
        .find(|d| d.id == id)
        .ok_or(CommandError::NotFound("payment details"))?;
    Ok(json!({ "details": public_view(&row, &company) }))
}

/// Whose acceptance a vendor contact's details take effect by, with no
/// person: the contact's own (`vendor_contact:<id>`), when the company has
/// not turned on `require_payee_approval`, the portal is on and can email
/// (the change email is the safety net), and the contact may still sign
/// in. None: a person accepts them.
pub(crate) async fn accepts_as(
    cx: &mut Cx<'_>,
    vendor: Uuid,
    contact: Uuid,
) -> Result<Option<String>, CommandError> {
    if cx.portal.is_none() || cx.auth.is_none() {
        return Ok(None);
    }
    let settings = store::portal::settings(&mut cx.tx, cx.org).await?;
    if !settings.enabled || settings.require_payee_approval {
        return Ok(None);
    }
    let live = details::notice_contacts(&mut cx.tx, vendor)
        .await?
        .iter()
        .any(|(id, _, _)| *id == contact);
    Ok(live.then(|| store::portal::actor_name(contact)))
}

/// [`accepts_as`] for a completed Mercury invitation, when a vendor
/// contact started it in the portal.
pub(crate) async fn accepts_invite_as(
    cx: &mut Cx<'_>,
    invite: &PayeeInvite,
) -> Result<Option<String>, CommandError> {
    let Some(d) = details::for_invite(&mut cx.tx, invite.id).await? else {
        return Ok(None);
    };
    if d.vendor_id != invite.vendor_id {
        return Ok(None);
    }
    accepts_as(cx, d.vendor_id, d.contact_id).await
}

/// What held details hold, sealed. No `Debug`: it is never printed.
#[derive(Deserialize)]
struct Held {
    entity_type: String,
    values: BTreeMap<String, String>,
}

/// What creating the beneficiary from held details came to.
enum FromHeld {
    /// It exists and is the vendor's payee.
    Accepted(Box<store::Payee>),
    /// No clear answer: the submission waits in Waiting on you. Committed.
    Unclear,
    /// Airwallex created nothing; the submission is closed as refused.
    /// Committed. `key`: the company's key may not create beneficiaries.
    Refused { why: String, key: bool },
}

/// Commits what this command wrote so far and carries on in a new
/// transaction, as `payee_invites::send` does before a POST that must
/// never be repeated.
async fn commit_now(cx: &mut Cx<'_>) -> Result<(), CommandError> {
    let next = cx.store.begin(cx.org).await?;
    let previous = std::mem::replace(&mut cx.tx, next);
    previous.commit().await.map_err(anyhow::Error::from)?;
    Ok(())
}

/// #213: creates the Airwallex beneficiary from held details `d`, once,
/// and has `by` accept it as the vendor's payee in the same step. The
/// attempt is recorded, the sealed values deleted, and that committed
/// before Airwallex is asked. An unclear answer, or a beneficiary that
/// can't become the payee, is recorded as unclear and committed; Payvy
/// never sends the values again.
async fn create_from_held(
    cx: &mut Cx<'_>,
    c: &BankConnection,
    d: &PaymentDetails,
    by: Acceptor<'_>,
) -> Result<FromHeld, CommandError> {
    let vendor = store::get_vendor(&mut cx.tx, d.vendor_id)
        .await?
        .ok_or(CommandError::NotFound("vendor"))?;
    let entity = d.entity_type.as_deref().unwrap_or("company");
    let ready = airwallex_beneficiaries::held_ready(cx, c, entity).await?;
    let sealed = details::take_sealed(&mut cx.tx, d.id)
        .await?
        .ok_or_else(|| {
            CommandError::Conflict(
                "these details are no longer held; ask the vendor to send them again".into(),
            )
        })?;
    let held: Held = {
        let opened = cx.bank()?.sealer.open(cx.org, &sealed_as(d.id), &sealed)?;
        serde_json::from_str(&opened).map_err(|_| anyhow::anyhow!("held details don't read"))?
    };
    drop(sealed);
    if held.entity_type != entity {
        return Err(anyhow::anyhow!("held details don't match their submission").into());
    }
    cx.emit(
        "vendor.portal_beneficiary_create_started",
        d.vendor_id,
        json!({ "vendor_id": d.vendor_id, "details_id": d.id, "destination": d.destination }),
    )
    .await?;
    // From here the values are only in memory, and sent once.
    commit_now(cx).await?;
    let answer = airwallex_beneficiaries::create_held(cx, c, ready, held.values).await?;
    details::lock(&mut cx.tx, d.id).await?;
    let b = match answer {
        HeldCreate::Made(b) => b,
        HeldCreate::Unclear => return unclear(cx, d).await,
        HeldCreate::Refused { why, key } => {
            details::refuse_held(&mut cx.tx, d.id, cx.now, &cx.actor.name).await?;
            cx.emit(
                "vendor.portal_payment_details_refused",
                d.vendor_id,
                json!({ "vendor_id": d.vendor_id, "details_id": d.id, "reason": why }),
            )
            .await?;
            commit_now(cx).await?;
            return Ok(FromHeld::Refused { why, key });
        }
    };
    let (events, mails) = (cx.events.len(), cx.mail_after_commit.len());
    match link(cx, c, &vendor, d, &b, by).await {
        Ok(p) => Ok(FromHeld::Accepted(Box::new(p))),
        // Created, but it couldn't become the payee (say the beneficiary
        // reads differently now): as unclear, a person looks.
        Err(e) => {
            tracing::warn!(details = %d.id, beneficiary = %b.id,
                "created a beneficiary from portal details but couldn't make it the payee: {e}");
            let fresh = cx.store.begin(cx.org).await?;
            let failed = std::mem::replace(&mut cx.tx, fresh);
            failed.rollback().await.map_err(anyhow::Error::from)?;
            cx.events.truncate(events);
            cx.mail_after_commit.truncate(mails);
            details::lock(&mut cx.tx, d.id).await?;
            unclear(cx, d).await
        }
    }
}

/// The created beneficiary `b` proposed as the vendor's payee, from the
/// vendor contact, and accepted by `by`; `d` closes as accepted by it.
async fn link(
    cx: &mut Cx<'_>,
    c: &BankConnection,
    vendor: &store::Vendor,
    d: &PaymentDetails,
    b: &payvy_pay::airwallex::Beneficiary,
    by: Acceptor<'_>,
) -> Result<store::Payee, CommandError> {
    details::set_create_attempt(&mut cx.tx, d.id, "created").await?;
    cx.emit(
        "vendor.recipient_created",
        vendor.id,
        json!({ "vendor_id": vendor.id, "provider": "airwallex", "recipient_id": b.id,
                "recipient_name": b.name, "method": "ach", "destination": b.display,
                "destination_fingerprint": b.fingerprint, "details_id": d.id }),
    )
    .await?;
    let origin = store::portal::actor_name(d.contact_id);
    let (p, _) = airwallex::propose_beneficiary(
        cx,
        c,
        vendor,
        Method::Ach,
        b,
        Some("Bank details the vendor entered in the vendor portal"),
        Some(&origin),
    )
    .await?;
    bank::accept_proposal(cx, &p, by, None, Some(d.id)).await?;
    Ok(p)
}

/// Records that creating the beneficiary from `d` had no clear answer,
/// and commits it.
async fn unclear(cx: &mut Cx<'_>, d: &PaymentDetails) -> Result<FromHeld, CommandError> {
    details::set_create_attempt(&mut cx.tx, d.id, "unclear").await?;
    cx.emit(
        "vendor.portal_beneficiary_unclear",
        d.vendor_id,
        json!({ "vendor_id": d.vendor_id, "details_id": d.id, "destination": d.destination }),
    )
    .await?;
    commit_now(cx).await?;
    Ok(FromHeld::Unclear)
}

/// What a person does about held details Payvy sent to Airwallex without a
/// clear answer.
pub(crate) const LOOK_IN_AIRWALLEX: &str = "Payvy sent these details to Airwallex to create the beneficiary and got no clear answer. It won't send them again. Look in Airwallex: if the beneficiary is there, propose it with vendor.propose_payee and accept it (these then close); if not, decline these and ask the vendor to send them again.";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Accept {
    details_id: Uuid,
    notify_vendor: Option<bool>,
}

/// `vendor.accept_portal_details`: a person accepts held details (the
/// company requires that). Airwallex creates the beneficiary from them,
/// once, and it becomes the vendor's payee in the same step (#213).
pub(super) async fn accept(cx: &mut Cx<'_>, input: Accept) -> Result<Value, CommandError> {
    let d = details::lock(&mut cx.tx, input.details_id)
        .await?
        .ok_or(CommandError::NotFound("payment details"))?;
    if d.route != Route::Held.as_str() {
        return Err(CommandError::Invalid(
            "these details came through the bank's own page and are a payee proposal: accept it with vendor.accept_payee".into(),
        ));
    }
    if let Some(outcome) = &d.outcome {
        return Err(CommandError::Conflict(format!(
            "these details are already {outcome}"
        )));
    }
    if d.create_attempt.is_some() {
        return Err(CommandError::Conflict(LOOK_IN_AIRWALLEX.into()));
    }
    if !d.holding {
        return Err(CommandError::Conflict(
            "these details are no longer held; ask the vendor to send them again".into(),
        ));
    }
    // The details belong to the connection they were checked with; it
    // must still be live (#242: other banks don't matter).
    let Some(c) = store::live_paying_connection_by_id(&mut cx.tx, d.connection_id).await? else {
        return Err(CommandError::Conflict(
            "these details were checked with a bank connection that has since been disconnected or replaced; decline them and ask the vendor to send them again".into(),
        ));
    };
    const WHAT: Capability = Capability::CreatePayees;
    match provider::require(&c, WHAT)? {
        Provider::Airwallex => {}
        p @ (Provider::Mercury | Provider::Rho | Provider::Ramp | Provider::Nacha) => {
            return Err(p.unsupported(WHAT));
        }
    }
    let notify_vendor = input.notify_vendor.unwrap_or(true);
    if cx.preview {
        let vendor = store::get_vendor(&mut cx.tx, d.vendor_id)
            .await?
            .ok_or(CommandError::NotFound("vendor"))?;
        return Ok(json!({
            "vendor_name": vendor.name, "destination": d.destination, "bank": c.account_name,
            "notify_vendor": notify_vendor, "confirm_by_phone": CONFIRM_BY_PHONE,
            "next": "Airwallex creates the beneficiary from these details, once, and it becomes this vendor's payee; the held details are then deleted",
        }));
    }
    match create_from_held(cx, &c, &d, Acceptor::Person { notify_vendor }).await? {
        FromHeld::Accepted(p) => {
            let d = details::lock(&mut cx.tx, d.id)
                .await?
                .ok_or(CommandError::NotFound("payment details"))?;
            let accepters = bank::payee_accepters(cx).await?;
            Ok(
                json!({ "details": company_view(&d), "payee": bank::payee_view(cx, &p, &accepters) }),
            )
        }
        FromHeld::Unclear => Err(CommandError::Bank(LOOK_IN_AIRWALLEX.into())),
        FromHeld::Refused { why, .. } => Err(CommandError::Bank(format!(
            "{why}. Nothing was created, and the held details were deleted; the vendor can send them again"
        ))),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Decline {
    details_id: Uuid,
    reason: Option<String>,
}

/// `vendor.decline_portal_details`: a person declines held details; the
/// sealed values are deleted in the same transaction.
pub(super) async fn decline(cx: &mut Cx<'_>, input: Decline) -> Result<Value, CommandError> {
    let d = details::lock(&mut cx.tx, input.details_id)
        .await?
        .ok_or(CommandError::NotFound("payment details"))?;
    if d.route != Route::Held.as_str() {
        return Err(CommandError::Invalid(
            "these details came through the bank's own page and are a payee proposal: decline it with vendor.decline_payee".into(),
        ));
    }
    if let Some(outcome) = &d.outcome {
        return Err(CommandError::Conflict(format!(
            "these details are already {outcome}"
        )));
    }
    if !details::close_held(&mut cx.tx, d.id, "declined", cx.now, &cx.actor.name).await? {
        return Err(CommandError::Conflict(
            "these details are already closed".into(),
        ));
    }
    let reason = super::text(input.reason);
    cx.emit(
        "vendor.portal_payment_details_declined",
        d.vendor_id,
        json!({ "vendor_id": d.vendor_id, "details_id": d.id, "destination": d.destination,
                "reason": reason }),
    )
    .await?;
    let d = details::lock(&mut cx.tx, d.id)
        .await?
        .ok_or(CommandError::NotFound("payment details"))?;
    Ok(json!({ "details": company_view(&d) }))
}

/// After payee `p` is accepted by `by` (in the accepting transaction):
/// closes held portal details as accepted (`held`, the submission it was
/// created from, else any with the same fingerprint), and tells the
/// vendor's other portal contacts and its remittance address that its
/// payment details changed, unless the person accepting unticked `notify`.
/// The mail goes out only after the commit, and carries no link.
pub(crate) async fn accepted(
    cx: &mut Cx<'_>,
    p: &store::Payee,
    notify: bool,
    by: &str,
    held: Option<Uuid>,
) -> Result<(), CommandError> {
    let settled = match (held, p.destination_fingerprint.as_deref()) {
        (Some(id), _) => details::settle_held_id(&mut cx.tx, id, p.id, cx.now, by)
            .await?
            .then_some(id),
        (None, Some(fingerprint)) => {
            details::settle_held(
                &mut cx.tx,
                p.vendor_id,
                p.connection_id,
                fingerprint,
                p.id,
                cx.now,
                by,
            )
            .await?
        }
        (None, None) => None,
    };
    if let Some(id) = settled {
        cx.emit(
            "vendor.portal_payment_details_accepted",
            p.vendor_id,
            json!({ "vendor_id": p.vendor_id, "details_id": id, "proposal_id": p.id }),
        )
        .await?;
    }
    if notify {
        change_notice(cx, p).await?;
    }
    Ok(())
}

/// Who would hear that payee `p` was accepted: the vendor's portal
/// contacts other than the one the details came from, and its remittance
/// address. Empty when the portal is off.
pub(crate) async fn notice_recipients(
    cx: &mut Cx<'_>,
    p: &store::Payee,
) -> Result<Vec<String>, CommandError> {
    if cx.portal.is_none() || cx.auth.is_none() {
        return Ok(Vec::new());
    }
    if !store::portal::settings(&mut cx.tx, cx.org).await?.enabled {
        return Ok(Vec::new());
    }
    // The contact the details came from already knows.
    let origin = p
        .origin()
        .strip_prefix("vendor_contact:")
        .and_then(|id| id.parse::<Uuid>().ok());
    let mut to: Vec<String> = details::notice_contacts(&mut cx.tx, p.vendor_id)
        .await?
        .into_iter()
        .filter(|(id, _, _)| Some(*id) != origin)
        .map(|(_, email, _)| email)
        .collect();
    let vendor = store::get_vendor(&mut cx.tx, p.vendor_id)
        .await?
        .ok_or(CommandError::NotFound("vendor"))?;
    if let Some(remit) = vendor.remittance_email.as_deref() {
        let remit = remit.trim().to_lowercase();
        if !remit.is_empty() && !to.contains(&remit) {
            to.push(remit);
        }
    }
    Ok(to)
}

/// After a vendor contact's details took effect with no person (in that
/// transaction): Waiting on you tells the company "<vendor> changed where
/// it is paid", with the old and new last four, until a person has seen it.
pub(crate) async fn tell_company(
    cx: &mut Cx<'_>,
    p: &store::Payee,
    previous: Option<&store::Payee>,
    by: &str,
) -> Result<(), CommandError> {
    let id = Uuid::new_v4();
    let previous_last_four = previous.and_then(|x| last_four_of(&x.destination));
    let new_last_four = last_four_of(&p.destination);
    details::insert_change_notice(
        &mut cx.tx,
        &NewChangeNotice {
            id,
            org_id: cx.org,
            vendor_id: p.vendor_id,
            payee_id: p.id,
            changed_by: by,
            previous_last_four: previous_last_four.as_deref(),
            new_last_four: new_last_four.as_deref(),
            created_at: cx.now,
        },
    )
    .await?;
    cx.emit_as(
        by,
        "vendor.payee_change_noticed",
        p.vendor_id,
        json!({ "vendor_id": p.vendor_id, "notice_id": id, "proposal_id": p.id,
                "connection_id": p.connection_id,
                "previous_last_four": previous_last_four, "new_last_four": new_last_four }),
    )
    .await
}

/// Changes vendor contacts made with no person accepting them, not yet
/// seen, for Waiting on you.
pub(crate) async fn changes_to_see(cx: &mut Cx<'_>) -> Result<Vec<Value>, CommandError> {
    if !cx.can("vendor.acknowledge_payee_change") {
        return Ok(Vec::new());
    }
    Ok(details::unseen_change_notices(&mut cx.tx)
        .await?
        .into_iter()
        .map(|n| {
            json!({
                "id": n.id, "vendor_id": n.vendor_id, "vendor_name": n.vendor_name,
                "title": format!("{} changed where it is paid", n.vendor_name),
                "payee_id": n.payee_id, "changed_by": n.changed_by,
                "previous_last_four": n.previous_last_four, "new_last_four": n.new_last_four,
                "changed_at": n.created_at, "connection_id": n.connection_id, "bank": n.bank,
            })
        })
        .collect())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Acknowledge {
    notice_id: Uuid,
}

/// `vendor.acknowledge_payee_change`: a person has seen it.
pub(super) async fn acknowledge_change(
    cx: &mut Cx<'_>,
    input: Acknowledge,
) -> Result<Value, CommandError> {
    let vendor = details::see_change_notice(&mut cx.tx, input.notice_id, cx.now, &cx.actor.name)
        .await?
        .ok_or_else(|| {
            CommandError::Conflict("this change is already marked seen, or doesn't exist".into())
        })?;
    cx.emit(
        "vendor.payee_change_seen",
        vendor,
        json!({ "vendor_id": vendor, "notice_id": input.notice_id }),
    )
    .await?;
    Ok(json!({ "notice_id": input.notice_id, "vendor_id": vendor, "seen": true }))
}

async fn change_notice(cx: &mut Cx<'_>, p: &store::Payee) -> Result<(), CommandError> {
    let to = notice_recipients(cx, p).await?;
    if to.is_empty() {
        return Ok(());
    }
    let (company, vendor_name, from_name, reply_to) =
        crate::portal::sender_details(&mut cx.tx, cx.org, p.vendor_id).await?;
    for address in &to {
        cx.mail_after_commit
            .push(crate::emails::payment_details_changed(
                &crate::emails::DetailsChanged {
                    to: address,
                    company: &company,
                    vendor: &vendor_name,
                    from_name: &from_name,
                    reply_to: reply_to.as_deref(),
                },
            ));
    }
    cx.emit(
        "vendor.payment_change_notice",
        p.vendor_id,
        json!({ "vendor_id": p.vendor_id, "proposal_id": p.id, "recipients": to.len() }),
    )
    .await
}

/// Held details a person has yet to decide on (or to look at in Airwallex),
/// for Waiting on you.
pub(crate) async fn waiting(cx: &mut Cx<'_>) -> Result<Vec<Value>, CommandError> {
    if !cx.can("vendor.decline_portal_details") {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for d in details::open_held(&mut cx.tx).await? {
        let vendor_name = store::get_vendor(&mut cx.tx, d.vendor_id)
            .await?
            .map(|v| v.name)
            .unwrap_or_default();
        let mut view = company_view(&d);
        view["vendor_name"] = json!(vendor_name);
        view["next"] = json!(if d.create_attempt.is_some() {
            LOOK_IN_AIRWALLEX
        } else {
            CONFIRM_BY_PHONE
        });
        out.push(view);
    }
    Ok(out)
}

/// What a person does before accepting details from the portal.
pub(crate) const CONFIRM_BY_PHONE: &str = "These details came from the vendor portal. Before accepting, call the vendor at a phone number you already had on file, not one from this request or its emails, and confirm them.";

/// Lets held details go once their hold runs out, deleting the sealed
/// values. Run by the payment worker. Returns how many.
pub async fn expire(state: &crate::AppState) -> anyhow::Result<u64> {
    let now = (state.clock)();
    let mut expired = 0;
    for org in state.store.org_ids().await? {
        let mut tx = state.store.begin(org).await?;
        for (id, vendor) in details::lapsed_held(&mut tx, now).await? {
            if details::close_held(&mut tx, id, "expired", now, "payvy").await? {
                store::append_event(
                    &mut tx,
                    org,
                    "vendor.portal_payment_details_expired",
                    Some(vendor),
                    "payvy",
                    &json!({ "vendor_id": vendor, "details_id": id }),
                    now,
                )
                .await?;
                expired += 1;
            }
        }
        tx.commit().await?;
    }
    Ok(expired)
}
