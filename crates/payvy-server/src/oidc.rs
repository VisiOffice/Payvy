//! OpenID Connect client primitives: discovery, PKCE (S256), safe pinned HTTP
//! fetches, bounded JWKS cache, and full RS256/ES256 ID token verification via
//! `ring`.
//!
//! Never logs or stores provider response bodies, client secrets, or tokens.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use chrono::{DateTime, Utc};
use payvy_domain::webhooks::{UrlShape, check_url_shape, loopback_ip, refused_ip};
use ring::signature;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{Clock, secret_eq};

/// Maximum response body size read from any OIDC provider endpoint (256 KiB).
pub const MAX_RESPONSE_BYTES: usize = 256 * 1024;
/// Allowed clock skew on `exp` and `iat` (seconds).
pub const CLOCK_LEEWAY_SECS: i64 = 60;
/// Bounded lifetime of cached JWKS entries.
const JWKS_TTL_SECS: i64 = 3600;
/// Minimum interval between forced JWKS refetches on unknown `kid`.
const JWKS_REFETCH_COOLDOWN_SECS: i64 = 30;
/// Upper bound on distinct JWKS URLs held in memory.
const JWKS_MAX_ENTRIES: usize = 512;

/// Fixed failure categories suitable for history/events (never provider bodies).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OidcError {
    InvalidUrl,
    RefusedAddress,
    ProviderError,
    IssuerMismatch,
    TokenInvalid,
}

impl OidcError {
    pub fn as_history_word(self) -> &'static str {
        match self {
            Self::TokenInvalid => "token_invalid",
            Self::InvalidUrl
            | Self::RefusedAddress
            | Self::ProviderError
            | Self::IssuerMismatch => "provider_error",
        }
    }

    pub fn message(self) -> &'static str {
        match self {
            Self::InvalidUrl => "the provider URL must use https and have a valid host",
            Self::RefusedAddress => "the provider address is not permitted",
            Self::ProviderError => "the identity provider did not return a valid response",
            Self::IssuerMismatch => {
                "the provider discovery document issuer does not match the configured issuer"
            }
            Self::TokenInvalid => "the identity token could not be verified",
        }
    }
}

impl std::fmt::Display for OidcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message())
    }
}

/// Pure URL shape check for OIDC endpoints (issuer, discovery, jwks, token,
/// authorize). Reuses the shared webhook URL rule (`https://` in release;
/// `http://127.0.0.1` / `localhost` allowed only when `allow_loopback_http`).
pub fn validate_endpoint_url(url: &str, allow_loopback_http: bool) -> Result<UrlShape, OidcError> {
    let trimmed = url.trim();
    if trimmed != url || trimmed.chars().any(char::is_control) {
        return Err(OidcError::InvalidUrl);
    }
    let shape = check_url_shape(trimmed, allow_loopback_http).map_err(|_| OidcError::InvalidUrl)?;
    // Reject literal IP hosts that are refused (or loopback when disallowed) right away.
    if let Ok(ip) = shape.host.parse::<IpAddr>() {
        check_resolved_ips(&[ip], allow_loopback_http)?;
    }
    Ok(shape)
}

/// Pure resolved-IP check reusing `payvy_domain::webhooks::{refused_ip, loopback_ip}`.
pub fn check_resolved_ips(ips: &[IpAddr], allow_loopback: bool) -> Result<(), OidcError> {
    if ips.is_empty() {
        return Err(OidcError::ProviderError);
    }
    for &ip in ips {
        if refused_ip(ip) || (loopback_ip(ip) && !allow_loopback) {
            return Err(OidcError::RefusedAddress);
        }
    }
    Ok(())
}

/// Resolves and checks every IP for an OIDC URL, returning the pinned
/// `SocketAddr` to connect to.
pub async fn resolve_checked_url(url: &str) -> Result<(UrlShape, SocketAddr), OidcError> {
    let allow_loopback = cfg!(debug_assertions);
    let shape = validate_endpoint_url(url, allow_loopback)?;
    let addrs: Vec<SocketAddr> = if let Ok(ip) = shape.host.parse::<IpAddr>() {
        vec![SocketAddr::new(ip, shape.port)]
    } else {
        tokio::net::lookup_host((shape.host.as_str(), shape.port))
            .await
            .map_err(|_| OidcError::ProviderError)?
            .collect()
    };
    let ips: Vec<IpAddr> = addrs.iter().map(SocketAddr::ip).collect();
    check_resolved_ips(&ips, allow_loopback)?;
    Ok((shape, addrs[0]))
}

/// Validates a same-origin post-sign-in path (no open redirects).
pub fn sanitize_return_to(raw: Option<&str>) -> String {
    let Some(s) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return "/".to_owned();
    };
    if s.len() > 512
        || !s.starts_with('/')
        || s.starts_with("//")
        || s.starts_with("/\\")
        || s.contains('\\')
        || s.chars().any(char::is_control)
        || s == "/sign-in"
        || s.starts_with("/sign-in?")
        || s.starts_with("/auth/")
    {
        return "/".to_owned();
    }
    s.to_owned()
}

/// Validates a DNS domain name for SSO domain discovery/verification.
pub fn validate_domain(raw: &str) -> Result<String, &'static str> {
    let d = raw.trim().to_ascii_lowercase();
    if d.len() < 3 || d.len() > 253 {
        return Err("domain must be between 3 and 253 characters");
    }
    if d.parse::<IpAddr>().is_ok() {
        return Err("domain must be a hostname, not an IP address");
    }
    if d.starts_with('.') || d.ends_with('.') || !d.contains('.') {
        return Err("domain must be a valid hostname like company.com");
    }
    let labels: Vec<&str> = d.split('.').collect();
    if labels.len() < 2 {
        return Err("domain must include a top-level domain");
    }
    for label in &labels {
        if label.is_empty()
            || label.len() > 63
            || label.starts_with('-')
            || label.ends_with('-')
            || !label
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        {
            return Err("domain contains invalid characters");
        }
    }
    let tld = labels.last().unwrap();
    if tld.len() < 2 || !tld.bytes().all(|b| b.is_ascii_lowercase()) {
        return Err("domain must end with a valid top-level domain");
    }
    Ok(d)
}

/// PKCE S256 code challenge (`BASE64URL(SHA256(verifier))`).
pub fn pkce_challenge(verifier: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClientAuthMethod {
    Basic,
    Post,
}

#[derive(Debug, Clone, Deserialize)]
pub struct DiscoveryDoc {
    pub issuer: String,
    pub authorization_endpoint: String,
    pub token_endpoint: String,
    pub jwks_uri: String,
    #[serde(default)]
    pub end_session_endpoint: Option<String>,
    #[serde(default)]
    pub token_endpoint_auth_methods_supported: Option<Vec<String>>,
}

impl DiscoveryDoc {
    /// Prefers `client_secret_basic`; falls back to `client_secret_post` only
    /// when discovery explicitly lists supported methods without `basic`.
    pub fn client_auth_method(&self) -> ClientAuthMethod {
        match &self.token_endpoint_auth_methods_supported {
            Some(methods)
                if !methods.iter().any(|m| m == "client_secret_basic")
                    && methods.iter().any(|m| m == "client_secret_post") =>
            {
                ClientAuthMethod::Post
            }
            _ => ClientAuthMethod::Basic,
        }
    }
}

pub(crate) fn pinned_client(
    shape: &UrlShape,
    addr: SocketAddr,
) -> Result<reqwest::Client, OidcError> {
    let mut builder = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(10))
        .user_agent("Payvy-OIDC");
    if shape.host.parse::<IpAddr>().is_err() {
        builder = builder.resolve(&shape.host, addr);
    }
    builder.build().map_err(|_| OidcError::ProviderError)
}

async fn read_bounded(mut resp: reqwest::Response) -> Result<Vec<u8>, OidcError> {
    if !resp.status().is_success() {
        return Err(OidcError::ProviderError);
    }
    if resp
        .content_length()
        .is_some_and(|len| len as usize > MAX_RESPONSE_BYTES)
    {
        return Err(OidcError::ProviderError);
    }
    let mut buf = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|_| OidcError::ProviderError)? {
        if buf.len() + chunk.len() > MAX_RESPONSE_BYTES {
            return Err(OidcError::ProviderError);
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

/// Fetches and validates `{issuer}/.well-known/openid-configuration`.
pub async fn fetch_discovery(issuer: &str) -> Result<DiscoveryDoc, OidcError> {
    let allow_loopback = cfg!(debug_assertions);
    validate_endpoint_url(issuer, allow_loopback)?;
    let discovery_url = format!(
        "{}/.well-known/openid-configuration",
        issuer.trim_end_matches('/')
    );
    let (shape, addr) = resolve_checked_url(&discovery_url).await?;
    let client = pinned_client(&shape, addr)?;
    let resp = client
        .get(&discovery_url)
        .header(reqwest::header::ACCEPT, "application/json")
        .send()
        .await
        .map_err(|_| OidcError::ProviderError)?;
    let body = read_bounded(resp).await?;
    let doc: DiscoveryDoc = serde_json::from_slice(&body).map_err(|_| OidcError::ProviderError)?;
    if doc.issuer != issuer {
        return Err(OidcError::IssuerMismatch);
    }
    // Validate every endpoint URL from discovery before using it.
    validate_endpoint_url(&doc.authorization_endpoint, allow_loopback)?;
    validate_endpoint_url(&doc.token_endpoint, allow_loopback)?;
    validate_endpoint_url(&doc.jwks_uri, allow_loopback)?;
    if let Some(ref end_session) = doc.end_session_endpoint {
        validate_endpoint_url(end_session, allow_loopback)?;
    }
    Ok(doc)
}

/// Builds the provider authorization redirect URL.
#[allow(clippy::too_many_arguments)]
pub fn build_authorize_url(
    authorization_endpoint: &str,
    client_id: &str,
    redirect_uri: &str,
    state: &str,
    nonce: &str,
    code_challenge: &str,
    login_hint: Option<&str>,
) -> Result<String, OidcError> {
    let mut url = reqwest::Url::parse(authorization_endpoint).map_err(|_| OidcError::InvalidUrl)?;
    {
        let mut q = url.query_pairs_mut();
        q.append_pair("response_type", "code");
        q.append_pair("client_id", client_id);
        q.append_pair("redirect_uri", redirect_uri);
        q.append_pair("scope", "openid email profile");
        q.append_pair("state", state);
        q.append_pair("nonce", nonce);
        q.append_pair("code_challenge", code_challenge);
        q.append_pair("code_challenge_method", "S256");
        if let Some(hint) = login_hint {
            q.append_pair("login_hint", hint);
        }
    }
    Ok(url.into())
}

#[derive(Deserialize)]
struct TokenResponse {
    id_token: Option<String>,
}

/// Exchanges an authorization code at `token_endpoint` using PKCE and client
/// credentials. Returns only the raw `id_token` string (never logged).
#[allow(clippy::too_many_arguments)]
pub async fn exchange_code(
    token_endpoint: &str,
    auth_method: ClientAuthMethod,
    client_id: &str,
    client_secret: &str,
    code: &str,
    redirect_uri: &str,
    code_verifier: &str,
) -> Result<String, OidcError> {
    let (shape, addr) = resolve_checked_url(token_endpoint).await?;
    let client = pinned_client(&shape, addr)?;

    let mut form: Vec<(&str, &str)> = vec![
        ("grant_type", "authorization_code"),
        ("code", code),
        ("redirect_uri", redirect_uri),
        ("code_verifier", code_verifier),
    ];
    let mut req = client
        .post(token_endpoint)
        .header(reqwest::header::ACCEPT, "application/json");

    match auth_method {
        ClientAuthMethod::Basic => {
            // RFC 6749 §2.3.1: application/x-www-form-urlencoded encode id and secret before Basic.
            let enc_id = form_urlencode(client_id);
            let enc_sec = form_urlencode(client_secret);
            let basic = STANDARD.encode(format!("{enc_id}:{enc_sec}"));
            req = req.header(reqwest::header::AUTHORIZATION, format!("Basic {basic}"));
        }
        ClientAuthMethod::Post => {
            form.push(("client_id", client_id));
            form.push(("client_secret", client_secret));
        }
    }

    let resp = req
        .form(&form)
        .send()
        .await
        .map_err(|_| OidcError::ProviderError)?;
    let body = read_bounded(resp).await?;
    let parsed: TokenResponse =
        serde_json::from_slice(&body).map_err(|_| OidcError::ProviderError)?;
    parsed.id_token.ok_or(OidcError::TokenInvalid)
}

fn form_urlencode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'*' => {
                out.push(b as char);
            }
            b' ' => out.push('+'),
            _ => {
                use std::fmt::Write as _;
                let _ = write!(out, "%{b:02X}");
            }
        }
    }
    out
}

// ── JWKS fetching & bounded caching ─────────────────────────────────────────

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Jwk {
    pub kty: String,
    #[serde(default)]
    pub kid: Option<String>,
    #[serde(default, rename = "use")]
    pub key_use: Option<String>,
    #[serde(default)]
    pub alg: Option<String>,
    // RSA fields
    #[serde(default)]
    pub n: Option<String>,
    #[serde(default)]
    pub e: Option<String>,
    // EC fields
    #[serde(default)]
    pub crv: Option<String>,
    #[serde(default)]
    pub x: Option<String>,
    #[serde(default)]
    pub y: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct JwkSet {
    pub keys: Vec<Jwk>,
}

struct CachedJwks {
    keys: JwkSet,
    fetched_at: DateTime<Utc>,
    last_forced_refetch_at: Option<DateTime<Utc>>,
}

#[derive(Clone, Default)]
pub struct JwksCache {
    inner: Arc<Mutex<HashMap<String, CachedJwks>>>,
}

impl JwksCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns cached keys if fresh, otherwise fetches from `jwks_uri`.
    pub async fn get(&self, jwks_uri: &str, now: DateTime<Utc>) -> Result<JwkSet, OidcError> {
        {
            let guard = self.inner.lock().unwrap();
            if let Some(entry) = guard.get(jwks_uri)
                && (now - entry.fetched_at).num_seconds() < JWKS_TTL_SECS
            {
                return Ok(entry.keys.clone());
            }
        }
        let fetched = fetch_jwks(jwks_uri).await?;
        let mut guard = self.inner.lock().unwrap();
        if guard.len() >= JWKS_MAX_ENTRIES && !guard.contains_key(jwks_uri) {
            guard.clear();
        }
        guard.insert(
            jwks_uri.to_owned(),
            CachedJwks {
                keys: fetched.clone(),
                fetched_at: now,
                last_forced_refetch_at: None,
            },
        );
        Ok(fetched)
    }

    /// Refetches `jwks_uri` at most once per cooldown window on an unknown `kid`.
    /// Returns `Ok(None)` when rate-limited (no outbound call made).
    pub async fn refetch_if_allowed(
        &self,
        jwks_uri: &str,
        now: DateTime<Utc>,
    ) -> Result<Option<JwkSet>, OidcError> {
        {
            let guard = self.inner.lock().unwrap();
            if let Some(entry) = guard.get(jwks_uri)
                && let Some(last) = entry.last_forced_refetch_at
                && (now - last).num_seconds() < JWKS_REFETCH_COOLDOWN_SECS
            {
                return Ok(None);
            }
        }
        let fetched = fetch_jwks(jwks_uri).await?;
        let mut guard = self.inner.lock().unwrap();
        if guard.len() >= JWKS_MAX_ENTRIES && !guard.contains_key(jwks_uri) {
            guard.clear();
        }
        guard.insert(
            jwks_uri.to_owned(),
            CachedJwks {
                keys: fetched.clone(),
                fetched_at: now,
                last_forced_refetch_at: Some(now),
            },
        );
        Ok(Some(fetched))
    }
}

async fn fetch_jwks(jwks_uri: &str) -> Result<JwkSet, OidcError> {
    let (shape, addr) = resolve_checked_url(jwks_uri).await?;
    let client = pinned_client(&shape, addr)?;
    let resp = client
        .get(jwks_uri)
        .header(reqwest::header::ACCEPT, "application/json")
        .send()
        .await
        .map_err(|_| OidcError::ProviderError)?;
    let body = read_bounded(resp).await?;
    serde_json::from_slice(&body).map_err(|_| OidcError::ProviderError)
}

// ── ID token verification ───────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedClaims {
    pub sub: String,
    pub email: String,
}

/// Verified ID token claims for shared OIDC sign-in (strictly requires
/// `email_verified: true` and extracts optional `name`, `sid`, and `apps`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SuiteVerifiedClaims {
    pub sub: String,
    pub email: String,
    pub name: Option<String>,
    pub sid: Option<String>,
    pub apps: Option<Vec<String>>,
}

/// Verified claims from an OIDC Back-Channel Logout 1.0 `logout_token`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogoutTokenClaims {
    pub jti: String,
    pub sub: Option<String>,
    pub sid: Option<String>,
    pub exp: i64,
}

#[derive(Deserialize)]
struct JwtHeader {
    alg: String,
    #[serde(default)]
    kid: Option<String>,
    #[serde(default)]
    typ: Option<String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum AudClaim {
    One(String),
    Many(Vec<String>),
}

#[derive(Deserialize)]
#[serde(untagged)]
enum EmailVerifiedClaim {
    Bool(bool),
    String(String),
}

#[derive(Deserialize)]
struct JwtPayload {
    iss: Option<String>,
    sub: Option<String>,
    aud: Option<AudClaim>,
    azp: Option<String>,
    exp: Option<i64>,
    iat: Option<i64>,
    nonce: Option<String>,
    email: Option<String>,
    email_verified: Option<EmailVerifiedClaim>,
}

/// Verifies an ID token against `jwks_uri` (using `cache` with at most one
/// rate-limited refetch on an unknown `kid`) and checks all OIDC claims.
#[allow(clippy::too_many_arguments)]
pub async fn verify_id_token_with_cache(
    id_token: &str,
    jwks_uri: &str,
    cache: &JwksCache,
    expected_issuer: &str,
    expected_client_id: &str,
    expected_nonce: &str,
    clock: &Clock,
) -> Result<VerifiedClaims, OidcError> {
    let now = clock();
    let header = parse_header(id_token)?;
    let keys = cache.get(jwks_uri, now).await?;
    if select_key(&keys, &header).is_some() {
        return verify_id_token_against_jwks(
            id_token,
            &keys,
            expected_issuer,
            expected_client_id,
            expected_nonce,
            now.timestamp(),
        );
    }
    // Unknown kid: refetch at most once (rate-limited).
    if let Some(fresh) = cache.refetch_if_allowed(jwks_uri, now).await? {
        return verify_id_token_against_jwks(
            id_token,
            &fresh,
            expected_issuer,
            expected_client_id,
            expected_nonce,
            now.timestamp(),
        );
    }
    Err(OidcError::TokenInvalid)
}

fn parse_header(id_token: &str) -> Result<JwtHeader, OidcError> {
    let parts: Vec<&str> = id_token.split('.').collect();
    if parts.len() != 3 {
        return Err(OidcError::TokenInvalid);
    }
    let header_bytes = URL_SAFE_NO_PAD
        .decode(parts[0])
        .map_err(|_| OidcError::TokenInvalid)?;
    let header: JwtHeader =
        serde_json::from_slice(&header_bytes).map_err(|_| OidcError::TokenInvalid)?;
    if !matches!(header.alg.as_str(), "RS256" | "ES256") {
        return Err(OidcError::TokenInvalid);
    }
    Ok(header)
}

fn key_matches_alg(k: &Jwk, alg: &str) -> bool {
    if let Some(u) = &k.key_use
        && u != "sig"
    {
        return false;
    }
    if let Some(kalg) = &k.alg
        && kalg != alg
    {
        return false;
    }
    match alg {
        "RS256" => k.kty == "RSA" && k.n.is_some() && k.e.is_some(),
        "ES256" => {
            k.kty == "EC" && k.crv.as_deref() == Some("P-256") && k.x.is_some() && k.y.is_some()
        }
        _ => false,
    }
}

fn select_key<'a>(jwks: &'a JwkSet, header: &JwtHeader) -> Option<&'a Jwk> {
    if let Some(kid) = &header.kid {
        jwks.keys
            .iter()
            .find(|k| k.kid.as_deref() == Some(kid.as_str()) && key_matches_alg(k, &header.alg))
    } else {
        let mut matching = jwks.keys.iter().filter(|k| key_matches_alg(k, &header.alg));
        let first = matching.next()?;
        if matching.next().is_some() {
            return None;
        }
        Some(first)
    }
}

fn verify_signature(
    jwk: &Jwk,
    alg: &str,
    signing_input: &[u8],
    sig: &[u8],
) -> Result<(), OidcError> {
    match alg {
        "RS256" => {
            let n = URL_SAFE_NO_PAD
                .decode(jwk.n.as_deref().ok_or(OidcError::TokenInvalid)?)
                .map_err(|_| OidcError::TokenInvalid)?;
            let e = URL_SAFE_NO_PAD
                .decode(jwk.e.as_deref().ok_or(OidcError::TokenInvalid)?)
                .map_err(|_| OidcError::TokenInvalid)?;
            signature::RsaPublicKeyComponents { n: &n, e: &e }
                .verify(&signature::RSA_PKCS1_2048_8192_SHA256, signing_input, sig)
                .map_err(|_| OidcError::TokenInvalid)
        }
        "ES256" => {
            let x = URL_SAFE_NO_PAD
                .decode(jwk.x.as_deref().ok_or(OidcError::TokenInvalid)?)
                .map_err(|_| OidcError::TokenInvalid)?;
            let y = URL_SAFE_NO_PAD
                .decode(jwk.y.as_deref().ok_or(OidcError::TokenInvalid)?)
                .map_err(|_| OidcError::TokenInvalid)?;
            if x.len() > 32 || y.len() > 32 || sig.len() != 64 {
                return Err(OidcError::TokenInvalid);
            }
            let mut point = [0u8; 65];
            point[0] = 0x04;
            point[1 + (32 - x.len())..33].copy_from_slice(&x);
            point[33 + (32 - y.len())..65].copy_from_slice(&y);
            signature::UnparsedPublicKey::new(&signature::ECDSA_P256_SHA256_FIXED, &point)
                .verify(signing_input, sig)
                .map_err(|_| OidcError::TokenInvalid)
        }
        _ => Err(OidcError::TokenInvalid),
    }
}

/// Pure ID token verification against an explicit `JwkSet` and Unix timestamp.
pub fn verify_id_token_against_jwks(
    id_token: &str,
    jwks: &JwkSet,
    expected_issuer: &str,
    expected_client_id: &str,
    expected_nonce: &str,
    now_unix: i64,
) -> Result<VerifiedClaims, OidcError> {
    let parts: Vec<&str> = id_token.split('.').collect();
    if parts.len() != 3 {
        return Err(OidcError::TokenInvalid);
    }
    let header = parse_header(id_token)?;
    let jwk = select_key(jwks, &header).ok_or(OidcError::TokenInvalid)?;
    let sig = URL_SAFE_NO_PAD
        .decode(parts[2])
        .map_err(|_| OidcError::TokenInvalid)?;
    let signing_input = format!("{}.{}", parts[0], parts[1]);
    verify_signature(jwk, &header.alg, signing_input.as_bytes(), &sig)?;

    let payload_bytes = URL_SAFE_NO_PAD
        .decode(parts[1])
        .map_err(|_| OidcError::TokenInvalid)?;
    let claims: JwtPayload =
        serde_json::from_slice(&payload_bytes).map_err(|_| OidcError::TokenInvalid)?;

    // 1. Issuer must match byte-for-byte.
    if claims.iss.as_deref() != Some(expected_issuer) {
        return Err(OidcError::TokenInvalid);
    }

    // 2. Audience must contain client_id; azp must equal client_id when present
    //    (and is required when aud has multiple entries).
    let (aud_matches, aud_multiple) = match &claims.aud {
        Some(AudClaim::One(a)) => (a == expected_client_id, false),
        Some(AudClaim::Many(list)) => {
            (list.iter().any(|a| a == expected_client_id), list.len() > 1)
        }
        None => (false, false),
    };
    if !aud_matches {
        return Err(OidcError::TokenInvalid);
    }
    match claims.azp.as_deref() {
        Some(azp) if azp != expected_client_id => return Err(OidcError::TokenInvalid),
        None if aud_multiple => return Err(OidcError::TokenInvalid),
        _ => {}
    }

    // 3. Time bounds with 60s leeway on Payvy's clock.
    let exp = claims.exp.ok_or(OidcError::TokenInvalid)?;
    let iat = claims.iat.ok_or(OidcError::TokenInvalid)?;
    if exp <= now_unix - CLOCK_LEEWAY_SECS {
        return Err(OidcError::TokenInvalid);
    }
    if iat > now_unix + CLOCK_LEEWAY_SECS {
        return Err(OidcError::TokenInvalid);
    }

    // 4. Nonce must match the attempt's nonce.
    let nonce = claims.nonce.as_deref().ok_or(OidcError::TokenInvalid)?;
    if !secret_eq(nonce, expected_nonce) {
        return Err(OidcError::TokenInvalid);
    }

    // 5. Subject and email required; email_verified: false is refused (absent accepted).
    let sub = claims.sub.unwrap_or_default();
    if sub.is_empty() || sub.len() > 255 {
        return Err(OidcError::TokenInvalid);
    }
    let email = claims
        .email
        .as_deref()
        .map(|e| e.trim().to_ascii_lowercase())
        .unwrap_or_default();
    if email.is_empty() || !email.contains('@') || email.len() > 320 {
        return Err(OidcError::TokenInvalid);
    }
    match claims.email_verified {
        Some(EmailVerifiedClaim::Bool(false)) => return Err(OidcError::TokenInvalid),
        Some(EmailVerifiedClaim::String(s)) if !s.eq_ignore_ascii_case("true") => {
            return Err(OidcError::TokenInvalid);
        }
        _ => {}
    }

    Ok(VerifiedClaims { sub, email })
}

const BACKCHANNEL_LOGOUT_EVENT: &str = "http://schemas.openid.net/event/backchannel-logout";

/// Verifies a shared sign-in ID token against `jwks_uri` (with rate-limited
/// unknown-`kid` refetch). Strictly requires `email_verified === true`.
#[allow(clippy::too_many_arguments)]
pub async fn verify_suite_id_token_with_cache(
    id_token: &str,
    jwks_uri: &str,
    cache: &JwksCache,
    expected_issuer: &str,
    expected_client_id: &str,
    expected_nonce: &str,
    apps_claim: &str,
    clock: &Clock,
) -> Result<SuiteVerifiedClaims, OidcError> {
    let now = clock();
    let header = parse_header(id_token)?;
    let keys = cache.get(jwks_uri, now).await?;
    if select_key(&keys, &header).is_some() {
        return verify_suite_id_token_against_jwks(
            id_token,
            &keys,
            expected_issuer,
            expected_client_id,
            expected_nonce,
            apps_claim,
            now.timestamp(),
        );
    }
    if let Some(fresh) = cache.refetch_if_allowed(jwks_uri, now).await? {
        return verify_suite_id_token_against_jwks(
            id_token,
            &fresh,
            expected_issuer,
            expected_client_id,
            expected_nonce,
            apps_claim,
            now.timestamp(),
        );
    }
    Err(OidcError::TokenInvalid)
}

/// Pure shared sign-in ID token verification against an explicit `JwkSet`.
/// Unlike per-company SSO, `email_verified` MUST be boolean `true`.
pub fn verify_suite_id_token_against_jwks(
    id_token: &str,
    jwks: &JwkSet,
    expected_issuer: &str,
    expected_client_id: &str,
    expected_nonce: &str,
    apps_claim: &str,
    now_unix: i64,
) -> Result<SuiteVerifiedClaims, OidcError> {
    let parts: Vec<&str> = id_token.split('.').collect();
    if parts.len() != 3 {
        return Err(OidcError::TokenInvalid);
    }
    let header = parse_header(id_token)?;
    let jwk = select_key(jwks, &header).ok_or(OidcError::TokenInvalid)?;
    let sig = URL_SAFE_NO_PAD
        .decode(parts[2])
        .map_err(|_| OidcError::TokenInvalid)?;
    let signing_input = format!("{}.{}", parts[0], parts[1]);
    verify_signature(jwk, &header.alg, signing_input.as_bytes(), &sig)?;

    let payload_bytes = URL_SAFE_NO_PAD
        .decode(parts[1])
        .map_err(|_| OidcError::TokenInvalid)?;
    let raw: serde_json::Map<String, serde_json::Value> =
        serde_json::from_slice(&payload_bytes).map_err(|_| OidcError::TokenInvalid)?;

    // 1. Exact issuer match.
    if raw.get("iss").and_then(|v| v.as_str()) != Some(expected_issuer) {
        return Err(OidcError::TokenInvalid);
    }

    // 2. Audience & azp.
    let (aud_matches, aud_multiple) = match raw.get("aud") {
        Some(serde_json::Value::String(a)) => (a == expected_client_id, false),
        Some(serde_json::Value::Array(list)) => (
            list.iter().any(|a| a.as_str() == Some(expected_client_id)),
            list.len() > 1,
        ),
        _ => (false, false),
    };
    if !aud_matches {
        return Err(OidcError::TokenInvalid);
    }
    match raw.get("azp").and_then(|v| v.as_str()) {
        Some(azp) if azp != expected_client_id => return Err(OidcError::TokenInvalid),
        None if aud_multiple => return Err(OidcError::TokenInvalid),
        _ => {}
    }

    // 3. Time bounds.
    let exp = raw
        .get("exp")
        .and_then(|v| v.as_i64())
        .ok_or(OidcError::TokenInvalid)?;
    let iat = raw
        .get("iat")
        .and_then(|v| v.as_i64())
        .ok_or(OidcError::TokenInvalid)?;
    if exp <= now_unix - CLOCK_LEEWAY_SECS || iat > now_unix + CLOCK_LEEWAY_SECS {
        return Err(OidcError::TokenInvalid);
    }

    // 4. Nonce.
    let nonce = raw
        .get("nonce")
        .and_then(|v| v.as_str())
        .ok_or(OidcError::TokenInvalid)?;
    if !secret_eq(nonce, expected_nonce) {
        return Err(OidcError::TokenInvalid);
    }

    // 5. Subject, email, and strict `email_verified === true`.
    let sub = raw
        .get("sub")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_owned();
    if sub.is_empty() || sub.len() > 255 {
        return Err(OidcError::TokenInvalid);
    }
    if raw.get("email_verified") != Some(&serde_json::Value::Bool(true)) {
        return Err(OidcError::TokenInvalid);
    }
    let email = raw
        .get("email")
        .and_then(|v| v.as_str())
        .map(|e| e.trim().to_ascii_lowercase())
        .unwrap_or_default();
    if email.is_empty() || !email.contains('@') || email.len() > 320 {
        return Err(OidcError::TokenInvalid);
    }

    let name = raw
        .get("name")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.chars().count() <= 200 && !s.chars().any(char::is_control))
        .map(str::to_owned);
    let sid = raw
        .get("sid")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.len() <= 255)
        .map(str::to_owned);

    let apps = match raw.get(apps_claim) {
        None | Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::Array(arr)) => {
            let mut out = Vec::with_capacity(arr.len());
            for item in arr {
                let s = item.as_str().ok_or(OidcError::TokenInvalid)?;
                out.push(s.to_owned());
            }
            Some(out)
        }
        Some(_) => return Err(OidcError::TokenInvalid),
    };

    Ok(SuiteVerifiedClaims {
        sub,
        email,
        name,
        sid,
        apps,
    })
}

/// Verifies an OIDC Back-Channel Logout 1.0 `logout_token` against `jwks_uri`.
pub async fn verify_logout_token_with_cache(
    logout_token: &str,
    jwks_uri: &str,
    cache: &JwksCache,
    expected_issuer: &str,
    expected_client_id: &str,
    clock: &Clock,
) -> Result<LogoutTokenClaims, OidcError> {
    let now = clock();
    let header = parse_header(logout_token)?;
    let keys = cache.get(jwks_uri, now).await?;
    if select_key(&keys, &header).is_some() {
        return verify_logout_token_against_jwks(
            logout_token,
            &keys,
            expected_issuer,
            expected_client_id,
            now.timestamp(),
        );
    }
    if let Some(fresh) = cache.refetch_if_allowed(jwks_uri, now).await? {
        return verify_logout_token_against_jwks(
            logout_token,
            &fresh,
            expected_issuer,
            expected_client_id,
            now.timestamp(),
        );
    }
    Err(OidcError::TokenInvalid)
}

/// Pure OIDC Back-Channel Logout 1.0 `logout_token` verification.
pub fn verify_logout_token_against_jwks(
    logout_token: &str,
    jwks: &JwkSet,
    expected_issuer: &str,
    expected_client_id: &str,
    now_unix: i64,
) -> Result<LogoutTokenClaims, OidcError> {
    let parts: Vec<&str> = logout_token.split('.').collect();
    if parts.len() != 3 {
        return Err(OidcError::TokenInvalid);
    }
    let header = parse_header(logout_token)?;
    if !header
        .typ
        .as_deref()
        .is_some_and(|t| t.eq_ignore_ascii_case("logout+jwt"))
    {
        return Err(OidcError::TokenInvalid);
    }
    let jwk = select_key(jwks, &header).ok_or(OidcError::TokenInvalid)?;
    let sig = URL_SAFE_NO_PAD
        .decode(parts[2])
        .map_err(|_| OidcError::TokenInvalid)?;
    let signing_input = format!("{}.{}", parts[0], parts[1]);
    verify_signature(jwk, &header.alg, signing_input.as_bytes(), &sig)?;

    let payload_bytes = URL_SAFE_NO_PAD
        .decode(parts[1])
        .map_err(|_| OidcError::TokenInvalid)?;
    let raw: serde_json::Map<String, serde_json::Value> =
        serde_json::from_slice(&payload_bytes).map_err(|_| OidcError::TokenInvalid)?;

    // 1. Issuer.
    if raw.get("iss").and_then(|v| v.as_str()) != Some(expected_issuer) {
        return Err(OidcError::TokenInvalid);
    }

    // 2. Audience must contain client_id.
    let aud_matches = match raw.get("aud") {
        Some(serde_json::Value::String(a)) => a == expected_client_id,
        Some(serde_json::Value::Array(list)) => {
            list.iter().any(|a| a.as_str() == Some(expected_client_id))
        }
        _ => false,
    };
    if !aud_matches {
        return Err(OidcError::TokenInvalid);
    }

    // 3. Time bounds.
    let exp = raw
        .get("exp")
        .and_then(|v| v.as_i64())
        .ok_or(OidcError::TokenInvalid)?;
    let iat = raw
        .get("iat")
        .and_then(|v| v.as_i64())
        .ok_or(OidcError::TokenInvalid)?;
    if exp <= now_unix - CLOCK_LEEWAY_SECS || iat > now_unix + CLOCK_LEEWAY_SECS {
        return Err(OidcError::TokenInvalid);
    }

    // 4. `nonce` MUST NOT be present.
    if raw.contains_key("nonce") {
        return Err(OidcError::TokenInvalid);
    }

    // 5. `events` MUST be an object containing the backchannel-logout URI.
    let has_event = raw
        .get("events")
        .and_then(|v| v.as_object())
        .is_some_and(|obj| obj.contains_key(BACKCHANNEL_LOGOUT_EVENT));
    if !has_event {
        return Err(OidcError::TokenInvalid);
    }

    // 6. `jti` required for replay cache.
    let jti = raw
        .get("jti")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.len() <= 255)
        .ok_or(OidcError::TokenInvalid)?
        .to_owned();

    // 7. At least one of `sub` or `sid` required.
    let sub = raw
        .get("sub")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.len() <= 255)
        .map(str::to_owned);
    let sid = raw
        .get("sid")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.len() <= 255)
        .map(str::to_owned);
    if sub.is_none() && sid.is_none() {
        return Err(OidcError::TokenInvalid);
    }

    Ok(LogoutTokenClaims { jti, sub, sid, exp })
}

#[cfg(test)]
mod tests {
    use super::*;
    use ring::rand::SystemRandom;
    use ring::signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, KeyPair};
    use serde_json::json;

    fn make_es256_key_and_jwk(kid: &str) -> (EcdsaKeyPair, Jwk) {
        let rng = SystemRandom::new();
        let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng).unwrap();
        let kp = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, pkcs8.as_ref(), &rng)
            .unwrap();
        let pub_bytes = kp.public_key().as_ref();
        assert_eq!(pub_bytes.len(), 65);
        assert_eq!(pub_bytes[0], 0x04);
        let jwk = Jwk {
            kty: "EC".into(),
            kid: Some(kid.into()),
            key_use: Some("sig".into()),
            alg: Some("ES256".into()),
            n: None,
            e: None,
            crv: Some("P-256".into()),
            x: Some(URL_SAFE_NO_PAD.encode(&pub_bytes[1..33])),
            y: Some(URL_SAFE_NO_PAD.encode(&pub_bytes[33..65])),
        };
        (kp, jwk)
    }

    fn sign_es256(
        kp: &EcdsaKeyPair,
        header: &serde_json::Value,
        payload: &serde_json::Value,
    ) -> String {
        let h = URL_SAFE_NO_PAD.encode(serde_json::to_vec(header).unwrap());
        let p = URL_SAFE_NO_PAD.encode(serde_json::to_vec(payload).unwrap());
        let msg = format!("{h}.{p}");
        let rng = SystemRandom::new();
        let sig = kp.sign(&rng, msg.as_bytes()).unwrap();
        format!("{msg}.{}", URL_SAFE_NO_PAD.encode(sig.as_ref()))
    }

    #[test]
    fn url_and_ip_address_rules_refuse_http_private_and_mapped_loopback() {
        assert!(validate_endpoint_url("https://idp.example.com", false).is_ok());
        assert!(validate_endpoint_url("http://idp.example.com", false).is_err());
        assert!(validate_endpoint_url("http://idp.example.com", true).is_err());
        assert!(validate_endpoint_url("http://127.0.0.1:9000", true).is_ok());
        assert!(validate_endpoint_url("http://127.0.0.1:9000", false).is_err());
        assert!(validate_endpoint_url("https://10.0.0.1", true).is_err());
        assert!(validate_endpoint_url("https://169.254.169.254", true).is_err());

        for bad in [
            "10.0.0.5",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.169.254",
            "::ffff:10.0.0.1",
            "::ffff:127.0.0.1",
            "127.0.0.1",
            "::1",
            "64:ff9b::7f00:1",
        ] {
            let ip: IpAddr = bad.parse().unwrap();
            assert_eq!(
                check_resolved_ips(&[ip], false),
                Err(OidcError::RefusedAddress),
                "expected refusal for {bad}"
            );
        }
        assert!(check_resolved_ips(&["93.184.216.34".parse().unwrap()], false).is_ok());
    }

    #[test]
    fn sanitize_return_to_blocks_open_redirects() {
        for bad in [
            "https://evil.com",
            "//evil.com/bills",
            "/\\evil.com",
            "javascript:alert(1)",
            "/sign-in",
            "/sign-in?x=1",
            "/auth/sso/callback",
            "/bills\r\nSet-Cookie: a=b",
        ] {
            assert_eq!(sanitize_return_to(Some(bad)), "/", "bad={bad:?}");
        }
        assert_eq!(sanitize_return_to(Some("/bills/123")), "/bills/123");
        assert_eq!(
            sanitize_return_to(Some("/settings/sso?tested=1")),
            "/settings/sso?tested=1"
        );
        assert_eq!(sanitize_return_to(None), "/");
    }

    #[test]
    fn domain_validation_rules() {
        assert_eq!(validate_domain("Acme.COM ").unwrap(), "acme.com");
        assert_eq!(validate_domain("sub.acme-co.io").unwrap(), "sub.acme-co.io");
        for bad in [
            "localhost",
            "127.0.0.1",
            ".acme.com",
            "acme.com.",
            "-bad.com",
            "a@b.com",
            "bad..com",
        ] {
            assert!(
                validate_domain(bad).is_err(),
                "expected invalid domain: {bad}"
            );
        }
    }

    #[test]
    fn id_token_verification_enforces_every_claim_and_algorithm() {
        let (kp, jwk) = make_es256_key_and_jwk("k1");
        let jwks = JwkSet { keys: vec![jwk] };
        let now = 1_800_000_000i64;
        let base_header = json!({ "alg": "ES256", "kid": "k1" });
        let base_payload = json!({
            "iss": "https://idp.example.com",
            "sub": "user-123",
            "aud": "client-1",
            "exp": now + 300,
            "iat": now - 10,
            "nonce": "nonce-abc",
            "email": "Alice@Acme.com",
            "email_verified": true,
        });

        let ok_tok = sign_es256(&kp, &base_header, &base_payload);
        let verified = verify_id_token_against_jwks(
            &ok_tok,
            &jwks,
            "https://idp.example.com",
            "client-1",
            "nonce-abc",
            now,
        )
        .unwrap();
        assert_eq!(verified.sub, "user-123");
        assert_eq!(verified.email, "alice@acme.com");

        // Absent email_verified is accepted.
        let mut no_ev = base_payload.clone();
        no_ev.as_object_mut().unwrap().remove("email_verified");
        let tok_no_ev = sign_es256(&kp, &base_header, &no_ev);
        assert!(
            verify_id_token_against_jwks(
                &tok_no_ev,
                &jwks,
                "https://idp.example.com",
                "client-1",
                "nonce-abc",
                now,
            )
            .is_ok()
        );

        // email_verified: false is refused.
        let mut bad_ev = base_payload.clone();
        bad_ev["email_verified"] = json!(false);
        assert!(
            verify_id_token_against_jwks(
                &sign_es256(&kp, &base_header, &bad_ev),
                &jwks,
                "https://idp.example.com",
                "client-1",
                "nonce-abc",
                now,
            )
            .is_err()
        );

        // alg: none refused.
        let none_tok = format!(
            "{}.{}.",
            URL_SAFE_NO_PAD.encode(serde_json::to_vec(&json!({ "alg": "none" })).unwrap()),
            URL_SAFE_NO_PAD.encode(serde_json::to_vec(&base_payload).unwrap()),
        );
        assert!(
            verify_id_token_against_jwks(
                &none_tok,
                &jwks,
                "https://idp.example.com",
                "client-1",
                "nonce-abc",
                now,
            )
            .is_err()
        );

        // Wrong iss, aud, azp, nonce, expired, future iat all refused.
        for mutate in [
            Box::new(|p: &mut serde_json::Value| p["iss"] = json!("https://other.example.com"))
                as Box<dyn Fn(&mut serde_json::Value)>,
            Box::new(|p| p["aud"] = json!("other-client")),
            Box::new(|p| p["azp"] = json!("other-client")),
            Box::new(|p| p["nonce"] = json!("wrong-nonce")),
            Box::new(move |p| p["exp"] = json!(now - 61)),
            Box::new(move |p| p["iat"] = json!(now + 61)),
            Box::new(|p| {
                p.as_object_mut().unwrap().remove("email");
            }),
        ] {
            let mut p = base_payload.clone();
            mutate(&mut p);
            assert!(
                verify_id_token_against_jwks(
                    &sign_es256(&kp, &base_header, &p),
                    &jwks,
                    "https://idp.example.com",
                    "client-1",
                    "nonce-abc",
                    now,
                )
                .is_err()
            );
        }
    }

    #[test]
    fn suite_id_token_requires_verified_email_strictly_and_reads_sid_and_apps() {
        let (kp, jwk) = make_es256_key_and_jwk("k-suite");
        let jwks = JwkSet { keys: vec![jwk] };
        let now = 1_750_000_000i64;
        let hdr = json!({ "alg": "ES256", "kid": "k-suite", "typ": "JWT" });
        let ok_payload = json!({
            "iss": "https://id.aurora.example",
            "sub": "sub-123",
            "aud": "payvy-suite-client",
            "exp": now + 300,
            "iat": now,
            "nonce": "nonce-xyz",
            "email": "Alice@Aurora.Example",
            "email_verified": true,
            "name": "Alice North",
            "sid": "sid-999",
            "apps": ["mail", "payvy"],
        });
        let verified = verify_suite_id_token_against_jwks(
            &sign_es256(&kp, &hdr, &ok_payload),
            &jwks,
            "https://id.aurora.example",
            "payvy-suite-client",
            "nonce-xyz",
            "apps",
            now,
        )
        .unwrap();
        assert_eq!(verified.sub, "sub-123");
        assert_eq!(verified.email, "alice@aurora.example");
        assert_eq!(verified.name.as_deref(), Some("Alice North"));
        assert_eq!(verified.sid.as_deref(), Some("sid-999"));
        assert_eq!(
            verified.apps,
            Some(vec!["mail".to_owned(), "payvy".to_owned()])
        );

        // Unverified (false, absent, or string "true") must all be refused.
        for bad in [json!(false), json!("true"), json!(null)] {
            let mut p = ok_payload.clone();
            p["email_verified"] = bad;
            assert!(
                verify_suite_id_token_against_jwks(
                    &sign_es256(&kp, &hdr, &p),
                    &jwks,
                    "https://id.aurora.example",
                    "payvy-suite-client",
                    "nonce-xyz",
                    "apps",
                    now,
                )
                .is_err()
            );
        }
        let mut missing = ok_payload.clone();
        missing.as_object_mut().unwrap().remove("email_verified");
        assert!(
            verify_suite_id_token_against_jwks(
                &sign_es256(&kp, &hdr, &missing),
                &jwks,
                "https://id.aurora.example",
                "payvy-suite-client",
                "nonce-xyz",
                "apps",
                now,
            )
            .is_err()
        );
    }

    #[test]
    fn backchannel_logout_token_checks_typ_events_no_nonce_and_jti() {
        let (kp, jwk) = make_es256_key_and_jwk("k-bcl");
        let jwks = JwkSet { keys: vec![jwk] };
        let now = 1_750_000_000i64;
        let hdr = json!({ "alg": "ES256", "kid": "k-bcl", "typ": "logout+jwt" });
        let ok_payload = json!({
            "iss": "https://id.aurora.example",
            "aud": "payvy-suite-client",
            "iat": now,
            "exp": now + 120,
            "jti": "jti-001",
            "sub": "sub-123",
            "events": {
                "http://schemas.openid.net/event/backchannel-logout": {}
            }
        });
        let verified = verify_logout_token_against_jwks(
            &sign_es256(&kp, &hdr, &ok_payload),
            &jwks,
            "https://id.aurora.example",
            "payvy-suite-client",
            now,
        )
        .unwrap();
        assert_eq!(verified.jti, "jti-001");
        assert_eq!(verified.sub.as_deref(), Some("sub-123"));
        assert_eq!(verified.sid, None);

        // Wrong typ refused.
        let wrong_typ = json!({ "alg": "ES256", "kid": "k-bcl", "typ": "JWT" });
        assert!(
            verify_logout_token_against_jwks(
                &sign_es256(&kp, &wrong_typ, &ok_payload),
                &jwks,
                "https://id.aurora.example",
                "payvy-suite-client",
                now,
            )
            .is_err()
        );

        // Nonce present, missing events, missing jti, missing both sub and sid -> all refused.
        for mutate in [
            Box::new(|p: &mut serde_json::Value| p["nonce"] = json!("nope"))
                as Box<dyn Fn(&mut serde_json::Value)>,
            Box::new(|p| p["events"] = json!({})),
            Box::new(|p| {
                p.as_object_mut().unwrap().remove("jti");
            }),
            Box::new(|p| {
                p.as_object_mut().unwrap().remove("sub");
            }),
        ] {
            let mut p = ok_payload.clone();
            mutate(&mut p);
            assert!(
                verify_logout_token_against_jwks(
                    &sign_es256(&kp, &hdr, &p),
                    &jwks,
                    "https://id.aurora.example",
                    "payvy-suite-client",
                    now,
                )
                .is_err()
            );
        }
    }
}
