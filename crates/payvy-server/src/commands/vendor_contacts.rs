//! A vendor's contacts and the company's vendor portal setting: the
//! company's side of the vendor portal.
//!
//! Only a person at the company adds or removes a contact, or emails one an
//! invitation (`person_only`): an agent can read them but never decides who
//! outside the company may sign in, and never emails a vendor. A contact is
//! never taken from `vendors.email`, which agents and extraction can write.

use super::{CommandError, Cx, Empty};
use chrono::Duration;
use payvy_store::portal::{self as store_portal, LinkKind};
use payvy_store::{self as store};
use serde::{Deserialize, Deserializer};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::hash_key;

/// The events that make up a vendor's portal activity.
const ACTIVITY: [&str; 10] = [
    "vendor.contact_added",
    "vendor.contact_removed",
    "vendor.contact_access_changed",
    "vendor.portal_invited",
    "portal.signed_in",
    "portal.signed_out",
    "portal.uploaded",
    "vendor.portal_previewed",
    "vendor_api_key.created",
    "vendor_api_key.revoked",
];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VendorOnly {
    vendor_id: Uuid,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Add {
    vendor_id: Uuid,
    email: String,
    name: String,
    portal_access: Option<bool>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContactOnly {
    contact_id: Uuid,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetAccess {
    contact_id: Uuid,
    portal_access: bool,
}

/// Present (Some), present as null (Some(None)), or omitted (None).
fn present<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Option<String>>, D::Error> {
    Option::<String>::deserialize(d).map(Some)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Configure {
    enabled: bool,
    #[serde(default, deserialize_with = "present")]
    sender_name: Option<Option<String>>,
    #[serde(default, deserialize_with = "present")]
    reply_to: Option<Option<String>>,
    /// Omit to keep the current setting. Off by default.
    #[serde(default)]
    show_due_dates: Option<bool>,
    /// Omit to keep the current setting. Off by default. When on, remittance
    /// emails print the portal address as text, not as a link.
    #[serde(default)]
    show_address_on_remittances: Option<bool>,
    /// Omit to keep the current setting. Off by default: bank details a
    /// vendor contact enters take effect at once, accepted by the contact,
    /// and the vendor is always emailed (#234).
    #[serde(default)]
    require_payee_approval: Option<bool>,
}

fn not_offered() -> CommandError {
    CommandError::NotConfigured(
        "the vendor portal isn't available on this server (it needs PAYVY_PUBLIC_URL and outgoing email, and PAYVY_PORTAL not off)",
    )
}

/// A vendor's contacts, the company's portal switch, and portal activity.
pub async fn list(cx: &mut Cx<'_>, input: VendorOnly) -> Result<Value, CommandError> {
    // Another owner's vendor is "not found", like vendor.get.
    let v = super::requests::visible_vendor(cx, input.vendor_id).await?;
    let contacts = store_portal::contacts(&mut cx.tx, v.id, cx.now).await?;
    let settings = store_portal::settings(&mut cx.tx, cx.org).await?;
    let kinds: Vec<String> = ACTIVITY.iter().map(|k| (*k).to_owned()).collect();
    let activity: Vec<Value> = store::list_events_filtered(&mut cx.tx, Some(v.id), &kinds, 30)
        .await?
        .into_iter()
        .map(|e| json!(e))
        .collect();
    Ok(json!({
        "vendor_id": v.id,
        "contacts": contacts,
        "portal": {
            "enabled": settings.enabled,
            "available": cx.portal.is_some() && cx.auth.is_some(),
        },
        "activity": activity,
    }))
}

pub async fn add(cx: &mut Cx<'_>, input: Add) -> Result<Value, CommandError> {
    let email = super::remittances::valid_email(&input.email)
        .ok_or_else(|| CommandError::Invalid("email isn't an email address".into()))?;
    let name = input.name.trim();
    if name.is_empty() || name.chars().count() > 200 || name.chars().any(char::is_control) {
        return Err(CommandError::Invalid(
            "name is 1 to 200 characters, without control characters".into(),
        ));
    }
    let vendor = store::get_vendor(&mut cx.tx, input.vendor_id)
        .await?
        .ok_or(CommandError::NotFound("vendor"))?;
    if store_portal::live_contact_with_email(&mut cx.tx, vendor.id, &email).await? {
        return Err(CommandError::Conflict(format!(
            "{email} is already a contact of this vendor"
        )));
    }
    let portal_access = input.portal_access.unwrap_or(true);
    let contact = store_portal::insert_contact(
        &mut cx.tx,
        &store_portal::NewContact {
            id: Uuid::new_v4(),
            org_id: cx.org,
            vendor_id: vendor.id,
            email: &email,
            email_hash: &hash_key(&email),
            name,
            portal_access,
            added_by: &cx.actor.name,
            at: cx.now,
        },
    )
    .await?;
    cx.emit(
        "vendor.contact_added",
        vendor.id,
        json!({ "vendor_id": vendor.id, "contact_id": contact.id, "email": contact.email,
                "name": contact.name, "portal_access": portal_access }),
    )
    .await?;
    Ok(json!({ "contact": contact }))
}

/// A live contact, its row locked.
async fn live_contact(
    cx: &mut Cx<'_>,
    id: Uuid,
) -> Result<store_portal::VendorContact, CommandError> {
    let contact = store_portal::lock_contact(&mut cx.tx, id, cx.now)
        .await?
        .ok_or(CommandError::NotFound("contact"))?;
    if contact.removed_at.is_some() {
        return Err(CommandError::Conflict("that contact was removed".into()));
    }
    Ok(contact)
}

pub async fn set_access(cx: &mut Cx<'_>, input: SetAccess) -> Result<Value, CommandError> {
    let contact = live_contact(cx, input.contact_id).await?;
    if contact.portal_access == input.portal_access {
        return Err(CommandError::Conflict(if input.portal_access {
            "this contact can already sign in to the vendor portal".into()
        } else {
            "this contact already can't sign in to the vendor portal".into()
        }));
    }
    let ended = store_portal::set_contact_access(
        &mut cx.tx,
        cx.org,
        &contact,
        &hash_key(&contact.email),
        input.portal_access,
        cx.now,
    )
    .await?;
    cx.emit(
        "vendor.contact_access_changed",
        contact.vendor_id,
        json!({ "vendor_id": contact.vendor_id, "contact_id": contact.id,
                "from": contact.portal_access, "to": input.portal_access,
                "sessions_ended": ended.sessions_ended, "links_revoked": ended.links_revoked,
                "keys_revoked": ended.keys_revoked }),
    )
    .await?;
    let contact = store_portal::lock_contact(&mut cx.tx, contact.id, cx.now).await?;
    Ok(json!({ "contact": contact, "ended": ended }))
}

pub async fn remove(cx: &mut Cx<'_>, input: ContactOnly) -> Result<Value, CommandError> {
    let contact = live_contact(cx, input.contact_id).await?;
    let ended =
        store_portal::remove_contact(&mut cx.tx, cx.org, contact.id, &cx.actor.name, cx.now)
            .await?;
    cx.emit(
        "vendor.contact_removed",
        contact.vendor_id,
        json!({ "vendor_id": contact.vendor_id, "contact_id": contact.id, "email": contact.email,
                "sessions_ended": ended.sessions_ended, "links_revoked": ended.links_revoked,
                "keys_revoked": ended.keys_revoked }),
    )
    .await?;
    let contact = store_portal::lock_contact(&mut cx.tx, contact.id, cx.now).await?;
    Ok(json!({ "contact": contact, "ended": ended }))
}

/// Emails a contact a 7-day, single-use link to the portal. The mail goes
/// out only after the commit, never in preview.
pub async fn invite(cx: &mut Cx<'_>, input: ContactOnly) -> Result<Value, CommandError> {
    let (Some(portal), Some(_)) = (cx.portal, cx.auth) else {
        return Err(not_offered());
    };
    store_portal::lock_settings(&mut cx.tx, cx.org, cx.now).await?;
    if !store_portal::settings(&mut cx.tx, cx.org).await?.enabled {
        return Err(CommandError::Conflict(
            "the vendor portal is off: an Admin turns it on in Settings → Vendor portal".into(),
        ));
    }
    let contact = live_contact(cx, input.contact_id).await?;
    if !contact.portal_access {
        return Err(CommandError::Conflict(
            "this contact can't sign in to the vendor portal; allow it first".into(),
        ));
    }
    let token = crate::auth::random_token()?;
    let expires_at = cx.now + Duration::days(crate::portal::INVITE_DAYS);
    let replaced = store_portal::insert_link(
        &mut cx.tx,
        &store_portal::NewLink {
            token_hash: &hash_key(&token),
            kind: LinkKind::Invite,
            org_id: cx.org,
            vendor_id: contact.vendor_id,
            contact_id: contact.id,
            at: cx.now,
            expires_at,
        },
    )
    .await?;
    let (company, vendor, from_name, reply_to) =
        crate::portal::sender_details(&mut cx.tx, cx.org, contact.vendor_id).await?;
    let link = portal.link(&token);
    let sign_in_page = portal.sign_in_page();
    cx.mail_after_commit.push(crate::emails::portal_invitation(
        &crate::emails::PortalLink {
            to: &contact.email,
            name: &contact.name,
            company: &company,
            vendor: &vendor,
            link: &link,
            sign_in_page: &sign_in_page,
            from_name: &from_name,
            reply_to: reply_to.as_deref(),
            lasts: "7 days",
        },
    ));
    cx.emit(
        "vendor.portal_invited",
        contact.vendor_id,
        json!({ "vendor_id": contact.vendor_id, "contact_id": contact.id, "email": contact.email,
                "expires_at": expires_at, "replaced": replaced }),
    )
    .await?;
    let contact = store_portal::lock_contact(&mut cx.tx, contact.id, cx.now).await?;
    Ok(json!({ "contact": contact, "expires_at": expires_at }))
}

pub async fn settings(cx: &mut Cx<'_>, _: Empty) -> Result<Value, CommandError> {
    let s = store_portal::settings(&mut cx.tx, cx.org).await?;
    let reply_to = store::remittance_settings(&mut cx.tx, cx.org)
        .await?
        .reply_to;
    Ok(json!({
        "settings": { "enabled": s.enabled, "sender_name": s.sender_name, "reply_to": reply_to,
                      "show_due_dates": s.show_due_dates,
                      "show_address_on_remittances": s.show_address_on_remittances,
                      "require_payee_approval": s.require_payee_approval,
                      "updated_at": s.updated_at, "updated_by": s.updated_by },
        "uploads": store::portal_uploads::settings(&mut cx.tx, cx.org).await?,
        "available": cx.portal.is_some() && cx.auth.is_some(),
        "sign_in_page": cx.portal.map(crate::portal::Portal::sign_in_page),
        "sender": super::remittances::sender(cx),
    }))
}

pub async fn configure(cx: &mut Cx<'_>, input: Configure) -> Result<Value, CommandError> {
    let sender_name = match input.sender_name {
        Some(Some(raw)) => {
            let name = raw.trim().to_owned();
            if name.is_empty()
                || name.chars().count() > 80
                || name
                    .chars()
                    .any(|c| c.is_control() || matches!(c, '"' | '<' | '>' | '\\'))
            {
                return Err(CommandError::Invalid(
                    "sender_name is 1 to 80 characters, without quotes, angle brackets or control characters"
                        .into(),
                ));
            }
            Some(Some(name))
        }
        other => other,
    };
    let reply_to = match input.reply_to {
        Some(Some(raw)) => Some(Some(super::remittances::valid_email(&raw).ok_or_else(
            || CommandError::Invalid("reply_to isn't an email address".into()),
        )?)),
        other => other,
    };
    if input.enabled && (cx.portal.is_none() || cx.auth.is_none()) {
        return Err(not_offered());
    }
    store::lock_organization(&mut cx.tx, cx.org).await?;
    store_portal::lock_settings(&mut cx.tx, cx.org, cx.now).await?;
    let old = store_portal::settings(&mut cx.tx, cx.org).await?;
    let remit = store::remittance_settings(&mut cx.tx, cx.org).await?;
    let new_sender = sender_name.unwrap_or_else(|| old.sender_name.clone());
    let new_reply_to = reply_to.unwrap_or_else(|| remit.reply_to.clone());
    let show_due_dates = input.show_due_dates.unwrap_or(old.show_due_dates);
    let show_address_on_remittances = input
        .show_address_on_remittances
        .unwrap_or(old.show_address_on_remittances);
    let require_payee_approval = input
        .require_payee_approval
        .unwrap_or(old.require_payee_approval);
    if old.enabled == input.enabled
        && old.sender_name == new_sender
        && remit.reply_to == new_reply_to
        && old.show_due_dates == show_due_dates
        && old.show_address_on_remittances == show_address_on_remittances
        && old.require_payee_approval == require_payee_approval
    {
        return Err(CommandError::Conflict(
            "vendor portal settings are already the same".into(),
        ));
    }
    store_portal::set_settings(
        &mut cx.tx,
        cx.org,
        &store_portal::PortalSettingsWrite {
            enabled: input.enabled,
            sender_name: new_sender.as_deref(),
            show_due_dates,
            show_address_on_remittances,
            require_payee_approval,
        },
        cx.now,
        &cx.actor.name,
    )
    .await?;
    if remit.reply_to != new_reply_to {
        store::set_remittance_settings(
            &mut cx.tx,
            cx.org,
            remit.enabled,
            new_reply_to.as_deref(),
            cx.now,
            &cx.actor.name,
        )
        .await?;
    }
    // Off means off at once: no session, unused link or vendor API key survives to come
    // back if it is turned on again.
    let (sessions_ended, links_revoked, keys_revoked) = if old.enabled && !input.enabled {
        store_portal::end_all(&mut cx.tx, cx.org, cx.now).await?
    } else {
        (0, 0, 0)
    };
    cx.emit(
        "vendor_portal.configured",
        cx.org,
        json!({
            "from": { "enabled": old.enabled, "sender_name": old.sender_name, "reply_to": remit.reply_to,
                      "show_due_dates": old.show_due_dates,
                      "show_address_on_remittances": old.show_address_on_remittances,
                      "require_payee_approval": old.require_payee_approval },
            "to": { "enabled": input.enabled, "sender_name": new_sender, "reply_to": new_reply_to,
                    "show_due_dates": show_due_dates,
                    "show_address_on_remittances": show_address_on_remittances,
                    "require_payee_approval": require_payee_approval },
            "sessions_ended": sessions_ended, "links_revoked": links_revoked,
            "keys_revoked": keys_revoked,
        }),
    )
    .await?;
    settings(cx, Empty {}).await
}
