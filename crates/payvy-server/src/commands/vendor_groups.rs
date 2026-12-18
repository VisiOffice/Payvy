//! Vendor group commands (`vendor_group.*`, `vendor.group_*`).
//!
//! Groups are a first-class, person-only vendor attribute that workflow rules
//! may read (`"subcontractor" in vendor.groups`). Defining and retiring are
//! person-only Admin; assigning and removing vendors are person-only Prepare;
//! agents may only read.

use payvy_domain::vendor_groups as domain;
use payvy_store::{self as store, vendor_groups as db};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use super::{CommandError, Cx};

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct List {
    #[serde(default)]
    include_retired: bool,
}

pub async fn list(cx: &mut Cx<'_>, input: List) -> Result<Value, CommandError> {
    let groups = db::list_groups(&mut cx.tx, input.include_retired).await?;
    Ok(json!({ "groups": groups }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Define {
    name: String,
    description: Option<String>,
}

pub async fn define(cx: &mut Cx<'_>, input: Define) -> Result<Value, CommandError> {
    let name = domain::validate_name(&input.name).map_err(CommandError::Invalid)?;
    let description = domain::validate_description(input.description.as_deref())
        .map_err(CommandError::Invalid)?;

    db::lock_groups(&mut cx.tx, cx.org).await?;
    let live = db::count_live(&mut cx.tx).await? as usize;
    if live >= domain::MAX_LIVE_GROUPS {
        return Err(CommandError::Conflict(format!(
            "a company can have at most {} live vendor groups; retire one before adding another",
            domain::MAX_LIVE_GROUPS
        )));
    }
    let id = Uuid::new_v4();
    let group = db::insert_group(
        &mut cx.tx,
        cx.org,
        id,
        &name,
        description.as_deref(),
        &cx.actor.name,
        cx.now,
    )
    .await?
    .ok_or_else(|| {
        CommandError::Conflict(format!("a live vendor group named {name:?} already exists"))
    })?;

    cx.emit(
        "vendor_group.defined",
        group.id,
        json!({
            "group_id": group.id,
            "name": group.name,
            "description": group.description,
        }),
    )
    .await?;

    Ok(json!({ "group": group }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Retire {
    name: String,
}

pub async fn retire(cx: &mut Cx<'_>, input: Retire) -> Result<Value, CommandError> {
    let name = domain::validate_name(&input.name).map_err(CommandError::Invalid)?;
    db::lock_groups(&mut cx.tx, cx.org).await?;
    let group = db::get_live_by_name(&mut cx.tx, &name)
        .await?
        .ok_or(CommandError::NotFound("vendor group"))?;
    let retired = db::retire_group(&mut cx.tx, group.id, &cx.actor.name, cx.now)
        .await?
        .ok_or_else(|| {
            CommandError::Conflict(format!("vendor group {name:?} is already retired"))
        })?;

    cx.emit(
        "vendor_group.retired",
        retired.id,
        json!({
            "group_id": retired.id,
            "name": retired.name,
        }),
    )
    .await?;

    Ok(json!({ "group": retired }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VendorGroupMembership {
    vendor_id: Uuid,
    group: String,
}

pub async fn add_vendor(
    cx: &mut Cx<'_>,
    input: VendorGroupMembership,
) -> Result<Value, CommandError> {
    let name = domain::validate_name(&input.group).map_err(CommandError::Invalid)?;
    let vendor = store::get_vendor(&mut cx.tx, input.vendor_id)
        .await?
        .ok_or(CommandError::NotFound("vendor"))?;
    let group = db::get_live_by_name(&mut cx.tx, &name)
        .await?
        .ok_or(CommandError::NotFound("vendor group"))?;

    let inserted = db::add_member(
        &mut cx.tx,
        cx.org,
        vendor.id,
        group.id,
        &cx.actor.name,
        cx.now,
    )
    .await?;
    if !inserted {
        return Err(CommandError::Conflict(format!(
            "{} is already in group {name:?}",
            vendor.name
        )));
    }

    cx.emit(
        "vendor.group_added",
        vendor.id,
        json!({
            "vendor_id": vendor.id,
            "group_id": group.id,
            "group": group.name,
        }),
    )
    .await?;

    let groups = db::groups_for_vendor(&mut cx.tx, vendor.id).await?;
    Ok(json!({ "vendor_id": vendor.id, "groups": groups }))
}

pub async fn remove_vendor(
    cx: &mut Cx<'_>,
    input: VendorGroupMembership,
) -> Result<Value, CommandError> {
    let name = domain::validate_name(&input.group).map_err(CommandError::Invalid)?;
    let vendor = store::get_vendor(&mut cx.tx, input.vendor_id)
        .await?
        .ok_or(CommandError::NotFound("vendor"))?;
    let group = db::get_by_name_latest(&mut cx.tx, &name)
        .await?
        .ok_or(CommandError::NotFound("vendor group"))?;

    let removed = db::remove_member(&mut cx.tx, vendor.id, group.id).await?;
    if !removed {
        return Err(CommandError::Conflict(format!(
            "{} is not in group {name:?}",
            vendor.name
        )));
    }

    cx.emit(
        "vendor.group_removed",
        vendor.id,
        json!({
            "vendor_id": vendor.id,
            "group_id": group.id,
            "group": group.name,
        }),
    )
    .await?;

    let groups = db::groups_for_vendor(&mut cx.tx, vendor.id).await?;
    Ok(json!({ "vendor_id": vendor.id, "groups": groups }))
}
