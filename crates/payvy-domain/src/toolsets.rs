//! MCP toolsets: optional groups that narrow which tools `tools/list` returns.
//!
//! A toolset only changes **what is listed** on `/mcp`. It never changes
//! permissions, scopes, roles, `person_only` gates, or what `tools/call`
//! allows. Every non-portal command in [`crate::commands::COMMANDS`] belongs to
//! exactly one toolset (enforced by tests).

use serde::Serialize;

/// Public description of one selectable MCP toolset.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct ToolsetInfo {
    pub id: &'static str,
    pub label: &'static str,
    pub description: &'static str,
}

/// Every valid MCP toolset, in canonical display and normalization order.
pub const TOOLSETS: &[ToolsetInfo] = &[
    ToolsetInfo {
        id: "bills",
        label: "Bills & payments",
        description: "Bills, vendor credits, payments, inbox and auto-pay limits",
    },
    ToolsetInfo {
        id: "documents",
        label: "Documents & email",
        description: "Inbox documents, splitting, merging, built-in extraction and email intake",
    },
    ToolsetInfo {
        id: "vendors",
        label: "Vendors & sites",
        description: "Vendors, accounts, documents, contacts, groups and job sites",
    },
    ToolsetInfo {
        id: "po",
        label: "Purchase orders",
        description: "Purchase orders, policies, funding and bill matching",
    },
    ToolsetInfo {
        id: "banking",
        label: "Banking & cards",
        description: "Bank connections, accounts, cards, NACHA batches and remittances",
    },
    ToolsetInfo {
        id: "ledger",
        label: "Accounting",
        description: "Ledger settings, sync, vendor matches and posting",
    },
    ToolsetInfo {
        id: "requests",
        label: "Requests",
        description: "Vendor and document requests and request workflows",
    },
    ToolsetInfo {
        id: "rules",
        label: "Rules & workflows",
        description: "Approval rules, workflow proposals and CEL rules",
    },
    ToolsetInfo {
        id: "reading",
        label: "BYO invoice reading",
        description: "Submit your own agent's invoice readings and line-item reviews",
    },
    ToolsetInfo {
        id: "admin",
        label: "Company & activity",
        description: "Organization, people, events, notifications, custom fields and settings",
    },
];

/// Comma-separated list of valid toolset IDs for clear error messages.
pub fn allowed_names() -> String {
    TOOLSETS.iter().map(|t| t.id).collect::<Vec<_>>().join(", ")
}

/// Which toolset owns a command, or `None` for vendor-portal commands (which
/// are already a small dedicated read-only surface for vendor API keys).
pub fn toolset_for(command_name: &str) -> Option<&'static str> {
    if matches!(
        command_name,
        "document.submit_reading"
            | "document.review_get"
            | "document.review_save"
            | "document.review_preview"
    ) {
        return Some("reading");
    }
    let prefix = command_name.split('.').next()?;
    match prefix {
        "portal" => None,
        "invoice_review" => Some("reading"),
        "bill" | "credit" | "payment" | "inbox" | "auto_pay" => Some("bills"),
        "document" | "email" | "reader_key" => Some("documents"),
        "vendor" | "vendor_group" | "vendor_portal" | "site" => Some("vendors"),
        "po" => Some("po"),
        "bank" | "card" | "nacha" | "remittance" => Some("banking"),
        "ledger" => Some("ledger"),
        "request" | "request_workflow" | "request_notification" => Some("requests"),
        "rule" | "workflow" | "approval_rules" => Some("rules"),
        "org" | "person" | "event" | "notification" | "custom_field" | "usage" | "billing"
        | "agent_key" | "connection" | "webhook" | "sso" | "suite" => Some("admin"),
        _ => None,
    }
}

/// Validates, deduplicates, and canonically orders a non-empty list of toolset IDs.
pub fn normalize(raw: &[String]) -> Result<Vec<String>, String> {
    if raw.is_empty() {
        return Err(format!(
            "toolsets must include at least one toolset (or omit/null for all tools); allowed: {}",
            allowed_names()
        ));
    }
    for item in raw {
        let trimmed = item.trim();
        if trimmed.is_empty() || !TOOLSETS.iter().any(|t| t.id == trimmed) {
            return Err(format!(
                "unknown toolset {item:?}; allowed toolsets are {}",
                allowed_names()
            ));
        }
    }
    let out: Vec<String> = TOOLSETS
        .iter()
        .filter(|t| raw.iter().any(|r| r.trim() == t.id))
        .map(|t| t.id.to_owned())
        .collect();
    Ok(out)
}

/// Parses a comma-separated `?toolsets=bills,vendors` query parameter.
pub fn parse_query(raw: &str) -> Result<Vec<String>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(format!(
            "toolsets query parameter cannot be empty; allowed toolsets are {}",
            allowed_names()
        ));
    }
    let parts: Vec<String> = trimmed.split(',').map(|s| s.trim().to_owned()).collect();
    normalize(&parts)
}

/// Combines a connection's configured toolsets with an optional per-request
/// query filter. When both are present, returns their intersection so a query
/// parameter can only further narrow a connection's listing, never widen it.
pub fn effective(connection: Option<&[String]>, query: Option<&[String]>) -> Option<Vec<String>> {
    match (connection, query) {
        (None, None) => None,
        (Some(c), None) => Some(c.to_vec()),
        (None, Some(q)) => Some(q.to_vec()),
        (Some(c), Some(q)) => Some(
            TOOLSETS
                .iter()
                .filter(|t| c.iter().any(|x| x == t.id) && q.iter().any(|y| y == t.id))
                .map(|t| t.id.to_owned())
                .collect(),
        ),
    }
}

/// True when `command_name` should appear in `tools/list` for the given active
/// toolset filter (`None` = no toolset narrowing).
pub fn includes(active: Option<&[String]>, command_name: &str) -> bool {
    let Some(list) = active else {
        return true;
    };
    toolset_for(command_name).is_some_and(|ts| list.iter().any(|s| s == ts))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{commands::COMMANDS, permissions::Permission};

    #[test]
    fn every_non_portal_command_belongs_to_a_known_toolset() {
        for spec in COMMANDS {
            if spec.permission == Permission::Portal {
                assert_eq!(
                    toolset_for(spec.name),
                    None,
                    "portal command {} must not belong to a company toolset",
                    spec.name
                );
            } else {
                let ts = toolset_for(spec.name).unwrap_or_else(|| {
                    panic!(
                        "command {} is not assigned to a toolset in payvy_domain::toolsets",
                        spec.name
                    )
                });
                assert!(
                    TOOLSETS.iter().any(|t| t.id == ts),
                    "command {} mapped to unknown toolset {ts}",
                    spec.name
                );
            }
        }
    }

    #[test]
    fn toolset_ids_are_unique() {
        let mut seen = std::collections::HashSet::new();
        for t in TOOLSETS {
            assert!(seen.insert(t.id), "duplicate toolset id {}", t.id);
        }
    }

    #[test]
    fn normalize_deduplicates_and_orders_canonically() {
        let out = normalize(&[
            "vendors".into(),
            "bills".into(),
            "vendors".into(),
            "po".into(),
        ])
        .unwrap();
        assert_eq!(out, vec!["bills", "vendors", "po"]);
    }

    #[test]
    fn normalize_rejects_empty_and_unknown() {
        assert!(normalize(&[]).is_err());
        assert!(normalize(&["bogus".into()]).is_err());
        assert!(parse_query("").is_err());
        assert!(parse_query("bills,").is_err());
        assert!(parse_query("bills,nope").is_err());
    }

    #[test]
    fn parse_query_accepts_comma_separated_list() {
        assert_eq!(
            parse_query(" vendors , bills ").unwrap(),
            vec!["bills", "vendors"]
        );
    }

    #[test]
    fn effective_intersects_connection_and_query_without_widening() {
        let conn = vec!["bills".to_owned(), "vendors".to_owned()];
        let query = vec!["vendors".to_owned(), "po".to_owned()];
        assert_eq!(
            effective(Some(&conn), Some(&query)),
            Some(vec!["vendors".to_owned()])
        );
        // Disjoint sets narrow to empty, never back to None (all).
        let disjoint = vec!["po".to_owned()];
        assert_eq!(effective(Some(&conn), Some(&disjoint)), Some(vec![]));
        assert_eq!(effective(None, None), None);
    }

    #[test]
    fn byo_reading_tools_are_isolated_from_documents() {
        assert_eq!(toolset_for("document.submit_reading"), Some("reading"));
        assert_eq!(toolset_for("document.review_save"), Some("reading"));
        assert_eq!(toolset_for("document.review_preview"), Some("reading"));
        assert_eq!(toolset_for("document.review_get"), Some("reading"));
        assert_eq!(toolset_for("invoice_review.settings"), Some("reading"));
        assert_eq!(toolset_for("document.list"), Some("documents"));
        assert_eq!(toolset_for("document.extract"), Some("documents"));
    }

    #[test]
    fn connection_command_schemas_match_toolset_catalog() {
        let expected: Vec<&str> = TOOLSETS.iter().map(|t| t.id).collect();
        for cmd in ["connection.approve", "connection.set_toolsets"] {
            let spec = crate::commands::find(cmd).unwrap_or_else(|| panic!("missing {cmd}"));
            let schema: serde_json::Value = serde_json::from_str(spec.input_schema).unwrap();
            let prop = &schema["properties"]["toolsets"];
            let enum_vals = if let Some(arr) = prop["items"]["enum"].as_array() {
                arr
            } else {
                prop["anyOf"]
                    .as_array()
                    .and_then(|a| a.iter().find_map(|v| v["items"]["enum"].as_array()))
                    .unwrap_or_else(|| panic!("{cmd} toolsets schema missing enum"))
            };
            let actual: Vec<&str> = enum_vals.iter().filter_map(|v| v.as_str()).collect();
            assert_eq!(actual, expected, "{cmd} schema enum drifted from TOOLSETS");
        }
    }
}
