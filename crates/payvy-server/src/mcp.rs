//! MCP over streamable HTTP (JSON responses only). Tools are generated from
//! the command registry, so a new command is an agent tool the moment it
//! exists. Confirmed-tier tools preview when called without `confirm_token`
//! and commit when called with the token that preview returned. An agent's
//! key doesn't list person-only tools.

use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use payvy_domain::commands::{CommandSpec, RiskTier};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::commands::{self, Mode};
use crate::{Actor, AppState};

const PROTOCOL_VERSION: &str = "2025-06-18";

#[derive(Default, Deserialize)]
pub struct McpQuery {
    #[serde(default)]
    pub toolsets: Option<String>,
}

#[derive(Deserialize)]
pub struct Request {
    id: Option<Value>,
    method: String,
    #[serde(default)]
    params: Value,
}

// MCP tool names allow [A-Za-z0-9_-]; commands use dots.
fn tool_name(spec: &CommandSpec) -> String {
    spec.name.replace('.', "_")
}

fn tool(spec: &CommandSpec) -> Value {
    let mut schema: Value =
        serde_json::from_str(spec.input_schema).expect("registry schemas are tested");
    let mut description = spec.summary.to_owned();
    if spec.tier == RiskTier::Confirmed {
        schema["properties"]["confirm_token"] = json!({
            "type": "string",
            "description": "Omit to preview. Pass the token from the preview to commit."
        });
        if spec.name == "vendor.card_set_funding" {
            description.push_str(" With funding open, omit confirm_token to preview and supply it to commit. With funding per_bill, the call applies the setting immediately.");
        } else {
            description.push_str(" Without confirm_token this only previews.");
        }
    }
    json!({
        "name": tool_name(spec),
        "description": description,
        "inputSchema": schema,
        "annotations": { "readOnlyHint": spec.tier == RiskTier::Read },
    })
}

pub async fn handle(
    State(state): State<AppState>,
    Extension(actor): Extension<Actor>,
    Query(query): Query<McpQuery>,
    Json(req): Json<Request>,
) -> Response {
    // Notifications carry no id and get no response body.
    let Some(id) = req.id else {
        return StatusCode::ACCEPTED.into_response();
    };
    let result = match req.method.as_str() {
        "initialize" => {
            let negotiated = req
                .params
                .get("protocolVersion")
                .and_then(|v| v.as_str())
                .filter(|v| crate::oauth::SUPPORTED_MCP_PROTOCOLS.contains(v))
                .unwrap_or(PROTOCOL_VERSION);
            Ok(json!({
                "protocolVersion": negotiated,
                "capabilities": { "tools": {} },
                "serverInfo": { "name": "payvy", "version": env!("CARGO_PKG_VERSION") },
            }))
        }
        "ping" => Ok(json!({})),
        "tools/list" => {
            let query_toolsets = match query
                .toolsets
                .as_deref()
                .map(payvy_domain::toolsets::parse_query)
                .transpose()
            {
                Ok(parsed) => parsed,
                Err(message) => {
                    return Json(json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": { "code": -32602, "message": message },
                    }))
                    .into_response();
                }
            };
            let active = payvy_domain::toolsets::effective(
                actor.toolsets.as_deref(),
                query_toolsets.as_deref(),
            );
            match crate::permissions::visible(&state, &actor).await {
                Ok(specs) => Ok(json!({
                    "tools": specs
                        .into_iter()
                        .filter(|spec| payvy_domain::toolsets::includes(active.as_deref(), spec.name))
                        .map(tool)
                        .collect::<Vec<_>>()
                })),
                Err(_) => Err(json!({ "code": -32603, "message": "Could not load permissions" })),
            }
        }
        "tools/call" => Ok(call(&state, &actor, &req.params).await),
        other => Err(json!({ "code": -32601, "message": format!("method not found: {other}") })),
    };
    let body = match result {
        Ok(r) => json!({ "jsonrpc": "2.0", "id": id, "result": r }),
        Err(e) => json!({ "jsonrpc": "2.0", "id": id, "error": e }),
    };
    Json(body).into_response()
}

async fn call(state: &AppState, actor: &Actor, params: &Value) -> Value {
    let name = params["name"].as_str().unwrap_or_default();
    let Ok(specs) = crate::permissions::visible(state, actor).await else {
        return tool_error("Could not load permissions");
    };
    let Some(spec) = specs.into_iter().find(|c| tool_name(c) == name) else {
        return tool_error(&format!("unknown tool {name}"));
    };
    let mut input = match params.get("arguments") {
        Some(Value::Object(m)) => m.clone(),
        None | Some(Value::Null) => Default::default(),
        Some(_) => return tool_error("arguments must be an object"),
    };
    // The token is not part of the input it signs.
    let token = input
        .remove("confirm_token")
        .and_then(|t| t.as_str().map(str::to_owned));
    let input = Value::Object(input);
    let mode = match (spec.tier_for(&input), token) {
        (RiskTier::Confirmed, None) => Mode::Preview,
        (_, confirm_token) => Mode::Commit { confirm_token },
    };
    match commands::run(state, actor, spec.name, input, mode).await {
        Ok(out) => {
            json!({ "content": [{ "type": "text", "text": out.to_string() }], "structuredContent": out })
        }
        Err(e) => {
            if let commands::CommandError::Internal(err) = &e {
                tracing::error!(command = spec.name, "{err:#}");
            }
            tool_error(&format!("{}: {e}", e.code()))
        }
    }
}

fn tool_error(message: &str) -> Value {
    json!({ "content": [{ "type": "text", "text": message }], "isError": true })
}

#[cfg(test)]
mod tests {
    use super::*;
    use payvy_domain::commands::COMMANDS;
    use payvy_domain::toolsets;
    use uuid::Uuid;

    fn listed_names(
        actor: &Actor,
        roles: &[payvy_domain::permissions::Role],
        query: Option<&str>,
    ) -> Result<Vec<String>, String> {
        let query_toolsets = query.map(toolsets::parse_query).transpose()?;
        let active = toolsets::effective(actor.toolsets.as_deref(), query_toolsets.as_deref());
        Ok(COMMANDS
            .iter()
            .filter(|spec| crate::permissions::allowed(actor, roles, spec))
            .filter(|spec| toolsets::includes(active.as_deref(), spec.name))
            .map(tool_name)
            .collect())
    }

    #[test]
    fn defaults_unchanged_and_toolsets_never_list_disallowed_tools() {
        let org = Uuid::new_v4();
        let ro_all = Actor::connection(org, Uuid::new_v4(), "ro-bot", vec!["read".into()]);
        let rw_all = Actor::connection(
            org,
            Uuid::new_v4(),
            "rw-bot",
            vec!["read".into(), "prepare".into()],
        );
        let vkey = Actor::vendor_key(org, Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());

        // Existing defaults unchanged when no toolsets are configured or queried.
        let ro_default = listed_names(&ro_all, &[], None).unwrap();
        let rw_default = listed_names(&rw_all, &[], None).unwrap();
        let vk_default = listed_names(&vkey, &[], None).unwrap();
        assert_eq!(ro_default.len(), 76);
        assert_eq!(rw_default.len(), 144);
        assert_eq!(vk_default.len(), 6);
        assert!(!rw_default.contains(&"connection_set_toolsets".to_owned()));

        // Read-only connection with `admin,bills,reading` never lists writes or person_only tools.
        let ro_narrow =
            ro_all.with_toolsets(Some(vec!["bills".into(), "reading".into(), "admin".into()]));
        let ro_names = listed_names(&ro_narrow, &[], None).unwrap();
        assert!(ro_names.contains(&"bill_list".to_owned()));
        assert!(ro_names.contains(&"org_get".to_owned()));
        assert!(ro_names.contains(&"document_review_preview".to_owned()));
        assert!(!ro_names.contains(&"bill_create".to_owned()));
        assert!(!ro_names.contains(&"document_submit_reading".to_owned()));
        assert!(!ro_names.contains(&"connection_approve".to_owned()));
        assert!(!ro_names.contains(&"bill_approve".to_owned()));
        assert!(!ro_names.contains(&"vendor_list".to_owned()));
        for name in &ro_names {
            let spec = COMMANDS.iter().find(|c| tool_name(c) == *name).unwrap();
            assert_eq!(spec.tier, RiskTier::Read);
            assert!(!spec.person_only);
        }

        // Write connection narrowed via connection setting + query intersects and never widens.
        let rw_narrow = rw_all.with_toolsets(Some(vec!["bills".into(), "vendors".into()]));
        let intersected = listed_names(&rw_narrow, &[], Some("bills,po")).unwrap();
        assert!(intersected.contains(&"bill_create".to_owned()));
        assert!(!intersected.contains(&"vendor_list".to_owned()));
        assert!(!intersected.contains(&"po_list".to_owned()));

        let disjoint = listed_names(&rw_narrow, &[], Some("po")).unwrap();
        assert!(disjoint.is_empty());

        // Vendor API key requesting company toolsets never lists company tools.
        let vk_narrow = listed_names(&vkey, &[], Some("bills")).unwrap();
        assert!(vk_narrow.is_empty());

        // Invalid query toolset returns clear error.
        assert!(listed_names(&rw_narrow, &[], Some("bogus")).is_err());
    }
}
