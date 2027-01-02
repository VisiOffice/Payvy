//! OAuth 2.1 + PKCE discovery, dynamic client registration, token exchange,
//! refresh rotation, and revocation for remote MCP clients.
//!
//! All endpoints here are gated on `PAYVY_PUBLIC_URL` (`state.auth`): when it
//! is unset, every OAuth and discovery endpoint returns JSON 404 and `/mcp`
//! behaves identically to before. The issuer and canonical resource are always
//! derived from `PAYVY_PUBLIC_URL`, never from the `Host` header.

use std::collections::HashMap;
use std::sync::Mutex;

use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get, post};
use axum::{Json, Router};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::{DateTime, Duration, Utc};
use payvy_store::{CodeExchange, CodeExchangeResult, RefreshExchange, RefreshExchangeResult};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::commands::connections::{normalize_scopes, redirect_host, slug_agent_name};
use crate::{AppState, auth, hash_key, secret_eq};

pub const DEFAULT_MCP_ALLOWED_ORIGINS: &[&str] = &["https://claude.ai", "https://claude.com"];
pub const SUPPORTED_MCP_PROTOCOLS: &[&str] = &["2025-03-26", "2025-06-18", "2025-11-25"];

const ACCESS_TOKEN_MINUTES: i64 = 15;
const REFRESH_TOKEN_DAYS: i64 = 30;
const PRUNE_REVOKED_DAYS: i64 = 30;
const RATE_WINDOW_MINUTES: i64 = 15;
const REGISTER_LIMIT: usize = 60;
const TOKEN_LIMIT: usize = 120;

/// Simple in-memory per-address sliding-window rate limiter keyed by client
/// address (using `AppState::clock` so tests remain deterministic).
#[derive(Default)]
pub struct RateLimiter {
    buckets: Mutex<HashMap<String, Vec<DateTime<Utc>>>>,
}

impl RateLimiter {
    pub fn check(&self, key: &str, now: DateTime<Utc>, limit: usize) -> bool {
        let cutoff = now - Duration::minutes(RATE_WINDOW_MINUTES);
        let Ok(mut map) = self.buckets.lock() else {
            return true;
        };
        if map.len() > 10_000 {
            map.retain(|_, times| {
                times.retain(|t| *t > cutoff);
                !times.is_empty()
            });
        }
        let entry = map.entry(key.to_owned()).or_default();
        entry.retain(|t| *t > cutoff);
        if entry.len() >= limit {
            return false;
        }
        entry.push(now);
        true
    }
}

pub fn routes() -> Router<AppState> {
    Router::new()
        .route(
            "/.well-known/oauth-protected-resource",
            get(protected_resource_metadata),
        )
        .route(
            "/.well-known/oauth-protected-resource/mcp",
            get(protected_resource_metadata),
        )
        .route(
            "/.well-known/oauth-authorization-server",
            get(authorization_server_metadata),
        )
        .route("/.well-known/{*rest}", any(json_not_found))
        .route("/oauth/register", post(register))
        .route("/oauth/client/{id}", get(client_info))
        .route("/oauth/token", post(token))
        .route("/oauth/revoke", post(revoke))
        .route("/oauth/{*rest}", any(json_not_found))
}

fn no_store(mut res: Response) -> Response {
    res.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    res
}

fn json_no_store(status: StatusCode, body: Value) -> Response {
    no_store((status, Json(body)).into_response())
}

fn oauth_error(status: StatusCode, code: &str, description: &str) -> Response {
    json_no_store(
        status,
        json!({ "error": code, "error_description": description }),
    )
}

async fn json_not_found() -> Response {
    json_no_store(StatusCode::NOT_FOUND, json!({ "error": "not_found" }))
}

/// Client address for rate limiting.
///
/// In hosted Payvy, traffic enters through Cloudflare (`payvy-web` Worker on
/// `app.payvy.com`), which overwrites `CF-Connecting-IP` at the edge before
/// forwarding to `dev.payvy.com` (nginx → kamal-proxy → Rust). When
/// `CF-Connecting-IP` is absent (direct/self-hosted behind a reverse proxy),
/// we take the *rightmost* `X-Forwarded-For` entry added by the nearest proxy
/// — never the leftmost entry, which the caller can spoof. Direct connections
/// with neither header fall back to `"local"`.
pub(crate) fn client_addr(headers: &HeaderMap) -> String {
    if let Some(ip) = headers
        .get("cf-connecting-ip")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return ip.to_owned();
    }
    if let Some(xff) = headers
        .get("x-forwarded-for")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.rsplit(',').map(str::trim).find(|p| !p.is_empty()))
    {
        return xff.to_owned();
    }
    "local".to_owned()
}

/// Validates a `return_to` path for email-link sign-in: only `/bills/{uuid}`
/// or `/connect/authorize?...` may survive sign-in, never an external URL.
pub(crate) fn sanitize_return_to(raw: &str) -> Option<String> {
    if raw.len() > 2048 || raw.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return None;
    }
    if let Some(id) = raw.strip_prefix("/bills/")
        && uuid::Uuid::parse_str(id).is_ok()
    {
        return Some(format!("/bills/{id}"));
    }
    if let Some(query) = raw.strip_prefix("/connect/authorize?")
        && !query.is_empty()
        && !raw.starts_with("//")
    {
        return Some(raw.to_owned());
    }
    None
}

async fn protected_resource_metadata(State(state): State<AppState>) -> Response {
    let Some(auth) = state.auth.as_ref() else {
        return json_not_found().await;
    };
    let origin = &auth.public_url;
    json_no_store(
        StatusCode::OK,
        json!({
            "resource": format!("{origin}/mcp"),
            "authorization_servers": [origin],
            "scopes_supported": ["read", "prepare"],
            "bearer_methods_supported": ["header"],
        }),
    )
}

async fn authorization_server_metadata(State(state): State<AppState>) -> Response {
    let Some(auth) = state.auth.as_ref() else {
        return json_not_found().await;
    };
    let origin = &auth.public_url;
    json_no_store(
        StatusCode::OK,
        json!({
            "issuer": origin,
            "authorization_endpoint": format!("{origin}/connect/authorize"),
            "token_endpoint": format!("{origin}/oauth/token"),
            "registration_endpoint": format!("{origin}/oauth/register"),
            "revocation_endpoint": format!("{origin}/oauth/revoke"),
            "response_types_supported": ["code"],
            "grant_types_supported": ["authorization_code", "refresh_token"],
            "code_challenge_methods_supported": ["S256"],
            "token_endpoint_auth_methods_supported": ["none"],
            "scopes_supported": ["read", "prepare"],
        }),
    )
}

#[derive(Deserialize)]
struct RegisterRequest {
    client_name: Option<String>,
    redirect_uris: Option<Vec<String>>,
    token_endpoint_auth_method: Option<String>,
    grant_types: Option<Vec<String>>,
    response_types: Option<Vec<String>>,
}

/// Validates a redirect URI per OAuth 2.1 / RFC 8252:
/// - `https` with a non-empty host, OR `http` on literal loopback
///   (`127.0.0.1`, `[::1]`, `localhost`)
/// - no fragments, no wildcards, no userinfo.
fn valid_redirect_uri(raw: &str) -> bool {
    if raw.is_empty() || raw.len() > 2048 || raw.contains('*') {
        return false;
    }
    let Ok(url) = reqwest::Url::parse(raw) else {
        return false;
    };
    if url.fragment().is_some() || !url.username().is_empty() || url.password().is_some() {
        return false;
    }
    let Some(host) = url.host_str() else {
        return false;
    };
    match url.scheme() {
        "https" => !host.is_empty(),
        "http" => matches!(host, "localhost" | "127.0.0.1" | "[::1]"),
        _ => false,
    }
}

async fn register(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let Some(_) = state.auth.as_ref() else {
        return json_not_found().await;
    };
    let now = (state.clock)();
    let addr = format!("reg:{}", client_addr(&headers));
    if !state.oauth_limiter.check(&addr, now, REGISTER_LIMIT) {
        return oauth_error(
            StatusCode::TOO_MANY_REQUESTS,
            "too_many_requests",
            "Too many client registrations; try again later.",
        );
    }
    let Ok(req) = serde_json::from_slice::<RegisterRequest>(&body) else {
        return oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_client_metadata",
            "Request body must be a JSON object.",
        );
    };
    if let Some(method) = req.token_endpoint_auth_method.as_deref()
        && method != "none"
    {
        return oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_client_metadata",
            "Only public clients (token_endpoint_auth_method: none) are supported.",
        );
    }
    if let Some(grants) = req.grant_types.as_ref()
        && !grants
            .iter()
            .all(|g| g == "authorization_code" || g == "refresh_token")
    {
        return oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_client_metadata",
            "Unsupported grant_types.",
        );
    }
    if let Some(responses) = req.response_types.as_ref()
        && !responses.iter().all(|r| r == "code")
    {
        return oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_client_metadata",
            "Unsupported response_types.",
        );
    }
    let client_name = req
        .client_name
        .as_deref()
        .map(str::trim)
        .unwrap_or_default();
    if client_name.is_empty()
        || client_name.chars().count() > 200
        || client_name.chars().any(|c| c.is_control())
    {
        return oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_client_metadata",
            "client_name must be 1 to 200 printable characters.",
        );
    }
    let Some(redirect_uris) = req.redirect_uris else {
        return oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_redirect_uri",
            "redirect_uris is required.",
        );
    };
    if redirect_uris.is_empty() || redirect_uris.len() > 10 {
        return oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_redirect_uri",
            "Provide between 1 and 10 redirect_uris.",
        );
    }
    for uri in &redirect_uris {
        if !valid_redirect_uri(uri) {
            return oauth_error(
                StatusCode::BAD_REQUEST,
                "invalid_redirect_uri",
                "redirect_uris must use https (or http on localhost / 127.0.0.1 / [::1]) with no fragments or wildcards.",
            );
        }
    }
    let id = Uuid::new_v4();
    let client = match state
        .store
        .register_oauth_client(id, client_name, &redirect_uris, now)
        .await
    {
        Ok(c) => c,
        Err(e) => {
            tracing::error!("oauth register: {e:#}");
            return oauth_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "server_error",
                "Could not register client.",
            );
        }
    };
    json_no_store(
        StatusCode::CREATED,
        json!({
            "client_id": client.id,
            "client_name": client.client_name,
            "redirect_uris": client.redirect_uris,
            "grant_types": ["authorization_code", "refresh_token"],
            "response_types": ["code"],
            "token_endpoint_auth_method": "none",
            "client_id_issued_at": client.created_at.timestamp(),
        }),
    )
}

async fn client_info(State(state): State<AppState>, Path(id): Path<Uuid>) -> Response {
    let Some(auth) = state.auth.as_ref() else {
        return json_not_found().await;
    };
    let client = match state.store.oauth_client(id).await {
        Ok(Some(c)) => c,
        Ok(None) => return json_not_found().await,
        Err(e) => {
            tracing::error!("oauth client_info: {e:#}");
            return oauth_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "server_error",
                "Could not look up client.",
            );
        }
    };
    let redirect_hosts: Vec<String> = client
        .redirect_uris
        .iter()
        .filter_map(|u| reqwest::Url::parse(u).ok())
        .map(|u| redirect_host(&u))
        .collect();
    json_no_store(
        StatusCode::OK,
        json!({
            "client_id": client.id,
            "client_name": client.client_name,
            "redirect_uris": client.redirect_uris,
            "redirect_hosts": redirect_hosts,
            "suggested_name": slug_agent_name(&client.client_name),
            "resource": format!("{}/mcp", auth.public_url),
            "available_toolsets": payvy_domain::toolsets::TOOLSETS,
        }),
    )
}

fn parse_form(body: &[u8]) -> HashMap<String, String> {
    url_form_pairs(body)
}

fn url_form_pairs(body: &[u8]) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let Ok(s) = std::str::from_utf8(body) else {
        return map;
    };
    for (k, v) in reqwest::Url::parse(&format!("http://x/?{s}"))
        .map(|u| {
            u.query_pairs()
                .map(|(k, v)| (k.into_owned(), v.into_owned()))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default()
    {
        map.insert(k, v);
    }
    map
}

fn valid_code_verifier(v: &str) -> bool {
    (43..=128).contains(&v.len())
        && v.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~'))
}

fn s256_challenge(verifier: &str) -> String {
    let digest = Sha256::digest(verifier.as_bytes());
    URL_SAFE_NO_PAD.encode(digest)
}

async fn token(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let Some(auth_cfg) = state.auth.as_ref() else {
        return json_not_found().await;
    };
    let now = (state.clock)();
    let addr = format!("tok:{}", client_addr(&headers));
    if !state.oauth_limiter.check(&addr, now, TOKEN_LIMIT) {
        return oauth_error(
            StatusCode::TOO_MANY_REQUESTS,
            "too_many_requests",
            "Too many token requests; try again later.",
        );
    }
    let form = parse_form(&body);
    let canonical_resource = format!("{}/mcp", auth_cfg.public_url);
    match form.get("grant_type").map(String::as_str) {
        Some("authorization_code") => {
            let Some(code) = form.get("code").filter(|s| !s.is_empty()) else {
                return oauth_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_request",
                    "code is required",
                );
            };
            let Some(redirect_uri) = form.get("redirect_uri").filter(|s| !s.is_empty()) else {
                return oauth_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_request",
                    "redirect_uri is required",
                );
            };
            let Some(verifier) = form.get("code_verifier").filter(|s| !s.is_empty()) else {
                return oauth_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_request",
                    "code_verifier is required",
                );
            };
            if !valid_code_verifier(verifier) {
                return oauth_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_grant",
                    "code_verifier is malformed",
                );
            }
            let Some(client_id) = form.get("client_id").and_then(|s| Uuid::parse_str(s).ok())
            else {
                return oauth_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_client",
                    "client_id is required",
                );
            };
            let Some(resource) = form.get("resource").filter(|s| !s.is_empty()) else {
                return oauth_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_target",
                    "resource is required",
                );
            };
            if resource != &canonical_resource {
                return oauth_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_target",
                    "resource does not match this server",
                );
            }
            let (access_token, refresh_token) = match (auth::random_token(), auth::random_token()) {
                (Ok(a), Ok(r)) => (a, r),
                (Err(e), _) | (_, Err(e)) => {
                    tracing::error!("oauth random_token: {e:#}");
                    return oauth_error(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "server_error",
                        "Could not generate token.",
                    );
                }
            };
            let computed = s256_challenge(verifier);
            let res = state
                .store
                .exchange_oauth_code(
                    &CodeExchange {
                        code_hash: &hash_key(code),
                        client_id,
                        redirect_uri,
                        resource,
                        access_hash: &hash_key(&access_token),
                        refresh_hash: &hash_key(&refresh_token),
                        access_expires_at: now + Duration::minutes(ACCESS_TOKEN_MINUTES),
                        refresh_expires_at: now + Duration::days(REFRESH_TOKEN_DAYS),
                        now,
                    },
                    |stored_challenge| secret_eq(&computed, stored_challenge),
                )
                .await;
            match res {
                Ok(CodeExchangeResult::Ok { scopes, .. }) => json_no_store(
                    StatusCode::OK,
                    json!({
                        "access_token": access_token,
                        "token_type": "Bearer",
                        "expires_in": ACCESS_TOKEN_MINUTES * 60,
                        "refresh_token": refresh_token,
                        "scope": scopes.join(" "),
                    }),
                ),
                Ok(CodeExchangeResult::Reused) => oauth_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_grant",
                    "Authorization code was already used; connection has been revoked.",
                ),
                Ok(CodeExchangeResult::Invalid) => oauth_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_grant",
                    "Authorization code is invalid, expired, or does not match.",
                ),
                Err(e) => {
                    tracing::error!("oauth exchange_code: {e:#}");
                    oauth_error(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "server_error",
                        "Token exchange failed.",
                    )
                }
            }
        }
        Some("refresh_token") => {
            let Some(refresh) = form.get("refresh_token").filter(|s| !s.is_empty()) else {
                return oauth_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_request",
                    "refresh_token is required",
                );
            };
            if let Some(resource) = form.get("resource").filter(|s| !s.is_empty())
                && resource != &canonical_resource
            {
                return oauth_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_target",
                    "resource does not match this server",
                );
            }
            let client_id = match form.get("client_id").filter(|s| !s.is_empty()) {
                Some(s) => match Uuid::parse_str(s) {
                    Ok(id) => Some(id),
                    Err(_) => {
                        return oauth_error(
                            StatusCode::BAD_REQUEST,
                            "invalid_client",
                            "Invalid client_id.",
                        );
                    }
                },
                None => None,
            };
            let requested_scopes = match form.get("scope").filter(|s| !s.is_empty()) {
                Some(raw) => {
                    let parts: Vec<String> = raw.split_whitespace().map(str::to_owned).collect();
                    match normalize_scopes(&parts) {
                        Ok(s) => Some(s),
                        Err(_) => {
                            return oauth_error(
                                StatusCode::BAD_REQUEST,
                                "invalid_scope",
                                "Requested scope is invalid.",
                            );
                        }
                    }
                }
                None => None,
            };
            let (new_access, new_refresh) = match (auth::random_token(), auth::random_token()) {
                (Ok(a), Ok(r)) => (a, r),
                (Err(e), _) | (_, Err(e)) => {
                    tracing::error!("oauth random_token: {e:#}");
                    return oauth_error(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "server_error",
                        "Could not generate token.",
                    );
                }
            };
            let res = state
                .store
                .rotate_refresh_token(&RefreshExchange {
                    refresh_hash: &hash_key(refresh),
                    client_id,
                    requested_scopes: requested_scopes.as_deref(),
                    new_access_hash: &hash_key(&new_access),
                    new_refresh_hash: &hash_key(&new_refresh),
                    access_expires_at: now + Duration::minutes(ACCESS_TOKEN_MINUTES),
                    refresh_expires_at: now + Duration::days(REFRESH_TOKEN_DAYS),
                    now,
                })
                .await;
            match res {
                Ok(RefreshExchangeResult::Ok { scopes, .. }) => json_no_store(
                    StatusCode::OK,
                    json!({
                        "access_token": new_access,
                        "token_type": "Bearer",
                        "expires_in": ACCESS_TOKEN_MINUTES * 60,
                        "refresh_token": new_refresh,
                        "scope": scopes.join(" "),
                    }),
                ),
                Ok(RefreshExchangeResult::Reused) => oauth_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_grant",
                    "Refresh token was already used; connection has been revoked.",
                ),
                Ok(RefreshExchangeResult::Invalid) => oauth_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_grant",
                    "Refresh token is invalid, expired, or revoked.",
                ),
                Err(e) => {
                    tracing::error!("oauth rotate_refresh: {e:#}");
                    oauth_error(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "server_error",
                        "Token refresh failed.",
                    )
                }
            }
        }
        _ => oauth_error(
            StatusCode::BAD_REQUEST,
            "unsupported_grant_type",
            "Supported grant types are authorization_code and refresh_token.",
        ),
    }
}

async fn revoke(State(state): State<AppState>, body: axum::body::Bytes) -> Response {
    let Some(_) = state.auth.as_ref() else {
        return json_not_found().await;
    };
    let form = parse_form(&body);
    let Some(token) = form.get("token").filter(|s| !s.is_empty()) else {
        return oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "token is required",
        );
    };
    let now = (state.clock)();
    if let Err(e) = state.store.revoke_oauth_token(&hash_key(token), now).await {
        tracing::error!("oauth revoke: {e:#}");
        return oauth_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "server_error",
            "Revocation failed.",
        );
    }
    // RFC 7009: 200 OK even if the token was unknown or already revoked.
    no_store(StatusCode::OK.into_response())
}

/// Periodic cleanup of expired OAuth codes, expired tokens, and long-revoked
/// connections (preserving consumed codes and rotated refresh tokens until
/// their connection is removed).
pub async fn prune_loop(state: AppState) {
    let mut interval = tokio::time::interval(std::time::Duration::from_secs(3600));
    loop {
        interval.tick().await;
        if let Err(e) = prune_once(&state).await {
            tracing::warn!("oauth prune: {e:#}");
        }
    }
}

pub async fn prune_once(state: &AppState) -> anyhow::Result<u64> {
    let now = (state.clock)();
    let cutoff = now - Duration::days(PRUNE_REVOKED_DAYS);
    let orgs = state.store.org_ids().await?;
    let mut total = 0;
    for org in orgs {
        let mut tx = state.store.begin(org).await?;
        total += payvy_store::prune_oauth(&mut tx, org, now, cutoff).await?;
        tx.commit().await?;
    }
    Ok(total)
}

#[cfg(test)]
mod tests {
    use super::client_addr;
    use axum::http::{HeaderMap, HeaderValue};

    #[test]
    fn rate_limit_addr_prefers_cf_connecting_ip_then_rightmost_xff_then_local() {
        let mut h = HeaderMap::new();
        assert_eq!(client_addr(&h), "local");

        // Spoofed leftmost X-Forwarded-For must be ignored; rightmost proxy entry wins.
        h.insert(
            "x-forwarded-for",
            HeaderValue::from_static("1.2.3.4, 198.51.100.7"),
        );
        assert_eq!(client_addr(&h), "198.51.100.7");

        // Cloudflare's CF-Connecting-IP wins over X-Forwarded-For.
        h.insert("cf-connecting-ip", HeaderValue::from_static("203.0.113.9"));
        assert_eq!(client_addr(&h), "203.0.113.9");
    }
}
