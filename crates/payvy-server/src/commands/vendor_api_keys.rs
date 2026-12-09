//! Vendor API keys: a vendor's own systems call the read-only `portal.*`
//! commands with a key instead of a signed-in contact.
//!
//! A signed-in vendor contact makes and revokes its vendor's keys in the
//! portal (`portal.key_*`); the company sees the same keys on the vendor
//! page and a person there can revoke one (`vendor.key_*`). The secret is
//! returned once, by `portal.key_create`; only its hash is stored, and it
//! never appears in a list, an event, an error or a log.

use chrono::{DateTime, Duration, Utc};
use payvy_store::vendor_api_keys as store_keys;
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use super::{CommandError, Cx, Empty};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Create {
    name: String,
    #[serde(default)]
    expires_at: Option<DateTime<Utc>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Revoke {
    id: Uuid,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VendorOnly {
    vendor_id: Uuid,
}

/// A vendor's live keys at once. Revoked and expired keys don't count.
const MAX_LIVE_KEYS: i64 = 20;
/// Keys a vendor may make in 24 hours, revoked ones included, so making and
/// revoking in a loop is bounded too.
const MAX_KEYS_A_DAY: i64 = 40;
/// The longest a key lasts, and how long it lasts when nothing is asked.
const MAX_DAYS: i64 = 365;

fn valid_name(raw: &str) -> Result<String, CommandError> {
    let name = raw.trim().to_owned();
    if name.is_empty() || name.chars().count() > 80 || name.chars().any(char::is_control) {
        return Err(CommandError::Invalid(
            "name is 1 to 80 characters, without control characters".into(),
        ));
    }
    Ok(name)
}

pub async fn portal_create(cx: &mut Cx<'_>, input: Create) -> Result<Value, CommandError> {
    let scope = super::portal_commands::enter_contact(cx).await?;
    let name = valid_name(&input.name)?;
    let expires_at = match input.expires_at {
        Some(at) if at <= cx.now => {
            return Err(CommandError::Invalid(
                "expires_at must be in the future".into(),
            ));
        }
        Some(at) if at > cx.now + Duration::days(MAX_DAYS) => {
            return Err(CommandError::Invalid(
                "expires_at is at most a year from now; make a new key when this one runs out"
                    .into(),
            ));
        }
        Some(at) => at,
        None => cx.now + Duration::days(MAX_DAYS),
    };
    // Stopping a contact's access and turning the portal off revoke keys
    // for good. Both hold these rows while they do, so taking them here
    // and checking again means a key is never created behind a revoke that
    // could not see it. Settings first, then the contact, as inviting does.
    payvy_store::portal::lock_settings(&mut cx.tx, cx.org, cx.now).await?;
    payvy_store::portal::lock_contact(&mut cx.tx, scope.contact_id(), cx.now).await?;
    let scope = super::portal_commands::enter_contact(cx).await?;
    // Counted under the vendor's key lock, so two contacts creating at
    // once can't both slip under the cap.
    store_keys::lock_vendor_keys(&mut cx.tx, cx.org, scope.vendor_id()).await?;
    if store_keys::keys_created_since(
        &mut cx.tx,
        cx.org,
        scope.vendor_id(),
        cx.now - Duration::hours(24),
    )
    .await?
        >= MAX_KEYS_A_DAY
    {
        return Err(CommandError::RateLimited(format!(
            "that's {MAX_KEYS_A_DAY} API keys made in a day; try again tomorrow"
        )));
    }
    if store_keys::live_key_count(&mut cx.tx, cx.org, scope.vendor_id(), cx.now).await?
        >= MAX_LIVE_KEYS
    {
        return Err(CommandError::Conflict(format!(
            "this vendor already has {MAX_LIVE_KEYS} live API keys; revoke one first"
        )));
    }
    let (key, hash) = crate::new_vendor_api_key(cx.org)?;
    let id = Uuid::new_v4();
    store_keys::insert_vendor_api_key(
        &mut cx.tx,
        &store_keys::NewVendorApiKey {
            id,
            org_id: cx.org,
            vendor_id: scope.vendor_id(),
            contact_id: scope.contact_id(),
            name: &name,
            key_hash: &hash,
            created_by: &cx.actor.name,
            at: cx.now,
            expires_at: Some(expires_at),
        },
    )
    .await?;
    cx.emit(
        "vendor_api_key.created",
        scope.vendor_id(),
        json!({ "vendor_id": scope.vendor_id(), "contact_id": scope.contact_id(),
                "key_id": id, "name": name, "expires_at": expires_at }),
    )
    .await?;
    Ok(json!({
        "id": id,
        "name": name,
        "created_at": cx.now,
        "expires_at": expires_at,
        "key": key,
        "note": "Shown once: copy it into the vendor's system now. Payvy keeps only a hash and can't show it again. Use it as Authorization: Bearer <key> on POST /portal/api/commands/{name} or on /mcp; it reads only this vendor's invoices and payments and writes nothing.",
    }))
}

pub async fn portal_list(cx: &mut Cx<'_>, _: Empty) -> Result<Value, CommandError> {
    let scope = super::portal_commands::enter_contact(cx).await?;
    let keys = store_keys::vendor_api_keys(&mut cx.tx, cx.org, scope.vendor_id()).await?;
    let keys: Vec<Value> = keys
        .iter()
        .map(|key| public_key(key, scope.contact_id()))
        .collect();
    Ok(json!({ "keys": keys }))
}

/// A key as the vendor sees it. Who at the company revoked it, the acting
/// names and the other contacts' ids are the company's, not the vendor's.
fn public_key(key: &store_keys::VendorApiKey, me: Uuid) -> Value {
    json!({
        "id": key.id,
        "name": key.name,
        "created_at": key.created_at,
        "expires_at": key.expires_at,
        "last_used_at": key.last_used_at,
        "revoked_at": key.revoked_at,
        "yours": key.contact_id == me,
    })
}

pub async fn portal_revoke(cx: &mut Cx<'_>, input: Revoke) -> Result<Value, CommandError> {
    let scope = super::portal_commands::enter_contact(cx).await?;
    let key = store_keys::lock_vendor_api_key(&mut cx.tx, cx.org, input.id)
        .await?
        .filter(|k| k.vendor_id == scope.vendor_id())
        .ok_or(CommandError::NotFound("vendor API key"))?;
    if key.revoked_at.is_some() {
        return Err(CommandError::Conflict(format!(
            "this key ({}) was already revoked",
            key.name
        )));
    }
    let key = store_keys::revoke_vendor_api_key(&mut cx.tx, cx.org, key.id, &cx.actor.name, cx.now)
        .await?;
    cx.emit(
        "vendor_api_key.revoked",
        scope.vendor_id(),
        json!({ "vendor_id": scope.vendor_id(), "contact_id": key.contact_id,
                "key_id": key.id, "name": key.name, "revoked_by": "vendor" }),
    )
    .await?;
    Ok(
        json!({ "key": public_key(&key, scope.contact_id()), "note": "The key's next call is refused. What it read stays on the record." }),
    )
}

pub async fn company_list(cx: &mut Cx<'_>, input: VendorOnly) -> Result<Value, CommandError> {
    // Another owner's vendor is "not found", like vendor.contacts.
    let v = super::requests::visible_vendor(cx, input.vendor_id).await?;
    let keys = store_keys::vendor_api_keys(&mut cx.tx, cx.org, v.id).await?;
    Ok(json!({ "vendor_id": v.id, "keys": keys }))
}

pub async fn company_revoke(cx: &mut Cx<'_>, input: Revoke) -> Result<Value, CommandError> {
    let key = store_keys::lock_vendor_api_key(&mut cx.tx, cx.org, input.id)
        .await?
        .ok_or(CommandError::NotFound("vendor API key"))?;
    if key.revoked_at.is_some() {
        return Err(CommandError::Conflict(format!(
            "this key ({}) was already revoked",
            key.name
        )));
    }
    let key = store_keys::revoke_vendor_api_key(&mut cx.tx, cx.org, key.id, &cx.actor.name, cx.now)
        .await?;
    cx.emit(
        "vendor_api_key.revoked",
        key.vendor_id,
        json!({ "vendor_id": key.vendor_id, "contact_id": key.contact_id,
                "key_id": key.id, "name": key.name, "revoked_by": "company" }),
    )
    .await?;
    Ok(
        json!({ "key": key, "note": "The key's next call is refused. What it read stays on the record." }),
    )
}
