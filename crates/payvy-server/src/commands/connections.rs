//! OAuth agent connections: approved by an Admin from `/connect/authorize`
//! and managed in Settings → Agents. A connection is always an agent:
//! `read` allows only `RiskTier::Read` commands; `prepare` allows what an
//! agent API key can do, and never approves, releases, marks paid, voids or
//! accepts anything.

use chrono::Duration;
use payvy_store::{self as store, NewAgentConnection, NewOAuthCode, SetToolsetsResult};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use super::{CommandError, Cx, agents::RESERVED, people::valid_actor};

/// Maximum lifetime of a connection from approval.
pub const CONNECTION_DAYS: i64 = 90;
/// Authorization code lifetime (single-use).
pub const CODE_MINUTES: i64 = 1;

pub async fn list(cx: &mut Cx<'_>) -> Result<Value, CommandError> {
    let connections = store::agent_connections(&mut cx.tx, cx.org).await?;
    Ok(json!({
        "connections": connections,
        "available_toolsets": payvy_domain::toolsets::TOOLSETS,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Approve {
    client_id: Uuid,
    redirect_uri: String,
    code_challenge: String,
    code_challenge_method: String,
    resource: String,
    scopes: Vec<String>,
    toolsets: Option<Vec<String>>,
    state: Option<String>,
    name: Option<String>,
}

/// Converts a client display name into a valid Payvy actor slug.
pub fn slug_agent_name(client_name: &str) -> String {
    let mut out = String::new();
    let mut last_dash = false;
    for ch in client_name.chars() {
        let c = ch.to_ascii_lowercase();
        if c.is_ascii_lowercase() || c.is_ascii_digit() {
            out.push(c);
            last_dash = false;
        } else if !out.is_empty() && !last_dash {
            out.push('-');
            last_dash = true;
        }
        if out.len() >= 64 {
            break;
        }
    }
    let trimmed = out.trim_end_matches('-').to_owned();
    if trimmed.is_empty() || !valid_actor(&trimmed) {
        "agent".to_owned()
    } else {
        trimmed
    }
}

/// Validates and normalizes OAuth scopes. Only `read` and `prepare` are valid.
/// `read` is always required.
pub fn normalize_scopes(raw: &[String]) -> Result<Vec<String>, CommandError> {
    let mut has_read = false;
    let mut has_prepare = false;
    for s in raw {
        match s.as_str() {
            "read" => has_read = true,
            "prepare" => has_prepare = true,
            other => {
                return Err(CommandError::Invalid(format!(
                    "unknown scope {other:?}; allowed scopes are read and prepare"
                )));
            }
        }
    }
    if !has_read {
        return Err(CommandError::Invalid(
            "the read scope is required for an agent connection".into(),
        ));
    }
    let mut out = vec!["read".to_owned()];
    if has_prepare {
        out.push("prepare".to_owned());
    }
    Ok(out)
}

fn valid_code_challenge(c: &str) -> bool {
    (43..=128).contains(&c.len())
        && c.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

pub(crate) fn redirect_host(uri: &reqwest::Url) -> String {
    let host = uri.host_str().unwrap_or("");
    match uri.port() {
        Some(p) => format!("{host}:{p}"),
        None => host.to_owned(),
    }
}

pub async fn approve(cx: &mut Cx<'_>, input: Approve) -> Result<Value, CommandError> {
    let auth = cx.auth().ok_or(CommandError::NotConfigured(
        "agent connections are off: set PAYVY_PUBLIC_URL",
    ))?;
    if input.code_challenge_method != "S256" {
        return Err(CommandError::Invalid(
            "code_challenge_method must be S256".into(),
        ));
    }
    if !valid_code_challenge(&input.code_challenge) {
        return Err(CommandError::Invalid(
            "code_challenge must be a 43-128 character base64url string".into(),
        ));
    }
    let canonical_resource = format!("{}/mcp", auth.public_url);
    if input.resource != canonical_resource {
        return Err(CommandError::Invalid(format!(
            "resource must be {canonical_resource}"
        )));
    }
    let scopes = normalize_scopes(&input.scopes)?;
    let toolsets = input
        .toolsets
        .as_deref()
        .map(|raw| payvy_domain::toolsets::normalize(raw).map_err(CommandError::Invalid))
        .transpose()?;

    let client = cx
        .store
        .oauth_client(input.client_id)
        .await?
        .ok_or(CommandError::NotFound("OAuth client"))?;

    if !client
        .redirect_uris
        .iter()
        .any(|u| u == &input.redirect_uri)
    {
        return Err(CommandError::Invalid(
            "redirect_uri does not match any registered URI for this client".into(),
        ));
    }
    let mut redirect_url = reqwest::Url::parse(&input.redirect_uri)
        .map_err(|_| CommandError::Invalid("redirect_uri is not a valid URL".into()))?;
    let host = redirect_host(&redirect_url);

    let actor = match input
        .name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(n) => n.to_lowercase(),
        None => slug_agent_name(&client.client_name),
    };
    if !valid_actor(&actor) {
        return Err(CommandError::Invalid(format!(
            "agent name {actor:?} must be a-z 0-9 . _ - (up to 64), starting with a letter or digit"
        )));
    }
    if RESERVED.contains(&actor.as_str()) {
        return Err(CommandError::Invalid(format!(
            "{actor} is a name Payvy's own workers use; choose another"
        )));
    }
    if store::people(&mut cx.tx, cx.org)
        .await?
        .iter()
        .any(|p| p.actor == actor)
    {
        return Err(CommandError::Conflict(format!(
            "{actor} is a person here; give the agent its own name so the record tells them apart"
        )));
    }
    if store::agent_keys(&mut cx.tx, cx.org)
        .await?
        .iter()
        .any(|k| k.revoked_at.is_none() && k.actor == actor)
    {
        return Err(CommandError::Conflict(format!(
            "{actor} is already used by an active agent key; choose another name"
        )));
    }
    // Revoke any dead (expired or abandoned) connection holding this actor name
    // before checking for a live conflict.
    let dead = store::revoke_dead_connections_for_actor(&mut cx.tx, cx.org, &actor, cx.now).await?;
    for d in dead {
        cx.emit(
            "connection.revoked",
            d.id,
            json!({
                "connection_id": d.id,
                "client_name": d.client_name,
                "agent": d.actor,
                "reason": d.reason,
            }),
        )
        .await?;
    }

    if store::agent_connections(&mut cx.tx, cx.org)
        .await?
        .iter()
        .any(|c| c.revoked_at.is_none() && c.actor == actor)
    {
        return Err(CommandError::Conflict(format!(
            "{actor} is already used by an active agent connection; revoke it in Settings > Agents or pick another name"
        )));
    }

    let connection_id = Uuid::new_v4();
    let conn = store::insert_agent_connection(
        &mut cx.tx,
        &NewAgentConnection {
            id: connection_id,
            org_id: cx.org,
            client_id: client.id,
            client_name: &client.client_name,
            redirect_host: &host,
            actor: &actor,
            scopes: &scopes,
            toolsets: toolsets.as_deref(),
            approved_by: &cx.actor.name,
            approved_at: cx.now,
            expires_at: cx.now + Duration::days(CONNECTION_DAYS),
        },
    )
    .await?
    .ok_or_else(|| {
        CommandError::Conflict(format!(
            "{actor} is already used by an active agent connection; revoke it in Settings > Agents or pick another name"
        ))
    })?;

    let code = crate::auth::random_token()?;
    let code_hash = crate::hash_key(&code);
    store::insert_oauth_code(
        &mut cx.tx,
        &NewOAuthCode {
            code_hash: &code_hash,
            org_id: cx.org,
            connection_id,
            client_id: client.id,
            redirect_uri: &input.redirect_uri,
            code_challenge: &input.code_challenge,
            resource: &canonical_resource,
            scopes: &scopes,
            created_at: cx.now,
            expires_at: cx.now + Duration::minutes(CODE_MINUTES),
        },
    )
    .await?;

    {
        let mut pairs = redirect_url.query_pairs_mut();
        pairs.append_pair("code", &code);
        if let Some(state) = input.state.as_deref()
            && !state.is_empty()
        {
            pairs.append_pair("state", state);
        }
    }

    cx.emit(
        "connection.approved",
        connection_id,
        json!({
            "connection_id": connection_id,
            "client_id": client.id,
            "client_name": client.client_name,
            "redirect_host": host,
            "agent": actor,
            "scopes": scopes,
            "toolsets": toolsets,
        }),
    )
    .await?;

    Ok(json!({
        "connection": conn,
        "redirect_url": redirect_url.as_str(),
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetToolsets {
    id: Uuid,
    toolsets: Option<Vec<String>>,
}

pub async fn set_toolsets(cx: &mut Cx<'_>, input: SetToolsets) -> Result<Value, CommandError> {
    let toolsets = input
        .toolsets
        .as_deref()
        .map(|raw| payvy_domain::toolsets::normalize(raw).map_err(CommandError::Invalid))
        .transpose()?;
    match store::set_agent_connection_toolsets(&mut cx.tx, cx.org, input.id, toolsets.as_deref())
        .await?
    {
        SetToolsetsResult::NotFound => Err(CommandError::NotFound("agent connection")),
        SetToolsetsResult::Revoked(conn) => Err(CommandError::Conflict(format!(
            "this connection for {} was revoked",
            conn.actor
        ))),
        SetToolsetsResult::Unchanged(conn) => Err(CommandError::Conflict(format!(
            "toolsets for {} are already set to that",
            conn.actor
        ))),
        SetToolsetsResult::Updated(conn) => {
            cx.emit(
                "connection.toolsets_updated",
                conn.id,
                json!({
                    "connection_id": conn.id,
                    "client_name": conn.client_name,
                    "agent": conn.actor,
                    "toolsets": conn.toolsets,
                }),
            )
            .await?;
            Ok(json!({ "connection": conn }))
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Revoke {
    id: Uuid,
}

pub async fn revoke(cx: &mut Cx<'_>, input: Revoke) -> Result<Value, CommandError> {
    let (conn, changed) =
        store::revoke_agent_connection(&mut cx.tx, cx.org, input.id, &cx.actor.name, cx.now)
            .await?
            .ok_or(CommandError::NotFound("agent connection"))?;
    if !changed {
        return Err(CommandError::Conflict(format!(
            "this connection for {} was already revoked",
            conn.actor
        )));
    }
    cx.emit(
        "connection.revoked",
        conn.id,
        json!({
            "connection_id": conn.id,
            "client_name": conn.client_name,
            "agent": conn.actor,
        }),
    )
    .await?;
    Ok(json!({
        "connection": conn,
        "note": "The connection's tokens are revoked. What it did stays on the record.",
    }))
}
