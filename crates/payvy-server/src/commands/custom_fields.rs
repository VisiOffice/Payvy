//! Custom field administration commands (`custom_field.*`) and shared helpers
//! for validating and projecting custom field values on bills, POs and vendors.

use payvy_domain::custom_fields::{
    self as domain, ChoiceOption, EntityKind, FieldDef, FieldKind, MAX_LIVE_DEFS, RequiredByEntity,
    WriteOutcome,
};
use payvy_store::{ActorKind, custom_fields as db};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use super::{CommandError, Cx, requests};

// ── Shared helpers for bills, POs, and vendors ──────────────────────────────

pub async fn load_defs(cx: &mut Cx<'_>) -> Result<Vec<FieldDef>, CommandError> {
    Ok(db::list_defs(&mut cx.tx, true).await?)
}

/// Validates and merges incoming custom field updates.
/// `required` is enforced ONLY for person callers (never for agents, email
/// import, extraction, or the PO sender path).
pub fn validate_write(
    cx: &Cx<'_>,
    defs: &[FieldDef],
    entity: EntityKind,
    existing: &Value,
    incoming: Option<&Value>,
) -> Result<WriteOutcome, CommandError> {
    let enforce_required = cx.actor.kind == ActorKind::Person;
    domain::validate_and_merge_write(defs, entity, existing, incoming, enforce_required)
        .map_err(CommandError::Invalid)
}

/// Attaches projected `custom`, ordered `custom_fields`, and
/// `missing_required_custom` onto an entity JSON object. For purchase orders,
/// also attaches `other_metadata` and `custom_unrecognised`.
pub fn attach_read_fields(
    target: &mut Value,
    defs: &[FieldDef],
    entity: EntityKind,
    raw: &Value,
    include_other_metadata: bool,
) {
    let proj = domain::project_read(defs, entity, raw);
    target["custom"] = Value::Object(proj.custom);
    target["custom_fields"] = json!(proj.fields);
    target["missing_required_custom"] = Value::Array(proj.missing_required);
    if include_other_metadata {
        target["other_metadata"] = Value::Object(proj.other_metadata);
        target["custom_unrecognised"] = json!(proj.unrecognised);
    }
}

pub fn parse_filter(
    defs: &[FieldDef],
    entity: EntityKind,
    raw: Option<&Value>,
) -> Result<domain::CustomFilterSlots, CommandError> {
    domain::parse_filter_slots(defs, entity, raw).map_err(CommandError::Invalid)
}

// ── Commands ────────────────────────────────────────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct List {
    #[serde(default)]
    include_retired: bool,
    applies_to: Option<EntityKind>,
}

pub async fn list(cx: &mut Cx<'_>, input: List) -> Result<Value, CommandError> {
    let company_wide = requests::company_wide(cx);
    let mut defs = db::list_defs(&mut cx.tx, input.include_retired).await?;
    if !company_wide {
        // Vendor owners see only custom fields that apply to vendors.
        defs.retain(|d| d.applies(EntityKind::Vendor));
    }
    if let Some(entity) = input.applies_to {
        defs.retain(|d| d.applies(entity));
    }
    Ok(json!({ "custom_fields": defs }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Define {
    key: String,
    label: String,
    applies_to: Vec<EntityKind>,
    kind: FieldKind,
    #[serde(default)]
    choices: Vec<ChoiceOption>,
    #[serde(default)]
    required: RequiredByEntity,
    position: Option<i32>,
    /// Vendors see this field's value on their invoices. Off when omitted.
    #[serde(default)]
    vendor_visible: bool,
}

pub async fn define(cx: &mut Cx<'_>, input: Define) -> Result<Value, CommandError> {
    let key = domain::validate_key(&input.key).map_err(CommandError::Invalid)?;
    let label = domain::validate_label(&input.label).map_err(CommandError::Invalid)?;
    let applies_to =
        domain::validate_applies_to(&input.applies_to).map_err(CommandError::Invalid)?;
    let choices = domain::validate_choices(input.kind, &input.choices, None, true)
        .map_err(CommandError::Invalid)?;
    input
        .required
        .validate_against(&applies_to)
        .map_err(CommandError::Invalid)?;

    db::lock_defs(&mut cx.tx, cx.org).await?;
    let live_count = db::count_live_defs(&mut cx.tx).await? as usize;
    if live_count >= MAX_LIVE_DEFS {
        return Err(CommandError::Conflict(format!(
            "a company can have at most {MAX_LIVE_DEFS} live custom fields; retire one before adding another"
        )));
    }

    let position = match input.position {
        Some(p) => p,
        None => db::next_position(&mut cx.tx).await?,
    };
    let id = Uuid::new_v4();
    let created = db::insert_def(
        &mut cx.tx,
        cx.org,
        &db::NewDef {
            id,
            key: &key,
            label: &label,
            applies_to: &applies_to,
            kind: input.kind,
            choices: &choices,
            required: &input.required,
            position,
            vendor_visible: input.vendor_visible,
        },
        &cx.actor.name,
        cx.now,
    )
    .await?
    .ok_or_else(|| {
        CommandError::Conflict(format!(
            "a live custom field with key {key:?} already exists"
        ))
    })?;

    cx.emit(
        "custom_field.defined",
        created.id,
        json!({
            "field_id": created.id,
            "key": created.key,
            "label": created.label,
            "applies_to": created.applies_to,
            "kind": created.kind,
            "choices": created.choices,
            "required": created.required,
            "position": created.position,
            "vendor_visible": created.vendor_visible,
        }),
    )
    .await?;

    Ok(json!({ "custom_field": created }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Update {
    field_id: Uuid,
    label: Option<String>,
    applies_to: Option<Vec<EntityKind>>,
    choices: Option<Vec<ChoiceOption>>,
    required: Option<RequiredByEntity>,
    position: Option<i32>,
    /// Omit to keep the current setting.
    #[serde(default)]
    vendor_visible: Option<bool>,
}

pub async fn update(cx: &mut Cx<'_>, input: Update) -> Result<Value, CommandError> {
    db::lock_defs(&mut cx.tx, cx.org).await?;
    let cur = db::get_def_for_update(&mut cx.tx, input.field_id)
        .await?
        .ok_or(CommandError::NotFound("custom field"))?;
    if !cur.is_live() {
        return Err(CommandError::Conflict(
            "this custom field is retired; reactivate it before editing".into(),
        ));
    }

    let label = match input.label {
        Some(l) => domain::validate_label(&l).map_err(CommandError::Invalid)?,
        None => cur.label.clone(),
    };
    let applies_to = match input.applies_to {
        Some(a) => domain::validate_applies_to(&a).map_err(CommandError::Invalid)?,
        None => cur.applies_to.clone(),
    };
    let choices = match input.choices {
        Some(c) => domain::validate_choices(cur.kind, &c, Some(&cur.choices), true)
            .map_err(CommandError::Invalid)?,
        None => cur.choices.clone(),
    };
    let required = input.required.unwrap_or_else(|| cur.required.clone());
    // Clear required flags for entities removed from applies_to only if caller
    // didn't explicitly ask to keep them true.
    required
        .validate_against(&applies_to)
        .map_err(CommandError::Invalid)?;
    let position = input.position.unwrap_or(cur.position);
    let vendor_visible = input.vendor_visible.unwrap_or(cur.vendor_visible);

    if label == cur.label
        && applies_to == cur.applies_to
        && choices == cur.choices
        && required == cur.required
        && position == cur.position
        && vendor_visible == cur.vendor_visible
    {
        return Err(CommandError::Conflict(
            "nothing changed on this custom field".into(),
        ));
    }

    let updated = db::update_def(
        &mut cx.tx,
        cur.id,
        &label,
        &applies_to,
        &choices,
        &required,
        position,
        vendor_visible,
        &cx.actor.name,
        cx.now,
    )
    .await?;

    cx.emit(
        "custom_field.updated",
        updated.id,
        json!({
            "field_id": updated.id,
            "key": updated.key,
            "from": {
                "label": cur.label,
                "applies_to": cur.applies_to,
                "choices": cur.choices,
                "required": cur.required,
                "position": cur.position,
                "vendor_visible": cur.vendor_visible,
            },
            "to": {
                "label": updated.label,
                "applies_to": updated.applies_to,
                "choices": updated.choices,
                "required": updated.required,
                "position": updated.position,
                "vendor_visible": updated.vendor_visible,
            },
        }),
    )
    .await?;

    Ok(json!({ "custom_field": updated }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FieldId {
    field_id: Uuid,
}

pub async fn retire(cx: &mut Cx<'_>, input: FieldId) -> Result<Value, CommandError> {
    db::lock_defs(&mut cx.tx, cx.org).await?;
    let cur = db::get_def_for_update(&mut cx.tx, input.field_id)
        .await?
        .ok_or(CommandError::NotFound("custom field"))?;
    if !cur.is_live() {
        return Err(CommandError::Conflict(
            "this custom field is already retired".into(),
        ));
    }
    let retired = db::retire_def(&mut cx.tx, cur.id, &cx.actor.name, cx.now).await?;
    cx.emit(
        "custom_field.retired",
        retired.id,
        json!({
            "field_id": retired.id,
            "key": retired.key,
            "label": retired.label,
        }),
    )
    .await?;
    Ok(json!({ "custom_field": retired }))
}

pub async fn reactivate(cx: &mut Cx<'_>, input: FieldId) -> Result<Value, CommandError> {
    db::lock_defs(&mut cx.tx, cx.org).await?;
    let cur = db::get_def_for_update(&mut cx.tx, input.field_id)
        .await?
        .ok_or(CommandError::NotFound("custom field"))?;
    if cur.is_live() {
        return Err(CommandError::Conflict(
            "this custom field is already live".into(),
        ));
    }
    let live_count = db::count_live_defs(&mut cx.tx).await? as usize;
    if live_count >= MAX_LIVE_DEFS {
        return Err(CommandError::Conflict(format!(
            "a company can have at most {MAX_LIVE_DEFS} live custom fields; retire one first"
        )));
    }
    let reactivated = db::reactivate_def(&mut cx.tx, cur.id, &cx.actor.name, cx.now)
        .await?
        .ok_or_else(|| {
            CommandError::Conflict(format!(
                "another live custom field already uses key {:?}",
                cur.key
            ))
        })?;
    cx.emit(
        "custom_field.reactivated",
        reactivated.id,
        json!({
            "field_id": reactivated.id,
            "key": reactivated.key,
            "label": reactivated.label,
        }),
    )
    .await?;
    Ok(json!({ "custom_field": reactivated }))
}
