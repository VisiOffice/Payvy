//! Company-defined vendor groups.
//!
//! Vendor groups are a first-class, person-only attribute on vendors that
//! workflow rules may read (`"subcontractor" in vendor.groups`). Unlike custom
//! fields (which agents, extraction, and PO senders can write and which never
//! drive behaviour), groups are only created/assigned with a person's sign-off:
//! directly by a person (`vendor_group.define`/`retire`, `vendor.group_add`/
//! `remove`), or proposed alongside workflow rules (`rule.propose`) for
//! `define` and `add` only and applied when a person Admin runs `rule.accept`.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Maximum number of live (non-retired) vendor groups a company may define.
pub const MAX_LIVE_GROUPS: usize = 50;

/// Maximum length of a vendor group name.
pub const MAX_GROUP_NAME_LEN: usize = 60;

/// Maximum length of a vendor group description.
pub const MAX_GROUP_DESC_LEN: usize = 300;

/// One company-defined vendor group. Never deleted, never renamed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VendorGroup {
    pub id: Uuid,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub created_by: String,
    pub created_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retired_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retired_by: Option<String>,
}

impl VendorGroup {
    pub fn is_live(&self) -> bool {
        self.retired_at.is_none()
    }
}

/// Validates a vendor group name: 1–60 characters of lowercase ASCII `a-z`,
/// `0-9`, `_`, or `-`, starting with a letter or digit.
pub fn validate_name(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_GROUP_NAME_LEN {
        return Err(format!(
            "group name must be 1 to {MAX_GROUP_NAME_LEN} characters of a-z, 0-9, _ or -"
        ));
    }
    let bytes = trimmed.as_bytes();
    if !(bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit()) {
        return Err("group name must start with a lowercase letter or digit".into());
    }
    if !bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'_' || *b == b'-')
    {
        return Err(format!(
            "group name {trimmed:?} must use only lowercase a-z, 0-9, _ or -"
        ));
    }
    Ok(trimmed.to_owned())
}

/// Validates an optional group description (trimmed, empty becomes None, max 300 chars).
pub fn validate_description(raw: Option<&str>) -> Result<Option<String>, String> {
    let Some(s) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    if s.chars().count() > MAX_GROUP_DESC_LEN {
        return Err(format!(
            "group description must be at most {MAX_GROUP_DESC_LEN} characters"
        ));
    }
    Ok(Some(s.to_owned()))
}

/// Maximum number of `groups.add` entries in a single rule proposal.
pub const MAX_PROPOSED_GROUP_ADDS: usize = 50;

/// Maximum number of `vendor_ids` per `groups.add` entry in a rule proposal.
pub const MAX_PROPOSED_VENDORS_PER_GROUP: usize = 500;

/// One new vendor group proposed inside `rule.propose`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProposedGroupDef {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// One group's vendor additions proposed inside `rule.propose`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProposedGroupAdd {
    pub group: String,
    pub vendor_ids: Vec<Uuid>,
}

/// Optional additive vendor group changes carried by a `rule.propose` proposal.
/// Only `define` and `add` are allowed; removing members and retiring groups
/// stay person-only commands.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProposedGroups {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub define: Vec<ProposedGroupDef>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub add: Vec<ProposedGroupAdd>,
}

impl ProposedGroups {
    pub fn is_empty(&self) -> bool {
        self.define.is_empty() && self.add.is_empty()
    }

    pub fn defined_names(&self) -> HashSet<&str> {
        self.define.iter().map(|d| d.name.as_str()).collect()
    }

    pub fn all_vendor_ids(&self) -> Vec<Uuid> {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for a in &self.add {
            for &vid in &a.vendor_ids {
                if seen.insert(vid) {
                    out.push(vid);
                }
            }
        }
        out
    }
}

/// Validates and normalizes `groups` on `rule.propose`: checks group slugs,
/// descriptions, duplicate definitions, non-empty vendor lists, and size
/// bounds. Merges duplicate `add` entries for the same group and deduplicates
/// `vendor_ids` while preserving order.
pub fn normalize_proposed_groups(raw: &ProposedGroups) -> Result<ProposedGroups, String> {
    if raw.define.len() > MAX_LIVE_GROUPS {
        return Err(format!(
            "cannot define more than {MAX_LIVE_GROUPS} vendor groups in one proposal"
        ));
    }
    let mut seen_defs = HashSet::new();
    let mut define = Vec::with_capacity(raw.define.len());
    for def in &raw.define {
        let name = validate_name(&def.name)?;
        if !seen_defs.insert(name.clone()) {
            return Err(format!("duplicate vendor group {name:?} in groups.define"));
        }
        let description = validate_description(def.description.as_deref())?;
        define.push(ProposedGroupDef { name, description });
    }

    if raw.add.len() > MAX_PROPOSED_GROUP_ADDS {
        return Err(format!(
            "cannot include more than {MAX_PROPOSED_GROUP_ADDS} entries in groups.add"
        ));
    }
    let mut add_index: HashMap<String, usize> = HashMap::new();
    let mut add: Vec<ProposedGroupAdd> = Vec::new();
    for entry in &raw.add {
        let group = validate_name(&entry.group)?;
        if entry.vendor_ids.is_empty() {
            return Err(format!(
                "groups.add for {group:?} must include at least one vendor_id"
            ));
        }
        let target = if let Some(&idx) = add_index.get(&group) {
            &mut add[idx]
        } else {
            let idx = add.len();
            add_index.insert(group.clone(), idx);
            add.push(ProposedGroupAdd {
                group: group.clone(),
                vendor_ids: Vec::new(),
            });
            &mut add[idx]
        };
        for &vid in &entry.vendor_ids {
            if !target.vendor_ids.contains(&vid) {
                target.vendor_ids.push(vid);
            }
        }
        if target.vendor_ids.len() > MAX_PROPOSED_VENDORS_PER_GROUP {
            return Err(format!(
                "groups.add for {group:?} cannot exceed {MAX_PROPOSED_VENDORS_PER_GROUP} vendors"
            ));
        }
    }

    Ok(ProposedGroups { define, add })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_group_names() {
        assert_eq!(validate_name("subcontractor").unwrap(), "subcontractor");
        assert_eq!(validate_name("  rental-2026_a ").unwrap(), "rental-2026_a");
        assert!(validate_name("").is_err());
        assert!(validate_name("   ").is_err());
        assert!(validate_name("Subcontractor").is_err());
        assert!(validate_name("-bad").is_err());
        assert!(validate_name("has space").is_err());
        assert!(validate_name(&"a".repeat(MAX_GROUP_NAME_LEN + 1)).is_err());
    }

    #[test]
    fn validates_descriptions() {
        assert_eq!(validate_description(None).unwrap(), None);
        assert_eq!(validate_description(Some("  ")).unwrap(), None);
        assert_eq!(
            validate_description(Some("  Trade subcontractors  ")).unwrap(),
            Some("Trade subcontractors".into())
        );
        assert!(validate_description(Some(&"x".repeat(MAX_GROUP_DESC_LEN + 1))).is_err());
    }

    #[test]
    fn normalizes_and_validates_proposed_groups() {
        let v1 = Uuid::new_v4();
        let v2 = Uuid::new_v4();
        let norm = normalize_proposed_groups(&ProposedGroups {
            define: vec![ProposedGroupDef {
                name: "  rental ".into(),
                description: Some("  Container rentals  ".into()),
            }],
            add: vec![
                ProposedGroupAdd {
                    group: "rental".into(),
                    vendor_ids: vec![v1, v2, v1],
                },
                ProposedGroupAdd {
                    group: " rental ".into(),
                    vendor_ids: vec![v2],
                },
            ],
        })
        .unwrap();
        assert_eq!(norm.define.len(), 1);
        assert_eq!(norm.define[0].name, "rental");
        assert_eq!(
            norm.define[0].description.as_deref(),
            Some("Container rentals")
        );
        assert_eq!(norm.add.len(), 1);
        assert_eq!(norm.add[0].group, "rental");
        assert_eq!(norm.add[0].vendor_ids, vec![v1, v2]);

        // Duplicate define refused.
        assert!(
            normalize_proposed_groups(&ProposedGroups {
                define: vec![
                    ProposedGroupDef {
                        name: "rental".into(),
                        description: None,
                    },
                    ProposedGroupDef {
                        name: "rental".into(),
                        description: None,
                    },
                ],
                add: vec![],
            })
            .is_err()
        );

        // Empty vendor_ids refused.
        assert!(
            normalize_proposed_groups(&ProposedGroups {
                define: vec![],
                add: vec![ProposedGroupAdd {
                    group: "rental".into(),
                    vendor_ids: vec![],
                }],
            })
            .is_err()
        );

        // Bad slug refused.
        assert!(
            normalize_proposed_groups(&ProposedGroups {
                define: vec![ProposedGroupDef {
                    name: "Bad Slug".into(),
                    description: None,
                }],
                add: vec![],
            })
            .is_err()
        );

        // Unknown fields (remove / retire) refused by serde.
        let bad_remove: Result<ProposedGroups, _> = serde_json::from_value(serde_json::json!({
            "remove": [{ "group": "rental", "vendor_ids": [v1] }]
        }));
        assert!(bad_remove.is_err());
        let bad_retire: Result<ProposedGroups, _> = serde_json::from_value(serde_json::json!({
            "retire": ["rental"]
        }));
        assert!(bad_retire.is_err());
    }
}
