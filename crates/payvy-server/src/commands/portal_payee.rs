//! Payment details from the vendor portal (#184).
//!
//! Changing where a vendor is paid is the classic AP fraud, and a vendor's
//! mailbox can be taken over. So the portal never changes payment details:
//! a vendor contact only starts a payee proposal, which a person at the
//! company accepts under the two-person payee rule (`vendor.accept_payee`).
//! Which way the details go follows how the company pays:
//!
//! - **Mercury** (`bank_invite`): Mercury emails the signed-in contact its
//!   own page for the details, through the same invitation a person sends
//!   (`payee_invites::start`/`send`, never resent). The numbers never reach
//!   Payvy. The invitation checker proposes the payee with `originated_by`
//!   the vendor contact.
//! - **Airwallex** (`held`): the contact fills in Airwallex's own
//!   beneficiary form (#212), Airwallex validates it (creating nothing),
//!   and the values are sealed under `PAYVY_SECRETS_KEY`, bound to the
//!   company and the submission, and held for a person. Only the masked
//!   display, the last four and the destination fingerprint are kept in
//!   the clear. A person declines them (deleted at once), or accepts a
//!   payee with the same fingerprint (entered after a phone call, or
//!   created from these details by #213), which closes them as accepted.
//!   A newer submission replaces them; after 30 days they expire.
//! - Any other bank: unavailable; the vendor contacts the company.
//!
//! Every portal read and write goes through the vendor contact's scope
//! (`portal_commands::enter`). Submissions are limited per vendor per day.
//! When a person accepts any payee, the vendor's other portal contacts and
//! its remittance address are told, with no link ([`accepted`]), unless the
//! person unticks "Email the vendor" when accepting.

use std::collections::BTreeMap;

use chrono::Duration;
use payvy_domain::portal_payee::{self, DetailsFacts, DetailsStatus, Route};
use payvy_pay::Method;
use payvy_store::portal::PortalScope;
use payvy_store::portal_payment_details::{self as details, NewPaymentDetails, PaymentDetails};
use payvy_store::{self as store, BankConnection};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use super::provider::{Capability, Provider};
use super::{CommandError, Cx, Empty, airwallex_beneficiaries, payee_invites, portal_commands};

/// What sealed held details are bound to, with the company.
pub(crate) fn sealed_as(id: Uuid) -> String {
    format!("portal_payment_details:{id}")
}

/// How a vendor gives details now, from how the company pays.
enum Way {
    BankInvite,
    Held(Box<BankConnection>),
    Unavailable,
}

impl Way {
    fn as_str(&self) -> &'static str {
        match self {
            Way::BankInvite => "bank_invite",
            Way::Held(_) => "form",
            Way::Unavailable => "unavailable",
        }
    }
}

async fn way(cx: &mut Cx<'_>) -> Result<Way, CommandError> {
    let Some(c) = store::live_paying_connection(&mut cx.tx).await? else {
        return Ok(Way::Unavailable);
    };
    // The bank's own page where it has one (an invitation), else its own
    // form, held for a person.
    Ok(match Provider::of(&c)? {
        p @ Provider::Mercury if p.can(Capability::InvitePayees) => Way::BankInvite,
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

/// `••4821` from a masked destination (`…4821`, `USD ACH ••4821`): exactly
/// four digits, else nothing.
fn mask(destination: &str) -> Option<String> {
    let digits: String = destination.chars().filter(char::is_ascii_digit).collect();
    (digits.len() == 4).then(|| format!("••{digits}"))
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
        "can_decline": d.route == "held" && d.outcome.is_none(),
    })
}

const LIST: i64 = 50;

/// `portal.payment_details`.
pub(super) async fn list(cx: &mut Cx<'_>, _: Empty) -> Result<Value, CommandError> {
    let scope = portal_commands::enter(cx).await?;
    let company = company_name(cx, &scope).await?;
    let rows = scope.payment_details(&mut cx.tx, LIST).await?;
    let way = way(cx).await?;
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
    let Way::Held(c) = way(cx).await? else {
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
    let Way::BankInvite = way(cx).await? else {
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
    let started = payee_invites::start(cx, scope.vendor_id(), &me.contact_email, Method::Ach)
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
    let Way::Held(c) = way(cx).await? else {
        return Err(unavailable(&company));
    };
    if input.fields.len() > MAX_FIELDS {
        return Err(CommandError::Invalid(format!(
            "at most {MAX_FIELDS} fields"
        )));
    }
    within_limit(cx, &scope).await?;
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
    Ok(json!({ "details": public_view(&row, &company) }))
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

/// After a person accepts payee `p` (in `vendor.accept_payee`'s
/// transaction): closes held portal details with the same fingerprint as
/// accepted, and tells the vendor's other portal contacts and its
/// remittance address that its payment details changed, unless the person
/// accepting unticked `notify`. The mail goes out only after the commit,
/// and carries no link.
pub(crate) async fn accepted(
    cx: &mut Cx<'_>,
    p: &store::Payee,
    notify: bool,
) -> Result<(), CommandError> {
    if let Some(fingerprint) = p.destination_fingerprint.as_deref()
        && let Some(id) = details::settle_held(
            &mut cx.tx,
            p.vendor_id,
            p.connection_id,
            fingerprint,
            p.id,
            cx.now,
            &cx.actor.name,
        )
        .await?
    {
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

/// Held details a person has yet to decide on, for Waiting on you.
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
        view["next"] = json!(CONFIRM_BY_PHONE);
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
