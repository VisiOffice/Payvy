//! A person at the company looking at a vendor's portal as the vendor sees
//! it (`vendor.portal_preview`), read-only.
//!
//! No vendor contact is signed in: there is no portal session, no portal
//! cookie and no contact row. The actor stays the person. Opening a preview
//! is a command that records `vendor.portal_previewed` and returns a ticket
//! for that person and vendor; a call that carries it on the company's
//! command route may run the portal reads in `PORTAL_PREVIEW_COMMANDS`,
//! each scoped to the vendor through `portal::scope_for_preview` after
//! checking again that the person may see the vendor. Every other portal
//! command is refused in the dispatcher with "Preview is read-only".

use axum::http::HeaderMap;
use payvy_domain::commands::{self, PORTAL_PREVIEW_COMMANDS};
use payvy_domain::permissions::Permission;
use payvy_store::portal;
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use super::{CommandError, Cx};
use crate::{Actor, AppState};

/// `<vendor_id>:<ticket>`, on `POST /api/commands/portal.*`.
pub const PREVIEW_HEADER: &str = "x-payvy-portal-preview";

/// What every portal command outside the list answers in a preview.
pub(super) const READ_ONLY: &str = "Preview is read-only";

const ENDED: &str = "this preview has ended; open it again from the vendor's page";

/// What a ticket is bound to, besides the company: one person, one vendor.
/// The ticket is a confirm token over this, so it lasts as long (30
/// minutes) and can't be made without the server's key.
fn subject(person: &str, vendor: Uuid) -> Value {
    json!({ "person": person, "vendor_id": vendor })
}

/// The caller as a previewing person, when the call carries a preview
/// ticket for a portal command. Anything else passes through unchanged: the
/// header means nothing on a company command. An agent, a connection or a
/// key that isn't a person's is refused, as is a ticket that is another
/// person's, another vendor's, another company's, or too old.
pub fn preview_actor(
    state: &AppState,
    actor: Actor,
    command: &str,
    headers: &HeaderMap,
) -> Result<Actor, CommandError> {
    let Some(raw) = headers.get(PREVIEW_HEADER) else {
        return Ok(actor);
    };
    if !commands::find(command).is_some_and(|spec| spec.permission == Permission::Portal) {
        return Ok(actor);
    }
    if actor.kind != payvy_store::ActorKind::Person || actor.connection_id.is_some() {
        return Err(CommandError::Forbidden(
            "only a person previews a vendor's portal".into(),
        ));
    }
    let ended = || CommandError::Forbidden(ENDED.into());
    let (vendor, ticket) = raw
        .to_str()
        .ok()
        .and_then(|value| value.split_once(':'))
        .ok_or_else(ended)?;
    let vendor: Uuid = vendor.parse().map_err(|_| ended())?;
    state
        .confirm
        .check(
            ticket,
            actor.org_id,
            "vendor.portal_preview",
            &subject(&actor.name, vendor),
        )
        .map_err(|_| ended())?;
    Ok(actor.previewing(vendor))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Open {
    vendor_id: Uuid,
}

/// `vendor.portal_preview`: records that this person opened the vendor's
/// portal and hands them the ticket for its reads. A vendor the person
/// can't see is not found, like another company's.
pub(super) async fn open(cx: &mut Cx<'_>, input: Open) -> Result<Value, CommandError> {
    let vendor = super::requests::visible_vendor(cx, input.vendor_id).await?;
    let settings = portal::settings(&mut cx.tx, cx.org).await?;
    let contacts = portal::contacts(&mut cx.tx, vendor.id, cx.now)
        .await?
        .iter()
        .filter(|contact| contact.portal_access)
        .count();
    cx.emit(
        "vendor.portal_previewed",
        vendor.id,
        json!({ "vendor_id": vendor.id, "person": cx.actor.name,
                "portal_enabled": settings.enabled }),
    )
    .await?;
    // A preview of this command opens nothing, so it carries no ticket.
    let ticket = (!cx.preview).then(|| {
        cx.confirm.issue(
            cx.org,
            "vendor.portal_preview",
            &subject(&cx.actor.name, vendor.id),
        )
    });
    Ok(json!({
        "vendor": { "id": vendor.id, "name": vendor.name },
        "company": { "name": cx.company.name },
        "portal": {
            "enabled": settings.enabled,
            "available": cx.portal.is_some() && cx.auth.is_some(),
            "contacts_with_access": contacts,
        },
        "ticket": ticket,
        "ticket_expires_in_seconds": 1800,
        "header": PREVIEW_HEADER,
        "commands": PORTAL_PREVIEW_COMMANDS,
        "note": "Read-only: this is what the vendor sees. Nothing run here is sent to the vendor, and no vendor contact is signed in.",
    }))
}

/// What `portal.whoami` answers in a preview: the same company and vendor a
/// contact gets, no contact, and whether vendors can see this yet.
pub(super) async fn whoami(
    cx: &mut Cx<'_>,
    scope: &portal::PortalScope,
) -> Result<Value, CommandError> {
    let me = scope
        .whoami(&mut cx.tx)
        .await?
        .ok_or(CommandError::NotFound("vendor"))?;
    let settings = portal::settings(&mut cx.tx, cx.org).await?;
    Ok(json!({
        "company": { "name": me.company },
        "vendor": { "name": me.vendor },
        "contact": null,
        "preview": { "portal_enabled": settings.enabled },
        "office_converter_available": cx.office_converter.is_some(),
    }))
}
