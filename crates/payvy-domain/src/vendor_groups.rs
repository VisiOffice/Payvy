//! Company-defined vendor groups.
//!
//! Vendor groups are a first-class, person-only attribute on vendors that
//! workflow rules may read (`"subcontractor" in vendor.groups`). Unlike custom
//! fields (which agents, extraction, and PO senders can write and which never
//! drive behaviour), groups can only be defined/retired by an Admin person and
//! assigned/removed by a Prepare person.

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
}
