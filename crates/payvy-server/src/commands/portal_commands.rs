//! `portal.*`: what a signed-in vendor contact runs. Only a vendor
//! contact's portal session reaches these (`permissions::allowed`), and
//! every read starts at [`enter`], the store's one door
//! (`payvy_store::portal::scope`) for `(org, vendor)`: the contact is checked
//! again inside this command's transaction, and each read binds both the
//! company and the vendor.

use super::{CommandError, Cx, Empty};
use payvy_store::portal::{self, PortalScope};
use serde_json::{Value, json};

/// The vendor contact's scope, checked now: live, allowed in, its vendor's,
/// and the company's portal on.
pub(super) async fn enter(cx: &mut Cx<'_>) -> Result<PortalScope, CommandError> {
    let Some(access) = cx.actor.portal else {
        return Err(CommandError::Forbidden(
            "only a vendor contact's portal session runs portal commands".into(),
        ));
    };
    portal::scope(&mut cx.tx, cx.org, access.vendor_id, access.contact_id)
        .await?
        .ok_or_else(|| CommandError::Forbidden("portal access has ended; sign in again".into()))
}

pub async fn whoami(cx: &mut Cx<'_>, _: Empty) -> Result<Value, CommandError> {
    let scope = enter(cx).await?;
    let me = scope
        .whoami(&mut cx.tx)
        .await?
        .ok_or(CommandError::NotFound("vendor"))?;
    Ok(json!({
        "company": { "name": me.company },
        "vendor": { "name": me.vendor },
        "contact": { "name": me.contact_name, "email": me.contact_email },
    }))
}
