//! Company-defined custom fields for bills, purchase orders and vendors.
//!
//! **Invariant:** A custom field never changes what Payvy does. No matching,
//! approval, workflow step, card choice, auto-pay limit, or payment reads one.
//! They are stored, shown, searched, filtered, and exported — nothing else.

use std::collections::{BTreeMap, HashSet};

use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::requests::mentions_bank;

pub const MAX_LIVE_DEFS: usize = 30;
pub const MAX_KEY_LEN: usize = 40;
pub const MAX_LABEL_CHARS: usize = 120;
pub const MAX_TEXT_CHARS: usize = 200;
pub const MAX_NUMBER_CHARS: usize = 40;
pub const MAX_CHOICES: usize = 200;
pub const MAX_CHOICE_CHARS: usize = 120;
pub const MAX_FILTER_SLOTS: usize = 3;
pub const MAX_FILTER_VALUES: usize = 50;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EntityKind {
    Bill,
    PurchaseOrder,
    Vendor,
}

impl EntityKind {
    pub const ALL: [Self; 3] = [Self::Bill, Self::PurchaseOrder, Self::Vendor];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Bill => "bill",
            Self::PurchaseOrder => "purchase_order",
            Self::Vendor => "vendor",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "bill" => Some(Self::Bill),
            "purchase_order" => Some(Self::PurchaseOrder),
            "vendor" => Some(Self::Vendor),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FieldKind {
    Text,
    Number,
    Date,
    Boolean,
    Choice,
}

impl FieldKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Number => "number",
            Self::Date => "date",
            Self::Boolean => "boolean",
            Self::Choice => "choice",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "text" => Some(Self::Text),
            "number" => Some(Self::Number),
            "date" => Some(Self::Date),
            "boolean" => Some(Self::Boolean),
            "choice" => Some(Self::Choice),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChoiceOption {
    pub value: String,
    #[serde(default)]
    pub retired: bool,
}

/// Per-entity required flags. Only entities present in `applies_to` may be true.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RequiredByEntity {
    #[serde(default)]
    pub bill: bool,
    #[serde(default)]
    pub purchase_order: bool,
    #[serde(default)]
    pub vendor: bool,
}

impl RequiredByEntity {
    pub fn get(&self, entity: EntityKind) -> bool {
        match entity {
            EntityKind::Bill => self.bill,
            EntityKind::PurchaseOrder => self.purchase_order,
            EntityKind::Vendor => self.vendor,
        }
    }

    pub fn validate_against(&self, applies_to: &[EntityKind]) -> Result<(), String> {
        for entity in EntityKind::ALL {
            if self.get(entity) && !applies_to.contains(&entity) {
                return Err(format!(
                    "required.{} cannot be true when the field does not apply to {}",
                    entity.as_str(),
                    entity.as_str()
                ));
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FieldDef {
    pub id: Uuid,
    pub key: String,
    pub label: String,
    pub applies_to: Vec<EntityKind>,
    pub kind: FieldKind,
    pub choices: Vec<ChoiceOption>,
    pub required: RequiredByEntity,
    pub position: i32,
    /// Vendors see this field's value on their invoices. Off unless a person
    /// turns it on. Display only: it never changes a workflow, a match, or a payment.
    #[serde(default)]
    pub vendor_visible: bool,
    pub retired_at: Option<DateTime<Utc>>,
}

impl FieldDef {
    pub fn is_live(&self) -> bool {
        self.retired_at.is_none()
    }

    pub fn applies(&self, entity: EntityKind) -> bool {
        self.applies_to.contains(&entity)
    }

    pub fn is_required(&self, entity: EntityKind) -> bool {
        self.is_live() && self.applies(entity) && self.required.get(entity)
    }
}

/// Detects bank account, ABA routing, or payment card number patterns in text
/// or numeric strings so bank details cannot be hidden in custom fields.
///
/// Refuses:
/// - Any contiguous run of 8 or more ASCII digits (covers 9-digit US ABA
///   routing numbers and 8–17 digit bank account numbers, while still allowing
///   normal 4–7 digit job/cost-centre numbers and years like `JOB-2026`).
/// - Any sequence of digits separated only by single spaces or hyphens whose
///   total digit count is 13–19 (covers formatted payment card numbers like
///   `4111-1111-1111-1111` or `4111 1111 1111 1111`).
pub fn looks_like_bank_or_card_number(s: &str) -> bool {
    let mut contiguous_digits = 0usize;
    let mut grouped_digits = 0usize;
    let mut prev_sep = false;

    for ch in s.chars() {
        if ch.is_ascii_digit() {
            contiguous_digits += 1;
            grouped_digits += 1;
            prev_sep = false;
            if contiguous_digits >= 8 {
                return true;
            }
        } else if (ch == ' ' || ch == '-') && grouped_digits > 0 && !prev_sep {
            contiguous_digits = 0;
            prev_sep = true;
        } else {
            if (13..=19).contains(&grouped_digits) {
                return true;
            }
            contiguous_digits = 0;
            grouped_digits = 0;
            prev_sep = false;
        }
    }
    (13..=19).contains(&grouped_digits)
}

pub fn check_no_bank_details(what: &str, s: &str) -> Result<(), String> {
    if mentions_bank(s) {
        return Err(format!(
            "{what} must not ask for or store bank details (routing, account, IBAN, SWIFT, etc.)"
        ));
    }
    if looks_like_bank_or_card_number(s) {
        return Err(format!(
            "{what} must not contain a card, account, or routing number"
        ));
    }
    Ok(())
}

pub fn validate_key(raw: &str) -> Result<String, String> {
    if raw.is_empty() || raw.len() > MAX_KEY_LEN {
        return Err(format!("key must be 1 to {MAX_KEY_LEN} characters"));
    }
    if !raw
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
    {
        return Err("key must contain only lowercase letters a-z, digits 0-9, and _".into());
    }
    check_no_bank_details("key", raw)?;
    Ok(raw.to_owned())
}

pub fn validate_label(raw: &str) -> Result<String, String> {
    let label = raw.trim();
    let len = label.chars().count();
    if len == 0 || len > MAX_LABEL_CHARS {
        return Err(format!("label must be 1 to {MAX_LABEL_CHARS} characters"));
    }
    if label.chars().any(char::is_control) {
        return Err("label must not contain control characters".into());
    }
    check_no_bank_details("label", label)?;
    Ok(label.to_owned())
}

pub fn validate_applies_to(raw: &[EntityKind]) -> Result<Vec<EntityKind>, String> {
    if raw.is_empty() {
        return Err(
            "applies_to must name at least one entity (bill, purchase_order, vendor)".into(),
        );
    }
    let mut out = Vec::new();
    for entity in EntityKind::ALL {
        if raw.contains(&entity) {
            out.push(entity);
        }
    }
    Ok(out)
}

pub fn validate_choices(
    kind: FieldKind,
    raw: &[ChoiceOption],
    existing: Option<&[ChoiceOption]>,
    require_one_live: bool,
) -> Result<Vec<ChoiceOption>, String> {
    if kind != FieldKind::Choice {
        if !raw.is_empty() {
            return Err("choices are only allowed for choice fields".into());
        }
        return Ok(Vec::new());
    }
    if raw.is_empty() || raw.len() > MAX_CHOICES {
        return Err(format!(
            "choice fields must have 1 to {MAX_CHOICES} options"
        ));
    }
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(raw.len());
    for opt in raw {
        let val = opt.value.trim();
        let len = val.chars().count();
        if len == 0 || len > MAX_CHOICE_CHARS {
            return Err(format!(
                "choice option must be 1 to {MAX_CHOICE_CHARS} characters"
            ));
        }
        if val.chars().any(char::is_control) {
            return Err("choice option must not contain control characters".into());
        }
        check_no_bank_details("choice option", val)?;
        if !seen.insert(val.to_owned()) {
            return Err(format!("duplicate choice option {val:?}"));
        }
        out.push(ChoiceOption {
            value: val.to_owned(),
            retired: opt.retired,
        });
    }
    if let Some(prev) = existing {
        for old in prev {
            if !seen.contains(&old.value) {
                return Err(format!(
                    "choice option {:?} cannot be renamed or removed; mark it retired instead",
                    old.value
                ));
            }
        }
    }
    if require_one_live && !out.iter().any(|o| !o.retired) {
        return Err("choice fields must have at least one live option".into());
    }
    Ok(out)
}

fn is_valid_decimal_string(s: &str) -> bool {
    if s.is_empty() || s.len() > MAX_NUMBER_CHARS {
        return false;
    }
    let body = s.strip_prefix('-').unwrap_or(s);
    if body.is_empty() {
        return false;
    }
    match body.split_once('.') {
        Some((int_part, frac_part)) => {
            !int_part.is_empty()
                && !frac_part.is_empty()
                && int_part.bytes().all(|b| b.is_ascii_digit())
                && frac_part.bytes().all(|b| b.is_ascii_digit())
        }
        None => body.bytes().all(|b| b.is_ascii_digit()),
    }
}

/// Validates a single value against `def` for a write.
/// Returns `Ok(None)` when the caller passed `null` or an empty string to clear it.
pub fn validate_write_value(def: &FieldDef, value: &Value) -> Result<Option<Value>, String> {
    if value.is_null() {
        return Ok(None);
    }
    match def.kind {
        FieldKind::Text => {
            let s = value
                .as_str()
                .ok_or_else(|| format!("custom field {:?} must be text", def.key))?;
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return Ok(None);
            }
            if trimmed.chars().count() > MAX_TEXT_CHARS {
                return Err(format!(
                    "custom field {:?} can be at most {MAX_TEXT_CHARS} characters",
                    def.key
                ));
            }
            if trimmed.chars().any(char::is_control) {
                return Err(format!(
                    "custom field {:?} must not contain control characters",
                    def.key
                ));
            }
            check_no_bank_details(&format!("custom field {:?}", def.key), trimmed)?;
            Ok(Some(Value::String(trimmed.to_owned())))
        }
        FieldKind::Number => {
            let s = value.as_str().ok_or_else(|| {
                format!("custom field {:?} must be a decimal number string", def.key)
            })?;
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return Ok(None);
            }
            if !is_valid_decimal_string(trimmed) {
                return Err(format!(
                    "custom field {:?} must be a valid decimal number string",
                    def.key
                ));
            }
            if looks_like_bank_or_card_number(trimmed) {
                return Err(format!(
                    "custom field {:?} must not contain a card, account, or routing number",
                    def.key
                ));
            }
            Ok(Some(Value::String(trimmed.to_owned())))
        }
        FieldKind::Date => {
            let s = value
                .as_str()
                .ok_or_else(|| format!("custom field {:?} must be a YYYY-MM-DD date", def.key))?;
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return Ok(None);
            }
            if trimmed.len() != 10 || NaiveDate::parse_from_str(trimmed, "%Y-%m-%d").is_err() {
                return Err(format!(
                    "custom field {:?} must be a YYYY-MM-DD date",
                    def.key
                ));
            }
            Ok(Some(Value::String(trimmed.to_owned())))
        }
        FieldKind::Boolean => {
            let b = value
                .as_bool()
                .ok_or_else(|| format!("custom field {:?} must be true or false", def.key))?;
            Ok(Some(Value::Bool(b)))
        }
        FieldKind::Choice => {
            let s = value
                .as_str()
                .ok_or_else(|| format!("custom field {:?} must be a choice string", def.key))?;
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return Ok(None);
            }
            match def.choices.iter().find(|o| o.value == trimmed) {
                Some(opt) if !opt.retired => Ok(Some(Value::String(opt.value.clone()))),
                Some(_) => Err(format!(
                    "choice {:?} for custom field {:?} is retired",
                    trimmed, def.key
                )),
                None => Err(format!(
                    "value {:?} is not an allowed choice for custom field {:?}",
                    trimmed, def.key
                )),
            }
        }
    }
}

/// Checks whether a stored value (including historical retired choice options
/// or PO sender metadata) is valid for `def`.
pub fn is_recognised_stored_value(def: &FieldDef, value: &Value) -> bool {
    match def.kind {
        FieldKind::Text => value
            .as_str()
            .is_some_and(|s| !s.trim().is_empty() && s.trim().chars().count() <= MAX_TEXT_CHARS),
        FieldKind::Number => value.as_str().is_some_and(is_valid_decimal_string),
        FieldKind::Date => value
            .as_str()
            .is_some_and(|s| s.len() == 10 && NaiveDate::parse_from_str(s, "%Y-%m-%d").is_ok()),
        FieldKind::Boolean => value.is_boolean(),
        FieldKind::Choice => value
            .as_str()
            .is_some_and(|s| def.choices.iter().any(|o| o.value == s)),
    }
}

/// Active definitions indexed by key, preferring live definitions over retired
/// ones if a retired key was later reused.
pub fn effective_defs_for(defs: &[FieldDef], entity: EntityKind) -> Vec<&FieldDef> {
    let mut by_key: BTreeMap<&str, &FieldDef> = BTreeMap::new();
    for d in defs.iter().filter(|d| d.applies(entity)) {
        match by_key.get(d.key.as_str()) {
            None => {
                by_key.insert(d.key.as_str(), d);
            }
            Some(prev) if !prev.is_live() && d.is_live() => {
                by_key.insert(d.key.as_str(), d);
            }
            Some(_) => {}
        }
    }
    let mut ordered: Vec<&FieldDef> = by_key.into_values().collect();
    ordered.sort_by(|a, b| a.position.cmp(&b.position).then_with(|| a.key.cmp(&b.key)));
    ordered
}

pub struct WriteOutcome {
    /// Complete JSON object to persist (preserves any untouched keys, including
    /// undefined sender metadata on purchase orders).
    pub merged: Value,
    /// Defined custom field values before the write (for `*.custom_changed`).
    pub before: Map<String, Value>,
    /// Defined custom field values after the write (for `*.custom_changed`).
    pub after: Map<String, Value>,
    pub changed: bool,
}

/// Validates and merges incoming custom field updates onto `existing`.
///
/// - Unknown keys are refused.
/// - Retired fields are refused on write.
/// - `enforce_required`: true for person callers on create/update; false for
///   agents, email import, extraction, and the PO sender path.
pub fn validate_and_merge_write(
    defs: &[FieldDef],
    entity: EntityKind,
    existing: &Value,
    incoming: Option<&Value>,
    enforce_required: bool,
) -> Result<WriteOutcome, String> {
    let entity_defs = effective_defs_for(defs, entity);
    let mut merged = existing.as_object().cloned().unwrap_or_default();

    let before = defined_snapshot(&entity_defs, &merged);

    if let Some(inc) = incoming {
        let obj = inc
            .as_object()
            .ok_or_else(|| "custom must be an object".to_owned())?;
        for (k, v) in obj {
            let Some(def) = entity_defs.iter().copied().find(|d| d.key == *k) else {
                return Err(format!("unknown custom field {k:?}"));
            };
            if !def.is_live() {
                return Err(format!(
                    "custom field {k:?} is retired and cannot be modified"
                ));
            }
            match validate_write_value(def, v)? {
                Some(norm) => {
                    merged.insert(k.clone(), norm);
                }
                None => {
                    merged.remove(k);
                }
            }
        }
    }

    if enforce_required {
        for def in &entity_defs {
            if def.is_required(entity) {
                let present = merged.get(&def.key).is_some_and(|v| !v.is_null());
                if !present {
                    return Err(format!("missing required custom field: {}", def.label));
                }
            }
        }
    }

    let after = defined_snapshot(&entity_defs, &merged);
    let changed = before != after;
    Ok(WriteOutcome {
        merged: Value::Object(merged),
        before,
        after,
        changed,
    })
}

fn defined_snapshot(entity_defs: &[&FieldDef], raw: &Map<String, Value>) -> Map<String, Value> {
    let mut out = Map::new();
    for def in entity_defs {
        if let Some(v) = raw.get(&def.key)
            && !v.is_null()
        {
            out.insert(def.key.clone(), v.clone());
        }
    }
    out
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ProjectedField {
    pub key: String,
    pub label: String,
    pub kind: FieldKind,
    pub value: Option<Value>,
    pub retired: bool,
    pub required: bool,
    pub missing: bool,
    pub unrecognised: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectedCustom {
    /// Defined keys with stored values only.
    pub custom: Map<String, Value>,
    /// Ordered entries in definition order (`position ASC, key ASC`).
    pub fields: Vec<ProjectedField>,
    /// Live required fields that have no value on this entity.
    pub missing_required: Vec<Value>,
    /// Defined keys whose stored value doesn't match the definition (e.g. PO sender metadata).
    pub unrecognised: Vec<String>,
    /// Keys stored on the entity with no matching definition (e.g. PO sender metadata).
    pub other_metadata: Map<String, Value>,
}

pub fn project_read(defs: &[FieldDef], entity: EntityKind, raw: &Value) -> ProjectedCustom {
    let entity_defs = effective_defs_for(defs, entity);
    let raw_map = raw.as_object();
    let mut custom = Map::new();
    let mut fields = Vec::new();
    let mut missing_required = Vec::new();
    let mut unrecognised = Vec::new();
    let mut known_keys = HashSet::new();

    for def in &entity_defs {
        known_keys.insert(def.key.as_str());
        let stored = raw_map
            .and_then(|m| m.get(&def.key))
            .filter(|v| !v.is_null());
        let is_unrecognised = stored.is_some_and(|v| !is_recognised_stored_value(def, v));
        let missing = def.is_required(entity) && stored.is_none();

        if let Some(v) = stored {
            custom.insert(def.key.clone(), v.clone());
        }
        if is_unrecognised {
            unrecognised.push(def.key.clone());
        }
        if missing {
            missing_required.push(json!({ "key": def.key, "label": def.label }));
        }
        // Include every live field, plus any retired field that still has a stored value.
        if def.is_live() || stored.is_some() {
            fields.push(ProjectedField {
                key: def.key.clone(),
                label: def.label.clone(),
                kind: def.kind,
                value: stored.cloned(),
                retired: !def.is_live(),
                required: def.is_required(entity),
                missing,
                unrecognised: is_unrecognised,
            });
        }
    }

    let mut other_metadata = Map::new();
    if let Some(m) = raw_map {
        for (k, v) in m {
            if !known_keys.contains(k.as_str()) {
                other_metadata.insert(k.clone(), v.clone());
            }
        }
    }

    ProjectedCustom {
        custom,
        fields,
        missing_required,
        unrecognised,
        other_metadata,
    }
}

/// Up to 3 static SQL filter slots: `(field_key, allowed_exact_text_values)`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CustomFilterSlots {
    pub slots: [Option<(String, Vec<String>)>; MAX_FILTER_SLOTS],
}

impl CustomFilterSlots {
    pub fn key(&self, idx: usize) -> Option<&str> {
        self.slots[idx].as_ref().map(|(k, _)| k.as_str())
    }

    pub fn vals(&self, idx: usize) -> Option<&[String]> {
        self.slots[idx].as_ref().map(|(_, v)| v.as_slice())
    }
}

fn filter_scalar_to_text(def: &FieldDef, v: &Value) -> Result<String, String> {
    match def.kind {
        FieldKind::Text | FieldKind::Choice => {
            let s = v
                .as_str()
                .ok_or_else(|| format!("filter for custom field {:?} must be text", def.key))?;
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return Err(format!(
                    "filter value for custom field {:?} cannot be empty",
                    def.key
                ));
            }
            Ok(trimmed.to_owned())
        }
        FieldKind::Number => {
            let s = v.as_str().ok_or_else(|| {
                format!(
                    "filter for custom field {:?} must be a decimal number string",
                    def.key
                )
            })?;
            let trimmed = s.trim();
            if !is_valid_decimal_string(trimmed) {
                return Err(format!(
                    "filter value for custom field {:?} must be a decimal number string",
                    def.key
                ));
            }
            Ok(trimmed.to_owned())
        }
        FieldKind::Date => {
            let s = v.as_str().ok_or_else(|| {
                format!(
                    "filter for custom field {:?} must be a YYYY-MM-DD date",
                    def.key
                )
            })?;
            let trimmed = s.trim();
            if trimmed.len() != 10 || NaiveDate::parse_from_str(trimmed, "%Y-%m-%d").is_err() {
                return Err(format!(
                    "filter value for custom field {:?} must be a YYYY-MM-DD date",
                    def.key
                ));
            }
            Ok(trimmed.to_owned())
        }
        FieldKind::Boolean => match v {
            Value::Bool(b) => Ok(if *b { "true" } else { "false" }.to_owned()),
            Value::String(s) if s == "true" || s == "false" => Ok(s.clone()),
            _ => Err(format!(
                "filter for custom field {:?} must be true or false",
                def.key
            )),
        },
    }
}

/// Parses `custom: { key: value | [values] }` into at most 3 static filter slots.
pub fn parse_filter_slots(
    defs: &[FieldDef],
    entity: EntityKind,
    raw: Option<&Value>,
) -> Result<CustomFilterSlots, String> {
    let Some(raw) = raw else {
        return Ok(CustomFilterSlots::default());
    };
    if raw.is_null() {
        return Ok(CustomFilterSlots::default());
    }
    let obj = raw
        .as_object()
        .ok_or_else(|| "custom filter must be an object".to_owned())?;
    if obj.len() > MAX_FILTER_SLOTS {
        return Err(format!(
            "at most {MAX_FILTER_SLOTS} custom field filters can be combined in one request"
        ));
    }
    let entity_defs = effective_defs_for(defs, entity);
    let mut out = CustomFilterSlots::default();
    for (idx, (k, v)) in obj.iter().enumerate() {
        let Some(def) = entity_defs.iter().copied().find(|d| d.key == *k) else {
            return Err(format!("unknown custom field {k:?}"));
        };
        let vals = match v {
            Value::Array(arr) => {
                if arr.is_empty() || arr.len() > MAX_FILTER_VALUES {
                    return Err(format!(
                        "filter for custom field {k:?} must list 1 to {MAX_FILTER_VALUES} values"
                    ));
                }
                let mut list = Vec::with_capacity(arr.len());
                for item in arr {
                    list.push(filter_scalar_to_text(def, item)?);
                }
                list
            }
            other => vec![filter_scalar_to_text(def, other)?],
        };
        out.slots[idx] = Some((k.clone(), vals));
    }
    Ok(out)
}

/// Returns keys of all `text` fields applying to `entity` (for `q` search).
pub fn text_keys_for(defs: &[FieldDef], entity: EntityKind) -> Vec<String> {
    effective_defs_for(defs, entity)
        .into_iter()
        .filter(|d| d.kind == FieldKind::Text)
        .map(|d| d.key.clone())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn def(key: &str, kind: FieldKind) -> FieldDef {
        FieldDef {
            id: Uuid::new_v4(),
            key: key.to_owned(),
            label: key.replace('_', " "),
            applies_to: vec![
                EntityKind::Bill,
                EntityKind::PurchaseOrder,
                EntityKind::Vendor,
            ],
            kind,
            choices: if kind == FieldKind::Choice {
                vec![
                    ChoiceOption {
                        value: "ops".into(),
                        retired: false,
                    },
                    ChoiceOption {
                        value: "eng".into(),
                        retired: false,
                    },
                    ChoiceOption {
                        value: "legacy".into(),
                        retired: true,
                    },
                ]
            } else {
                Vec::new()
            },
            required: RequiredByEntity::default(),
            position: 0,
            vendor_visible: false,
            retired_at: None,
        }
    }

    #[test]
    fn key_and_label_rules_and_bank_detail_refusals() {
        assert_eq!(validate_key("job_number_1").unwrap(), "job_number_1");
        assert!(validate_key("").is_err());
        assert!(validate_key(&"a".repeat(41)).is_err());
        assert!(validate_key("JobNumber").is_err());
        assert!(validate_key("job-number").is_err());
        assert!(validate_key("routing_number").is_err());
        assert!(validate_key("iban_code").is_err());
        assert!(validate_key("bank_account").is_err());

        assert_eq!(validate_label("  Job number  ").unwrap(), "Job number");
        assert!(validate_label("   ").is_err());
        assert!(validate_label("ABA Routing").is_err());
        assert!(validate_label("Bank Account Number").is_err());
        assert!(validate_label("Card 4111-1111-1111-1111").is_err());
    }

    #[test]
    fn bank_and_card_number_detection_allows_job_numbers_and_blocks_account_routing_cards() {
        for ok in [
            "JOB-2026",
            "CC-4100",
            "10042",
            "PRJ-1234567",
            "2026-12-04",
            "12500.50",
        ] {
            assert!(!looks_like_bank_or_card_number(ok), "should allow {ok}");
        }
        for bad in [
            "121000248",
            "000123456789",
            "12345678",
            "4111-1111-1111-1111",
            "4111 1111 1111 1111",
            "3782-822463-10005",
            "acct 121000248",
        ] {
            assert!(looks_like_bank_or_card_number(bad), "should refuse {bad}");
        }
    }

    #[test]
    fn validates_every_field_kind_and_refuses_bad_values() {
        let text_def = def("job", FieldKind::Text);
        assert_eq!(
            validate_write_value(&text_def, &json!("  JOB-2026  ")).unwrap(),
            Some(json!("JOB-2026"))
        );
        assert_eq!(
            validate_write_value(&text_def, &json!("   ")).unwrap(),
            None
        );
        assert!(validate_write_value(&text_def, &json!("a".repeat(201))).is_err());
        assert!(validate_write_value(&text_def, &json!("routing 121000248")).is_err());
        assert!(validate_write_value(&text_def, &json!("4111-1111-1111-1111")).is_err());
        assert!(validate_write_value(&text_def, &json!(42)).is_err());

        let num_def = def("cost_pct", FieldKind::Number);
        assert_eq!(
            validate_write_value(&num_def, &json!("125.50")).unwrap(),
            Some(json!("125.50"))
        );
        assert_eq!(
            validate_write_value(&num_def, &json!("-42")).unwrap(),
            Some(json!("-42"))
        );
        assert!(validate_write_value(&num_def, &json!(125.5)).is_err());
        assert!(validate_write_value(&num_def, &json!("abc")).is_err());
        assert!(validate_write_value(&num_def, &json!("121000248")).is_err());

        let date_def = def("start_date", FieldKind::Date);
        assert_eq!(
            validate_write_value(&date_def, &json!("2026-12-04")).unwrap(),
            Some(json!("2026-12-04"))
        );
        assert!(validate_write_value(&date_def, &json!("12/04/2026")).is_err());
        assert!(validate_write_value(&date_def, &json!("2026-02-30")).is_err());

        let bool_def = def("billable", FieldKind::Boolean);
        assert_eq!(
            validate_write_value(&bool_def, &json!(true)).unwrap(),
            Some(json!(true))
        );
        assert!(validate_write_value(&bool_def, &json!("true")).is_err());

        let choice_def = def("dept", FieldKind::Choice);
        assert_eq!(
            validate_write_value(&choice_def, &json!("ops")).unwrap(),
            Some(json!("ops"))
        );
        assert!(validate_write_value(&choice_def, &json!("legacy")).is_err());
        assert!(validate_write_value(&choice_def, &json!("unknown")).is_err());
        assert!(is_recognised_stored_value(&choice_def, &json!("legacy")));
    }

    #[test]
    fn choice_options_cannot_be_renamed_or_deleted_in_place() {
        let prev = vec![
            ChoiceOption {
                value: "ops".into(),
                retired: false,
            },
            ChoiceOption {
                value: "eng".into(),
                retired: false,
            },
        ];
        // Retiring + adding works.
        let ok = validate_choices(
            FieldKind::Choice,
            &[
                ChoiceOption {
                    value: "ops".into(),
                    retired: true,
                },
                ChoiceOption {
                    value: "eng".into(),
                    retired: false,
                },
                ChoiceOption {
                    value: "sales".into(),
                    retired: false,
                },
            ],
            Some(&prev),
            true,
        );
        assert!(ok.is_ok());

        // Renaming "ops" -> "operations" is refused.
        let renamed = validate_choices(
            FieldKind::Choice,
            &[
                ChoiceOption {
                    value: "operations".into(),
                    retired: false,
                },
                ChoiceOption {
                    value: "eng".into(),
                    retired: false,
                },
            ],
            Some(&prev),
            true,
        );
        assert!(renamed.is_err());
    }

    #[test]
    fn filter_slots_limit_to_three_and_validate_types() {
        let defs = vec![
            def("a", FieldKind::Text),
            def("b", FieldKind::Boolean),
            def("c", FieldKind::Choice),
            def("d", FieldKind::Date),
        ];
        let ok = parse_filter_slots(
            &defs,
            EntityKind::Bill,
            Some(&json!({ "a": "JOB-1", "b": true, "c": ["ops", "eng"] })),
        )
        .unwrap();
        assert_eq!(ok.key(0), Some("a"));
        assert_eq!(ok.vals(0), Some(&["JOB-1".to_owned()][..]));
        assert_eq!(ok.key(1), Some("b"));
        assert_eq!(ok.vals(1), Some(&["true".to_owned()][..]));
        assert_eq!(ok.key(2), Some("c"));
        assert_eq!(ok.vals(2), Some(&["ops".to_owned(), "eng".to_owned()][..]));

        // 4 filters refused.
        let too_many = parse_filter_slots(
            &defs,
            EntityKind::Bill,
            Some(&json!({ "a": "x", "b": true, "c": "ops", "d": "2026-12-04" })),
        );
        assert!(too_many.is_err());
    }

    /// Guardrail required by the brief: workflow, matching, duties, quantity,
    /// and cards modules in `payvy-domain` must NEVER import or reference
    /// custom fields so a custom field can never drive Payvy's behaviour.
    #[test]
    fn custom_fields_never_drive_behavior() {
        let forbidden_modules = [
            ("workflow.rs", include_str!("workflow.rs")),
            ("workflow_rules.rs", include_str!("workflow_rules.rs")),
            ("vendor_groups.rs", include_str!("vendor_groups.rs")),
            ("purchase_orders.rs", include_str!("purchase_orders.rs")),
            ("cards.rs", include_str!("cards.rs")),
            ("duties.rs", include_str!("duties.rs")),
            ("quantity.rs", include_str!("quantity.rs")),
        ];
        for (name, src) in forbidden_modules {
            assert!(
                !src.contains("custom_fields"),
                "{name} must never import or reference custom_fields"
            );
        }
    }
}
