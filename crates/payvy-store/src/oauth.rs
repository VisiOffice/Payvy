//! Storage for OAuth 2.1 + PKCE agent connections.
//!
//! `oauth_clients` is global (clients register before any company signs in).
//! `agent_connections`, `oauth_codes`, and `oauth_tokens` are org-scoped with
//! row-level security (`ENABLE` + `FORCE`).
//!
//! Authorization codes and access/refresh tokens are presented by SHA-256 hash
//! before the company is known (the same pre-org lookup pattern as
//! `Store::actor_for_key_hash` on `api_keys`). Each hash lookup first sets the
//! transaction-local `payvy.oauth_hash` GUC so the narrow SELECT-only policy on
//! `oauth_codes` / `oauth_tokens` reveals only that single row's `org_id`, then
//! sets `payvy.org_id` in the same transaction so all remaining reads and writes
//! run under `org_isolation`.

use chrono::{DateTime, Utc};
use serde::Serialize;
use sqlx::Row;
use sqlx::postgres::PgRow;
use uuid::Uuid;

use crate::{Store, Tx};

/// A dynamically registered OAuth public client.
#[derive(Debug, Clone, Serialize)]
pub struct OAuthClient {
    pub id: Uuid,
    pub client_name: String,
    pub redirect_uris: Vec<String>,
    pub created_at: DateTime<Utc>,
}

fn client_from(r: &PgRow) -> OAuthClient {
    OAuthClient {
        id: r.get("id"),
        client_name: r.get("client_name"),
        redirect_uris: r.get("redirect_uris"),
        created_at: r.get("created_at"),
    }
}

/// An approved agent connection for a company. Never contains secrets or hashes.
#[derive(Debug, Clone, Serialize)]
pub struct AgentConnection {
    pub id: Uuid,
    pub org_id: Uuid,
    pub client_id: Uuid,
    pub client_name: String,
    pub redirect_host: String,
    pub actor: String,
    pub scopes: Vec<String>,
    pub toolsets: Option<Vec<String>>,
    pub approved_by: String,
    pub approved_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
    pub last_used_at: Option<DateTime<Utc>>,
    pub revoked_at: Option<DateTime<Utc>>,
    pub revoked_by: Option<String>,
}

fn connection_from(r: &PgRow) -> AgentConnection {
    AgentConnection {
        id: r.get("id"),
        org_id: r.get("org_id"),
        client_id: r.get("client_id"),
        client_name: r.get("client_name"),
        redirect_host: r.get("redirect_host"),
        actor: r.get("actor"),
        scopes: r.get("scopes"),
        toolsets: r.get("toolsets"),
        approved_by: r.get("approved_by"),
        approved_at: r.get("approved_at"),
        expires_at: r.get("expires_at"),
        last_used_at: r.get("last_used_at"),
        revoked_at: r.get("revoked_at"),
        revoked_by: r.get("revoked_by"),
    }
}

pub struct NewAgentConnection<'a> {
    pub id: Uuid,
    pub org_id: Uuid,
    pub client_id: Uuid,
    pub client_name: &'a str,
    pub redirect_host: &'a str,
    pub actor: &'a str,
    pub scopes: &'a [String],
    pub toolsets: Option<&'a [String]>,
    pub approved_by: &'a str,
    pub approved_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
}

pub struct NewOAuthCode<'a> {
    pub code_hash: &'a str,
    pub org_id: Uuid,
    pub connection_id: Uuid,
    pub client_id: Uuid,
    pub redirect_uri: &'a str,
    pub code_challenge: &'a str,
    pub resource: &'a str,
    pub scopes: &'a [String],
    pub created_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
}

/// The resolved agent identity for a valid OAuth access token.
#[derive(Debug, Clone)]
pub struct OAuthActor {
    pub org_id: Uuid,
    pub connection_id: Uuid,
    pub actor: String,
    pub scopes: Vec<String>,
    pub toolsets: Option<Vec<String>>,
}

pub enum CodeExchangeResult {
    Ok {
        org_id: Uuid,
        connection_id: Uuid,
        scopes: Vec<String>,
    },
    Invalid,
    /// The code was already consumed; the entire connection has been revoked.
    Reused,
}

pub enum RefreshExchangeResult {
    Ok {
        org_id: Uuid,
        connection_id: Uuid,
        scopes: Vec<String>,
    },
    Invalid,
    /// The refresh token was already rotated; the entire connection has been revoked.
    Reused,
}

pub struct CodeExchange<'a> {
    pub code_hash: &'a str,
    pub client_id: Uuid,
    pub redirect_uri: &'a str,
    pub resource: &'a str,
    pub access_hash: &'a str,
    pub refresh_hash: &'a str,
    pub access_expires_at: DateTime<Utc>,
    pub refresh_expires_at: DateTime<Utc>,
    pub now: DateTime<Utc>,
}

pub struct RefreshExchange<'a> {
    pub refresh_hash: &'a str,
    pub client_id: Option<Uuid>,
    pub requested_scopes: Option<&'a [String]>,
    pub new_access_hash: &'a str,
    pub new_refresh_hash: &'a str,
    pub access_expires_at: DateTime<Utc>,
    pub refresh_expires_at: DateTime<Utc>,
    pub now: DateTime<Utc>,
}

impl Store {
    pub async fn register_oauth_client(
        &self,
        id: Uuid,
        client_name: &str,
        redirect_uris: &[String],
        at: DateTime<Utc>,
    ) -> anyhow::Result<OAuthClient> {
        let row = sqlx::query(
            "INSERT INTO oauth_clients (id, client_name, redirect_uris, created_at) \
             VALUES ($1, $2, $3, $4) \
             RETURNING id, client_name, redirect_uris, created_at",
        )
        .bind(id)
        .bind(client_name)
        .bind(redirect_uris)
        .bind(at)
        .fetch_one(&self.pool)
        .await?;
        Ok(client_from(&row))
    }

    pub async fn oauth_client(&self, id: Uuid) -> anyhow::Result<Option<OAuthClient>> {
        let row = sqlx::query(
            "SELECT id, client_name, redirect_uris, created_at FROM oauth_clients WHERE id = $1",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.as_ref().map(client_from))
    }

    /// Resolves a bearer OAuth access token hash to its agent connection.
    ///
    /// Follows `actor_for_key_hash`: the organization isn't known until the
    /// token hash is looked up. We first set `payvy.oauth_hash` to read the
    /// token's `org_id`, then switch the transaction to `payvy.org_id` so the
    /// connection check and `last_used_at` update run under `org_isolation`.
    pub async fn actor_for_access_token_hash(
        &self,
        token_hash: &str,
        now: DateTime<Utc>,
    ) -> anyhow::Result<Option<OAuthActor>> {
        let mut tx = self.pool.begin().await?;
        sqlx::query("SELECT set_config('payvy.oauth_hash', $1, true)")
            .bind(token_hash)
            .execute(&mut *tx)
            .await?;
        let org_id: Option<Uuid> = sqlx::query_scalar(
            "SELECT org_id FROM oauth_tokens WHERE token_hash = $1 AND kind = 'access'",
        )
        .bind(token_hash)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(org_id) = org_id else {
            return Ok(None);
        };
        sqlx::query("SELECT set_config('payvy.org_id', $1, true)")
            .bind(org_id.to_string())
            .execute(&mut *tx)
            .await?;
        let row = sqlx::query(
            "SELECT t.connection_id, t.scopes, c.actor, c.toolsets \
             FROM oauth_tokens t \
             JOIN agent_connections c ON c.id = t.connection_id AND c.org_id = t.org_id \
             JOIN organizations o ON o.id = c.org_id \
             WHERE t.token_hash = $1 \
               AND t.kind = 'access' \
               AND t.revoked_at IS NULL \
               AND t.expires_at > $2 \
               AND c.revoked_at IS NULL \
               AND c.expires_at > $2 \
               AND NOT EXISTS ( \
                   SELECT 1 \
                     FROM directory_suspensions ds \
                     JOIN people p ON p.id = ds.person_id AND p.org_id = ds.org_id \
                    WHERE ds.org_id = c.org_id \
                      AND p.actor = c.approved_by \
                      AND p.removed_at IS NULL \
               )",
        )
        .bind(token_hash)
        .bind(now)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let connection_id: Uuid = row.get("connection_id");
        let scopes: Vec<String> = row.get("scopes");
        let actor: String = row.get("actor");
        let toolsets: Option<Vec<String>> = row.get("toolsets");
        sqlx::query("UPDATE agent_connections SET last_used_at = $2 WHERE id = $1")
            .bind(connection_id)
            .bind(now)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(Some(OAuthActor {
            org_id,
            connection_id,
            actor,
            scopes,
            toolsets,
        }))
    }

    /// Consumes a single-use authorization code and issues an access + refresh
    /// token pair. If the code was already consumed, revokes the entire
    /// connection and all its tokens.
    pub async fn exchange_oauth_code(
        &self,
        ex: &CodeExchange<'_>,
        verify_pkce: impl FnOnce(&str) -> bool,
    ) -> anyhow::Result<CodeExchangeResult> {
        let mut tx = self.pool.begin().await?;
        sqlx::query("SELECT set_config('payvy.oauth_hash', $1, true)")
            .bind(ex.code_hash)
            .execute(&mut *tx)
            .await?;
        let org_id: Option<Uuid> =
            sqlx::query_scalar("SELECT org_id FROM oauth_codes WHERE code_hash = $1")
                .bind(ex.code_hash)
                .fetch_optional(&mut *tx)
                .await?;
        let Some(org_id) = org_id else {
            return Ok(CodeExchangeResult::Invalid);
        };
        sqlx::query("SELECT set_config('payvy.org_id', $1, true)")
            .bind(org_id.to_string())
            .execute(&mut *tx)
            .await?;
        let code_row = sqlx::query(
            "SELECT connection_id, client_id, redirect_uri, code_challenge, resource, scopes, \
                    expires_at, consumed_at \
             FROM oauth_codes WHERE code_hash = $1 FOR UPDATE",
        )
        .bind(ex.code_hash)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(code_row) = code_row else {
            return Ok(CodeExchangeResult::Invalid);
        };
        let connection_id: Uuid = code_row.get("connection_id");
        let consumed_at: Option<DateTime<Utc>> = code_row.get("consumed_at");
        if consumed_at.is_some() {
            if let Some((client_name, actor)) =
                revoke_connection_internal(&mut tx, connection_id, "system:code_reuse", ex.now)
                    .await?
            {
                crate::append_event(
                    &mut tx,
                    org_id,
                    "connection.revoked",
                    Some(connection_id),
                    "payvy",
                    &serde_json::json!({
                        "connection_id": connection_id,
                        "client_name": client_name,
                        "agent": actor,
                        "reason": "code_reuse",
                    }),
                    ex.now,
                )
                .await?;
            }
            tx.commit().await?;
            return Ok(CodeExchangeResult::Reused);
        }

        let code_client_id: Uuid = code_row.get("client_id");
        let code_redirect_uri: String = code_row.get("redirect_uri");
        let code_challenge: String = code_row.get("code_challenge");
        let code_resource: String = code_row.get("resource");
        let scopes: Vec<String> = code_row.get("scopes");
        let code_expires_at: DateTime<Utc> = code_row.get("expires_at");

        if code_expires_at <= ex.now
            || code_client_id != ex.client_id
            || code_redirect_uri != ex.redirect_uri
            || code_resource != ex.resource
            || !verify_pkce(&code_challenge)
        {
            return Ok(CodeExchangeResult::Invalid);
        }

        let conn_row = sqlx::query(
            "SELECT approved_by, expires_at, revoked_at FROM agent_connections WHERE id = $1 FOR UPDATE",
        )
        .bind(connection_id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(conn_row) = conn_row else {
            return Ok(CodeExchangeResult::Invalid);
        };
        let conn_approved_by: String = conn_row.get("approved_by");
        let conn_expires_at: DateTime<Utc> = conn_row.get("expires_at");
        let conn_revoked_at: Option<DateTime<Utc>> = conn_row.get("revoked_at");
        if conn_revoked_at.is_some()
            || conn_expires_at <= ex.now
            || approver_is_suspended(&mut tx, org_id, &conn_approved_by).await?
        {
            return Ok(CodeExchangeResult::Invalid);
        }

        sqlx::query("UPDATE oauth_codes SET consumed_at = $2 WHERE code_hash = $1")
            .bind(ex.code_hash)
            .bind(ex.now)
            .execute(&mut *tx)
            .await?;

        let access_exp = ex.access_expires_at.min(conn_expires_at);
        let refresh_exp = ex.refresh_expires_at.min(conn_expires_at);
        insert_token(
            &mut tx,
            ex.access_hash,
            org_id,
            connection_id,
            "access",
            &scopes,
            ex.now,
            access_exp,
        )
        .await?;
        insert_token(
            &mut tx,
            ex.refresh_hash,
            org_id,
            connection_id,
            "refresh",
            &scopes,
            ex.now,
            refresh_exp,
        )
        .await?;
        tx.commit().await?;
        Ok(CodeExchangeResult::Ok {
            org_id,
            connection_id,
            scopes,
        })
    }

    /// Rotates a refresh token and issues a new access + refresh token pair.
    /// Reusing an already-rotated refresh token revokes the entire connection.
    pub async fn rotate_refresh_token(
        &self,
        ex: &RefreshExchange<'_>,
    ) -> anyhow::Result<RefreshExchangeResult> {
        let mut tx = self.pool.begin().await?;
        sqlx::query("SELECT set_config('payvy.oauth_hash', $1, true)")
            .bind(ex.refresh_hash)
            .execute(&mut *tx)
            .await?;
        let org_id: Option<Uuid> = sqlx::query_scalar(
            "SELECT org_id FROM oauth_tokens WHERE token_hash = $1 AND kind = 'refresh'",
        )
        .bind(ex.refresh_hash)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(org_id) = org_id else {
            return Ok(RefreshExchangeResult::Invalid);
        };
        sqlx::query("SELECT set_config('payvy.org_id', $1, true)")
            .bind(org_id.to_string())
            .execute(&mut *tx)
            .await?;
        let tok_row = sqlx::query(
            "SELECT connection_id, scopes, expires_at, rotated_at, revoked_at \
             FROM oauth_tokens WHERE token_hash = $1 AND kind = 'refresh' FOR UPDATE",
        )
        .bind(ex.refresh_hash)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(tok_row) = tok_row else {
            return Ok(RefreshExchangeResult::Invalid);
        };
        let connection_id: Uuid = tok_row.get("connection_id");
        let rotated_at: Option<DateTime<Utc>> = tok_row.get("rotated_at");
        if rotated_at.is_some() {
            if let Some((client_name, actor)) =
                revoke_connection_internal(&mut tx, connection_id, "system:refresh_reuse", ex.now)
                    .await?
            {
                crate::append_event(
                    &mut tx,
                    org_id,
                    "connection.revoked",
                    Some(connection_id),
                    "payvy",
                    &serde_json::json!({
                        "connection_id": connection_id,
                        "client_name": client_name,
                        "agent": actor,
                        "reason": "refresh_reuse",
                    }),
                    ex.now,
                )
                .await?;
            }
            tx.commit().await?;
            return Ok(RefreshExchangeResult::Reused);
        }
        let revoked_at: Option<DateTime<Utc>> = tok_row.get("revoked_at");
        let expires_at: DateTime<Utc> = tok_row.get("expires_at");
        let existing_scopes: Vec<String> = tok_row.get("scopes");
        if revoked_at.is_some() || expires_at <= ex.now {
            return Ok(RefreshExchangeResult::Invalid);
        }

        let conn_row = sqlx::query(
            "SELECT client_id, approved_by, expires_at, revoked_at FROM agent_connections WHERE id = $1 FOR UPDATE",
        )
        .bind(connection_id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(conn_row) = conn_row else {
            return Ok(RefreshExchangeResult::Invalid);
        };
        let conn_client_id: Uuid = conn_row.get("client_id");
        let conn_approved_by: String = conn_row.get("approved_by");
        let conn_expires_at: DateTime<Utc> = conn_row.get("expires_at");
        let conn_revoked_at: Option<DateTime<Utc>> = conn_row.get("revoked_at");
        if conn_revoked_at.is_some()
            || conn_expires_at <= ex.now
            || approver_is_suspended(&mut tx, org_id, &conn_approved_by).await?
        {
            return Ok(RefreshExchangeResult::Invalid);
        }
        if let Some(cid) = ex.client_id
            && cid != conn_client_id
        {
            return Ok(RefreshExchangeResult::Invalid);
        }

        let scopes = match ex.requested_scopes {
            Some(req) => {
                // Refreshing must never widen scopes.
                if req.is_empty() || !req.iter().all(|s| existing_scopes.contains(s)) {
                    return Ok(RefreshExchangeResult::Invalid);
                }
                req.to_vec()
            }
            None => existing_scopes,
        };

        sqlx::query("UPDATE oauth_tokens SET rotated_at = $2 WHERE token_hash = $1")
            .bind(ex.refresh_hash)
            .bind(ex.now)
            .execute(&mut *tx)
            .await?;

        let access_exp = ex.access_expires_at.min(conn_expires_at);
        let refresh_exp = ex.refresh_expires_at.min(conn_expires_at);
        insert_token(
            &mut tx,
            ex.new_access_hash,
            org_id,
            connection_id,
            "access",
            &scopes,
            ex.now,
            access_exp,
        )
        .await?;
        insert_token(
            &mut tx,
            ex.new_refresh_hash,
            org_id,
            connection_id,
            "refresh",
            &scopes,
            ex.now,
            refresh_exp,
        )
        .await?;
        tx.commit().await?;
        Ok(RefreshExchangeResult::Ok {
            org_id,
            connection_id,
            scopes,
        })
    }

    /// Revokes a token by hash (RFC 7009). Revoking a refresh token revokes the
    /// whole connection and all of its active tokens; revoking an access token
    /// revokes just that access token.
    pub async fn revoke_oauth_token(
        &self,
        token_hash: &str,
        now: DateTime<Utc>,
    ) -> anyhow::Result<bool> {
        let mut tx = self.pool.begin().await?;
        sqlx::query("SELECT set_config('payvy.oauth_hash', $1, true)")
            .bind(token_hash)
            .execute(&mut *tx)
            .await?;
        let row = sqlx::query(
            "SELECT org_id, connection_id, kind FROM oauth_tokens WHERE token_hash = $1",
        )
        .bind(token_hash)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(row) = row else {
            return Ok(false);
        };
        let org_id: Uuid = row.get("org_id");
        let connection_id: Uuid = row.get("connection_id");
        let kind: String = row.get("kind");
        sqlx::query("SELECT set_config('payvy.org_id', $1, true)")
            .bind(org_id.to_string())
            .execute(&mut *tx)
            .await?;
        if kind == "refresh" {
            if let Some((client_name, actor)) =
                revoke_connection_internal(&mut tx, connection_id, "client:revoke", now).await?
            {
                crate::append_event(
                    &mut tx,
                    org_id,
                    "connection.revoked",
                    Some(connection_id),
                    &actor,
                    &serde_json::json!({
                        "connection_id": connection_id,
                        "client_name": client_name,
                        "agent": actor,
                        "reason": "client_revoke",
                    }),
                    now,
                )
                .await?;
            }
        } else {
            sqlx::query(
                "UPDATE oauth_tokens SET revoked_at = $2 \
                 WHERE token_hash = $1 AND revoked_at IS NULL",
            )
            .bind(token_hash)
            .bind(now)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(true)
    }
}

async fn approver_is_suspended(
    tx: &mut Tx,
    org_id: Uuid,
    approved_by: &str,
) -> anyhow::Result<bool> {
    let suspended: bool = sqlx::query_scalar(
        "SELECT EXISTS (
             SELECT 1
               FROM directory_suspensions ds
               JOIN people p ON p.id = ds.person_id AND p.org_id = ds.org_id
              WHERE ds.org_id = $1 AND p.actor = $2 AND p.removed_at IS NULL
         )",
    )
    .bind(org_id)
    .bind(approved_by)
    .fetch_one(&mut **tx)
    .await?;
    Ok(suspended)
}

#[allow(clippy::too_many_arguments)]
async fn insert_token(
    tx: &mut Tx,
    token_hash: &str,
    org_id: Uuid,
    connection_id: Uuid,
    kind: &str,
    scopes: &[String],
    created_at: DateTime<Utc>,
    expires_at: DateTime<Utc>,
) -> anyhow::Result<()> {
    sqlx::query(
        "INSERT INTO oauth_tokens (token_hash, org_id, connection_id, kind, scopes, created_at, expires_at) \
         VALUES ($1, $2, $3, $4, $5, $6, $7)",
    )
    .bind(token_hash)
    .bind(org_id)
    .bind(connection_id)
    .bind(kind)
    .bind(scopes)
    .bind(created_at)
    .bind(expires_at)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

async fn revoke_connection_internal(
    tx: &mut Tx,
    connection_id: Uuid,
    by: &str,
    at: DateTime<Utc>,
) -> anyhow::Result<Option<(String, String)>> {
    let row = sqlx::query(
        "UPDATE agent_connections SET revoked_at = $2, revoked_by = $3 \
         WHERE id = $1 AND revoked_at IS NULL \
         RETURNING client_name, actor",
    )
    .bind(connection_id)
    .bind(at)
    .bind(by)
    .fetch_optional(&mut **tx)
    .await?;
    sqlx::query(
        "UPDATE oauth_tokens SET revoked_at = $2 \
         WHERE connection_id = $1 AND revoked_at IS NULL",
    )
    .bind(connection_id)
    .bind(at)
    .execute(&mut **tx)
    .await?;
    Ok(row.map(|r| (r.get("client_name"), r.get("actor"))))
}

/// Inserts an approved agent connection inside the command's transaction.
/// Returns `Ok(None)` if an active connection with the same actor already exists
/// (`agent_connections_active_actor`).
pub async fn insert_agent_connection(
    tx: &mut Tx,
    c: &NewAgentConnection<'_>,
) -> anyhow::Result<Option<AgentConnection>> {
    let row = sqlx::query(
        "INSERT INTO agent_connections \
         (id, org_id, client_id, client_name, redirect_host, actor, scopes, toolsets, approved_by, approved_at, expires_at) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11) \
         ON CONFLICT (org_id, actor) WHERE revoked_at IS NULL DO NOTHING \
         RETURNING id, org_id, client_id, client_name, redirect_host, actor, scopes, toolsets, \
                   approved_by, approved_at, expires_at, last_used_at, revoked_at, revoked_by",
    )
    .bind(c.id)
    .bind(c.org_id)
    .bind(c.client_id)
    .bind(c.client_name)
    .bind(c.redirect_host)
    .bind(c.actor)
    .bind(c.scopes)
    .bind(c.toolsets)
    .bind(c.approved_by)
    .bind(c.approved_at)
    .bind(c.expires_at)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.as_ref().map(connection_from))
}

/// True when `actor` is held by an unrevoked, unexpired connection in `org`.
pub async fn has_live_agent_connection_actor(
    tx: &mut Tx,
    org: Uuid,
    actor: &str,
    now: DateTime<Utc>,
) -> anyhow::Result<bool> {
    let row = sqlx::query(
        "SELECT 1 AS ok FROM agent_connections \
         WHERE org_id = $1 AND actor = $2 AND revoked_at IS NULL AND expires_at > $3 \
         LIMIT 1",
    )
    .bind(org)
    .bind(actor)
    .bind(now)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.is_some())
}

/// A dead connection automatically revoked before reusing its actor name.
pub struct DeadConnection {
    pub id: Uuid,
    pub client_name: String,
    pub actor: String,
    pub reason: &'static str,
}

/// Revokes any unrevoked connection of `org` with `actor` that is either:
/// - past `expires_at` (`reason = "expired"`), or
/// - has no token at all and whose authorization code has expired unconsumed
///   (`reason = "abandoned"`).
///
/// Connections with live tokens or an unexpired/consumed code are left intact.
pub async fn revoke_dead_connections_for_actor(
    tx: &mut Tx,
    org: Uuid,
    actor: &str,
    now: DateTime<Utc>,
) -> anyhow::Result<Vec<DeadConnection>> {
    let rows = sqlx::query(
        "SELECT id, client_name, actor, expires_at \
         FROM agent_connections \
         WHERE org_id = $1 AND actor = $2 AND revoked_at IS NULL \
         FOR UPDATE",
    )
    .bind(org)
    .bind(actor)
    .fetch_all(&mut **tx)
    .await?;
    let mut revoked = Vec::new();
    for r in rows {
        let id: Uuid = r.get("id");
        let client_name: String = r.get("client_name");
        let conn_actor: String = r.get("actor");
        let expires_at: DateTime<Utc> = r.get("expires_at");
        let reason = if expires_at <= now {
            Some(("system:expired", "expired"))
        } else {
            let has_token: bool =
                sqlx::query("SELECT 1 FROM oauth_tokens WHERE connection_id = $1 LIMIT 1")
                    .bind(id)
                    .fetch_optional(&mut **tx)
                    .await?
                    .is_some();
            if has_token {
                None
            } else {
                let has_live_or_used_code: bool = sqlx::query(
                    "SELECT 1 FROM oauth_codes \
                     WHERE connection_id = $1 AND (consumed_at IS NOT NULL OR expires_at > $2) \
                     LIMIT 1",
                )
                .bind(id)
                .bind(now)
                .fetch_optional(&mut **tx)
                .await?
                .is_some();
                if has_live_or_used_code {
                    None
                } else {
                    Some(("system:abandoned", "abandoned"))
                }
            }
        };
        if let Some((by, reason)) = reason
            && revoke_connection_internal(tx, id, by, now).await?.is_some()
        {
            revoked.push(DeadConnection {
                id,
                client_name,
                actor: conn_actor,
                reason,
            });
        }
    }
    Ok(revoked)
}

/// Inserts a single-use authorization code inside the command's transaction.
pub async fn insert_oauth_code(tx: &mut Tx, c: &NewOAuthCode<'_>) -> anyhow::Result<()> {
    sqlx::query(
        "INSERT INTO oauth_codes \
         (code_hash, org_id, connection_id, client_id, redirect_uri, code_challenge, resource, scopes, created_at, expires_at) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)",
    )
    .bind(c.code_hash)
    .bind(c.org_id)
    .bind(c.connection_id)
    .bind(c.client_id)
    .bind(c.redirect_uri)
    .bind(c.code_challenge)
    .bind(c.resource)
    .bind(c.scopes)
    .bind(c.created_at)
    .bind(c.expires_at)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// This organization's agent connections, active first, newest first.
pub async fn agent_connections(tx: &mut Tx, org: Uuid) -> anyhow::Result<Vec<AgentConnection>> {
    let rows = sqlx::query(
        "SELECT id, org_id, client_id, client_name, redirect_host, actor, scopes, toolsets, \
                approved_by, approved_at, expires_at, last_used_at, revoked_at, revoked_by \
         FROM agent_connections \
         WHERE org_id = $1 \
         ORDER BY revoked_at IS NOT NULL, approved_at DESC",
    )
    .bind(org)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows.iter().map(connection_from).collect())
}

pub enum SetToolsetsResult {
    NotFound,
    Revoked(AgentConnection),
    Unchanged(AgentConnection),
    Updated(AgentConnection),
}

/// Updates the MCP toolset filter for one active agent connection.
pub async fn set_agent_connection_toolsets(
    tx: &mut Tx,
    org: Uuid,
    id: Uuid,
    toolsets: Option<&[String]>,
) -> anyhow::Result<SetToolsetsResult> {
    let row = sqlx::query(
        "SELECT id, org_id, client_id, client_name, redirect_host, actor, scopes, toolsets, \
                approved_by, approved_at, expires_at, last_used_at, revoked_at, revoked_by \
         FROM agent_connections WHERE id = $1 AND org_id = $2 FOR UPDATE",
    )
    .bind(id)
    .bind(org)
    .fetch_optional(&mut **tx)
    .await?;
    let Some(row) = row else {
        return Ok(SetToolsetsResult::NotFound);
    };
    let mut conn = connection_from(&row);
    if conn.revoked_at.is_some() {
        return Ok(SetToolsetsResult::Revoked(conn));
    }
    if conn.toolsets.as_deref() == toolsets {
        return Ok(SetToolsetsResult::Unchanged(conn));
    }
    sqlx::query(
        "UPDATE agent_connections SET toolsets = $3 \
         WHERE id = $1 AND org_id = $2",
    )
    .bind(id)
    .bind(org)
    .bind(toolsets)
    .execute(&mut **tx)
    .await?;
    conn.toolsets = toolsets.map(|s| s.to_vec());
    Ok(SetToolsetsResult::Updated(conn))
}

/// Revokes one of this organization's agent connections and all of its tokens.
/// Returns `None` if no such connection exists, or `Some((conn, changed))`.
pub async fn revoke_agent_connection(
    tx: &mut Tx,
    org: Uuid,
    id: Uuid,
    by: &str,
    at: DateTime<Utc>,
) -> anyhow::Result<Option<(AgentConnection, bool)>> {
    let row = sqlx::query(
        "SELECT id, org_id, client_id, client_name, redirect_host, actor, scopes, toolsets, \
                approved_by, approved_at, expires_at, last_used_at, revoked_at, revoked_by \
         FROM agent_connections WHERE id = $1 AND org_id = $2 FOR UPDATE",
    )
    .bind(id)
    .bind(org)
    .fetch_optional(&mut **tx)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let mut conn = connection_from(&row);
    if conn.revoked_at.is_some() {
        return Ok(Some((conn, false)));
    }
    revoke_connection_internal(tx, id, by, at).await?;
    conn.revoked_at = Some(at);
    conn.revoked_by = Some(by.to_owned());
    Ok(Some((conn, true)))
}

/// Revokes all active connections approved by `approver_actor` in this org,
/// together with their active tokens. Used when an Admin is removed or loses
/// the Admin role.
pub async fn revoke_connections_approved_by(
    tx: &mut Tx,
    org: Uuid,
    approver_actor: &str,
    by: &str,
    at: DateTime<Utc>,
) -> anyhow::Result<Vec<Uuid>> {
    let ids: Vec<Uuid> = sqlx::query_scalar(
        "UPDATE agent_connections \
         SET revoked_at = $3, revoked_by = $4 \
         WHERE org_id = $1 AND approved_by = $2 AND revoked_at IS NULL \
         RETURNING id",
    )
    .bind(org)
    .bind(approver_actor)
    .bind(at)
    .bind(by)
    .fetch_all(&mut **tx)
    .await?;
    if !ids.is_empty() {
        sqlx::query(
            "UPDATE oauth_tokens SET revoked_at = $2 \
             WHERE connection_id = ANY($1) AND revoked_at IS NULL",
        )
        .bind(&ids)
        .bind(at)
        .execute(&mut **tx)
        .await?;
    }
    Ok(ids)
}

/// Removes expired unconsumed codes, expired/revoked access tokens, expired/revoked
/// unrotated refresh tokens, and connections revoked or expired before
/// `connection_cutoff`. Keeps consumed codes and rotated refresh tokens until
/// their connection is removed (via `ON DELETE CASCADE`) so reuse is still
/// detected.
pub async fn prune_oauth(
    tx: &mut Tx,
    org: Uuid,
    now: DateTime<Utc>,
    connection_cutoff: DateTime<Utc>,
) -> anyhow::Result<u64> {
    let mut total = 0u64;
    total += sqlx::query(
        "DELETE FROM oauth_codes \
         WHERE org_id = $1 AND consumed_at IS NULL AND expires_at < $2",
    )
    .bind(org)
    .bind(now)
    .execute(&mut **tx)
    .await?
    .rows_affected();

    total += sqlx::query(
        "DELETE FROM oauth_tokens \
         WHERE org_id = $1 AND kind = 'access' AND (expires_at < $2 OR revoked_at IS NOT NULL)",
    )
    .bind(org)
    .bind(now)
    .execute(&mut **tx)
    .await?
    .rows_affected();

    total += sqlx::query(
        "DELETE FROM oauth_tokens \
         WHERE org_id = $1 AND kind = 'refresh' AND rotated_at IS NULL \
           AND (expires_at < $2 OR revoked_at IS NOT NULL)",
    )
    .bind(org)
    .bind(now)
    .execute(&mut **tx)
    .await?
    .rows_affected();

    total += sqlx::query(
        "DELETE FROM agent_connections \
         WHERE org_id = $1 \
           AND ((revoked_at IS NOT NULL AND revoked_at < $2) OR expires_at < $2)",
    )
    .bind(org)
    .bind(connection_cutoff)
    .execute(&mut **tx)
    .await?
    .rows_affected();

    Ok(total)
}
