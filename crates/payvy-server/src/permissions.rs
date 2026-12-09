//! Roles are read from storage on each call, not trusted from a cookie or
//! request body. The bootstrap server credential is explicitly distinguished
//! from a person named "admin". Agent permissions retain their registry gates.
use crate::{Actor, AppState};
use payvy_domain::{
    commands::{COMMANDS, CommandSpec},
    permissions::{Permission, Role},
};
use payvy_store::{self as store, ActorKind};

pub async fn roles(tx: &mut store::Tx, actor: &Actor) -> anyhow::Result<Vec<Role>> {
    if actor.bootstrap {
        return Ok(vec![Role::Admin]);
    }
    // A vendor contact is nobody at the company: it holds no company role,
    // whatever its name. A vendor API key is the same.
    if actor.kind == ActorKind::VendorContact || actor.kind == ActorKind::VendorKey {
        return Ok(Vec::new());
    }
    store::actor_roles(tx, actor.org_id, &actor.name).await
}
pub fn allowed(actor: &Actor, roles: &[Role], spec: &CommandSpec) -> bool {
    // The vendor portal is its own world: a vendor contact runs only
    // `portal.*` commands, and only a vendor contact runs them. No person,
    // agent, connection or bootstrap credential reaches them, and no vendor
    // contact reaches anything else.
    let portal_command = spec.permission == Permission::Portal;
    if actor.kind == ActorKind::VendorKey {
        // The listed portal reads only: never a portal write, never the
        // key-management commands (a key cannot list, make or revoke keys),
        // and no portal command that isn't on the list.
        return portal_command
            && spec.tier == payvy_domain::commands::RiskTier::Read
            && payvy_domain::commands::VENDOR_KEY_COMMANDS.contains(&spec.name)
            && actor.portal.is_some()
            && actor.vendor_key_id.is_some();
    }
    if portal_command && actor.preview_vendor().is_some() {
        // A person previewing a vendor's portal (`vendor.portal_preview`):
        // the listed portal reads only, never a write, and only someone
        // with a company role. Which vendor they may see is checked where
        // the read enters (`portal_commands::enter`).
        return actor.kind == ActorKind::Person
            && spec.tier == payvy_domain::commands::RiskTier::Read
            && payvy_domain::commands::PORTAL_PREVIEW_COMMANDS.contains(&spec.name)
            && Permission::Request.allows(roles);
    }
    if actor.kind == ActorKind::VendorContact || portal_command {
        return actor.kind == ActorKind::VendorContact && portal_command && actor.portal.is_some();
    }
    if actor.kind == ActorKind::Agent {
        if spec.person_only {
            return false;
        }
        if actor.is_read_only() {
            return spec.tier == payvy_domain::commands::RiskTier::Read;
        }
        true
    } else {
        spec.permission.allows(roles)
    }
}
pub async fn visible(state: &AppState, actor: &Actor) -> anyhow::Result<Vec<&'static CommandSpec>> {
    let mut tx = state.store.begin(actor.org_id).await?;
    let roles = roles(&mut tx, actor).await?;
    Ok(COMMANDS
        .iter()
        .filter(|spec| allowed(actor, &roles, spec))
        .collect())
}
