//! Xero OAuth 2.0 client (PKCE S256 + multi-tenant discovery), catalog sync,
//! and posting adapter (#278).
//!
//! Credentials are installed as sensitive HTTP headers and neither `XeroOAuth`
//! nor `Xero` implements `Debug` or `Serialize`. Raw Xero error prose never
//! enters Payvy errors or history. Every mutating call sends a deterministic
//! `Idempotency-Key` UUID header. Because Xero restricts `Reference` to
//! `ACCREC`/`ACCRECCREDIT` on invoices and credit notes, Payvy embeds its
//! `[payvy:...]` marker in the first line's `Description` on `ACCPAY` bills and
//! `ACCPAYCREDIT` credit notes (and in `Reference` on `Payments`), and lookups
//! match both that marker and the natural key (`Contact` + invoice/credit
//! number + `Date` + `Currency` + `Total`) before creating or after any
//! unclear timeout/5xx answer.

use std::future::Future;
use std::pin::Pin;

use base64::Engine as _;
use chrono::{DateTime, NaiveDate};
use reqwest::{Client, Method, Url, header};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::oauth::{DiscoveredEntity, LedgerOAuthProvider, OAuthCall, OAuthError, OAuthTokens};
use crate::{
    BillBody, Capabilities, Catalog, CatalogAccount, CatalogPeriod, CatalogSegment, CatalogVendor,
    Code, CreditAdjustment, LEDGER_CALL_TIMEOUT, Ledger, LedgerError, PaymentBody, Posted,
    Provider, body_hash, cents_to_amount,
};

type Call<'a, T> = Pin<Box<dyn Future<Output = Result<T, LedgerError>> + Send + 'a>>;

const SCOPE: &str = "offline_access accounting.transactions accounting.contacts.read accounting.settings.read accounting.attachments";
const AUTHORIZE_URL: &str = "https://login.xero.com/identity/connect/authorize";
const TOKEN_URL: &str = "https://identity.xero.com/connect/token";
const REVOKE_URL: &str = "https://identity.xero.com/connect/revocation";
const CONNECTIONS_URL: &str = "https://api.xero.com/connections";
const API_BASE_URL: &str = "https://api.xero.com/api.xro/2.0/";

const MAX_TOKEN_BYTES: usize = 65_536;
const MAX_WRITE_BYTES: usize = 262_144;
const MAX_READ_BYTES: usize = 4 * 1024 * 1024;
const MAX_ATTACH_BYTES: usize = 10 * 1024 * 1024;
const DEFAULT_PAGE_SIZE: usize = 200;
const MAX_PAGES: usize = 500;
const MAX_DISCOVERED_TENANTS: usize = 50;
const XERO_REF_MAX: usize = 255;
const XERO_INVOICE_NUM_MAX: usize = 255;
const XERO_DESC_MAX: usize = 4000;

fn validate_tenant_id(tenant_id: &str) -> Result<String, &'static str> {
    let trimmed = tenant_id.trim();
    let parsed = Uuid::parse_str(trimmed).map_err(|_| "Xero tenant ID must be a valid UUID")?;
    Ok(parsed.hyphenated().to_string())
}

fn validate_redirect_uri(redirect_uri: &str) -> Result<(), OAuthError> {
    let url = Url::parse(redirect_uri)
        .map_err(|_| OAuthError::InvalidConfig("PAYVY_XERO_REDIRECT_URI is not a valid URL"))?;
    let is_https = url.scheme() == "https";
    let is_dev_loopback = cfg!(debug_assertions)
        && url.scheme() == "http"
        && matches!(url.host_str(), Some("127.0.0.1" | "localhost"));
    if (!is_https && !is_dev_loopback)
        || url.host_str().is_none()
        || url.username() != ""
        || url.password().is_some()
        || url.fragment().is_some()
    {
        return Err(OAuthError::InvalidConfig(
            "PAYVY_XERO_REDIRECT_URI must be an https URL (or loopback http in debug builds)",
        ));
    }
    Ok(())
}

fn validate_loopback_origin(origin: &str) -> Result<Url, OAuthError> {
    if !cfg!(debug_assertions) {
        return Err(OAuthError::InvalidConfig(
            "PAYVY_XERO_SANDBOX_URL is only allowed in debug builds",
        ));
    }
    let url = Url::parse(origin)
        .map_err(|_| OAuthError::InvalidConfig("PAYVY_XERO_SANDBOX_URL is not a valid URL"))?;
    if url.scheme() != "http"
        || url.host_str() != Some("127.0.0.1")
        || url.username() != ""
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || url.path() != "/"
    {
        return Err(OAuthError::InvalidConfig(
            "PAYVY_XERO_SANDBOX_URL must be an http://127.0.0.1:<port> origin",
        ));
    }
    Ok(url)
}

fn basic_auth_header(
    client_id: &str,
    client_secret: &str,
) -> Result<header::HeaderValue, OAuthError> {
    if client_id.trim().is_empty() || client_secret.trim().is_empty() {
        return Err(OAuthError::InvalidConfig(
            "PAYVY_XERO_CLIENT_ID and PAYVY_XERO_CLIENT_SECRET are required",
        ));
    }
    let encoded =
        base64::engine::general_purpose::STANDARD.encode(format!("{client_id}:{client_secret}"));
    let mut val = header::HeaderValue::from_str(&format!("Basic {encoded}"))
        .map_err(|_| OAuthError::InvalidConfig("Invalid Xero OAuth credentials"))?;
    val.set_sensitive(true);
    Ok(val)
}

fn http_client(headers: header::HeaderMap) -> Result<Client, OAuthError> {
    Client::builder()
        .default_headers(headers)
        .redirect(reqwest::redirect::Policy::none())
        .timeout(LEDGER_CALL_TIMEOUT)
        .build()
        .map_err(|_| OAuthError::InvalidConfig("Could not configure Xero HTTP client"))
}

async fn read_bounded(response: &mut reqwest::Response, cap: usize) -> Result<Vec<u8>, ()> {
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| ())? {
        if bytes.len() + chunk.len() > cap {
            return Err(());
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

fn retry_after_seconds(headers: &header::HeaderMap) -> Option<u64> {
    headers
        .get(header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
}

// ── Xero OAuth 2.0 client ───────────────────────────────────────────────────

/// Server-configured Xero OAuth 2.0 provider (PKCE S256 + multi-tenant).
/// Intentionally omits `Debug` and `Serialize` so `client_secret` cannot leak.
pub struct XeroOAuth {
    client_id: String,
    redirect_uri: String,
    authorize_endpoint: Url,
    token_endpoint: Url,
    revoke_endpoint: Url,
    connections_endpoint: Url,
    api_base: Url,
    oauth_client: Client,
    plain_client: Client,
    page_size: usize,
}

impl XeroOAuth {
    pub fn new(
        client_id: impl Into<String>,
        client_secret: impl AsRef<str>,
        redirect_uri: impl Into<String>,
    ) -> Result<Self, OAuthError> {
        let client_id = client_id.into().trim().to_owned();
        let redirect_uri = redirect_uri.into().trim().to_owned();
        validate_redirect_uri(&redirect_uri)?;
        let mut oauth_headers = header::HeaderMap::new();
        oauth_headers.insert(
            header::AUTHORIZATION,
            basic_auth_header(&client_id, client_secret.as_ref().trim())?,
        );
        oauth_headers.insert(
            header::ACCEPT,
            header::HeaderValue::from_static("application/json"),
        );
        let oauth_client = http_client(oauth_headers)?;
        let mut plain_headers = header::HeaderMap::new();
        plain_headers.insert(
            header::ACCEPT,
            header::HeaderValue::from_static("application/json"),
        );
        let plain_client = http_client(plain_headers)?;
        Ok(Self {
            client_id,
            redirect_uri,
            authorize_endpoint: Url::parse(AUTHORIZE_URL).expect("fixed Xero authorize URL"),
            token_endpoint: Url::parse(TOKEN_URL).expect("fixed Xero token URL"),
            revoke_endpoint: Url::parse(REVOKE_URL).expect("fixed Xero revoke URL"),
            connections_endpoint: Url::parse(CONNECTIONS_URL).expect("fixed Xero connections URL"),
            api_base: Url::parse(API_BASE_URL).expect("fixed Xero API base URL"),
            oauth_client,
            plain_client,
            page_size: DEFAULT_PAGE_SIZE,
        })
    }

    /// Loopback HTTP fake override for debug development and offline tests.
    /// Refused in release builds and for any non-`127.0.0.1` origin.
    pub fn sandbox_at(
        origin: &str,
        client_id: impl Into<String>,
        client_secret: impl AsRef<str>,
        redirect_uri: impl Into<String>,
    ) -> Result<Self, OAuthError> {
        let base = validate_loopback_origin(origin)?;
        let mut built = Self::new(client_id, client_secret, redirect_uri)?;
        built.authorize_endpoint = base
            .join("/identity/connect/authorize")
            .map_err(|_| OAuthError::InvalidConfig("Invalid sandbox authorize URL"))?;
        built.token_endpoint = base
            .join("/connect/token")
            .map_err(|_| OAuthError::InvalidConfig("Invalid sandbox token URL"))?;
        built.revoke_endpoint = base
            .join("/connect/revocation")
            .map_err(|_| OAuthError::InvalidConfig("Invalid sandbox revoke URL"))?;
        built.connections_endpoint = base
            .join("/connections")
            .map_err(|_| OAuthError::InvalidConfig("Invalid sandbox connections URL"))?;
        built.api_base = base
            .join("/api.xro/2.0/")
            .map_err(|_| OAuthError::InvalidConfig("Invalid sandbox API base URL"))?;
        Ok(built)
    }

    #[cfg(test)]
    fn with_page_size(mut self, page_size: usize) -> Self {
        self.page_size = page_size.max(1);
        self
    }

    async fn token_request(&self, form: &[(&str, &str)]) -> Result<OAuthTokens, OAuthError> {
        let mut response = self
            .oauth_client
            .post(self.token_endpoint.clone())
            .form(form)
            .send()
            .await
            .map_err(|_| OAuthError::Unavailable)?;
        let status = response.status();
        let retry_after = retry_after_seconds(response.headers());
        let bytes = read_bounded(&mut response, MAX_TOKEN_BYTES)
            .await
            .map_err(|_| OAuthError::Unavailable)?;
        if status.is_redirection() {
            return Err(OAuthError::InvalidResponse);
        }
        let parsed = serde_json::from_slice::<Value>(&bytes).ok();
        if !status.is_success() {
            return Err(map_oauth_error(
                status.as_u16(),
                parsed.as_ref(),
                retry_after,
            ));
        }
        let body = parsed.ok_or(OAuthError::InvalidResponse)?;
        let access_token = body
            .get("access_token")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or(OAuthError::InvalidResponse)?
            .to_owned();
        let expires_in = body
            .get("expires_in")
            .and_then(Value::as_u64)
            .filter(|v| *v > 0)
            .ok_or(OAuthError::InvalidResponse)?;
        let refresh_token = body
            .get("refresh_token")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let scope = body
            .get("scope")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        Ok(OAuthTokens {
            access_token,
            expires_in,
            refresh_token,
            // Xero refresh tokens have a 60-day sliding expiry (reset on every refresh).
            refresh_token_expires_in: Some(60 * 86_400),
            scope,
        })
    }

    fn xero_for(&self, access_token: &str, tenant_id: &str) -> Result<Xero, LedgerError> {
        Xero::from_base(
            self.api_base.clone(),
            tenant_id,
            access_token,
            self.page_size,
        )
    }

    async fn discover_tenants(
        &self,
        access_token: &str,
    ) -> Result<Vec<DiscoveredEntity>, OAuthError> {
        let mut auth = header::HeaderValue::from_str(&format!("Bearer {}", access_token.trim()))
            .map_err(|_| OAuthError::InvalidResponse)?;
        auth.set_sensitive(true);
        let mut response = self
            .plain_client
            .get(self.connections_endpoint.clone())
            .header(header::AUTHORIZATION, auth)
            .send()
            .await
            .map_err(|_| OAuthError::Unavailable)?;
        let status = response.status();
        let retry_after = retry_after_seconds(response.headers());
        let bytes = read_bounded(&mut response, MAX_READ_BYTES)
            .await
            .map_err(|_| OAuthError::Unavailable)?;
        if status.is_redirection() {
            return Err(OAuthError::InvalidResponse);
        }
        let parsed = serde_json::from_slice::<Value>(&bytes).ok();
        if !status.is_success() {
            return Err(map_oauth_error(
                status.as_u16(),
                parsed.as_ref(),
                retry_after,
            ));
        }
        let list = parsed
            .as_ref()
            .and_then(Value::as_array)
            .ok_or(OAuthError::InvalidResponse)?;
        let mut entities = Vec::new();
        for item in list.iter().take(MAX_DISCOVERED_TENANTS) {
            let tenant_type = item
                .get("tenantType")
                .and_then(Value::as_str)
                .unwrap_or("ORGANISATION");
            if !tenant_type.eq_ignore_ascii_case("ORGANISATION") {
                continue;
            }
            let Some(raw_id) = item.get("tenantId").and_then(Value::as_str) else {
                continue;
            };
            let Ok(tenant_id) = validate_tenant_id(raw_id) else {
                continue;
            };
            let fallback_name = item
                .get("tenantName")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| format!("Xero organisation {tenant_id}"));
            let api = self
                .xero_for(access_token, &tenant_id)
                .map_err(|_| OAuthError::InvalidResponse)?;
            let org = api
                .read_organisation()
                .await
                .map_err(ledger_to_oauth_error)?;
            entities.push(DiscoveredEntity {
                entity_id: tenant_id,
                entity_name: org.name.unwrap_or(fallback_name),
                currency: org.base_currency.unwrap_or_else(|| "USD".into()),
            });
        }
        if entities.is_empty() {
            return Err(OAuthError::InvalidResponse);
        }
        Ok(entities)
    }
}

impl LedgerOAuthProvider for XeroOAuth {
    fn provider(&self) -> Provider {
        Provider::Xero
    }

    fn environment(&self) -> &'static str {
        "production"
    }

    fn client_id(&self) -> &str {
        &self.client_id
    }

    fn redirect_uri(&self) -> &str {
        &self.redirect_uri
    }

    fn uses_pkce(&self) -> bool {
        true
    }

    fn authorize_url(
        &self,
        state: &str,
        pkce_challenge: Option<&str>,
    ) -> Result<String, OAuthError> {
        let challenge =
            pkce_challenge
                .filter(|c| !c.trim().is_empty())
                .ok_or(OAuthError::InvalidConfig(
                    "Xero requires PKCE S256 challenge",
                ))?;
        let mut url = self.authorize_endpoint.clone();
        url.query_pairs_mut()
            .append_pair("client_id", &self.client_id)
            .append_pair("response_type", "code")
            .append_pair("scope", SCOPE)
            .append_pair("redirect_uri", &self.redirect_uri)
            .append_pair("state", state)
            .append_pair("code_challenge", challenge)
            .append_pair("code_challenge_method", "S256");
        Ok(url.into())
    }

    fn exchange_code<'a>(
        &'a self,
        code: &'a str,
        redirect_uri: &'a str,
        pkce_verifier: Option<&'a str>,
        _realm_id: Option<&'a str>,
    ) -> OAuthCall<'a, (OAuthTokens, Vec<DiscoveredEntity>)> {
        Box::pin(async move {
            let verifier = pkce_verifier
                .filter(|v| !v.trim().is_empty())
                .ok_or(OAuthError::InvalidGrant)?;
            let tokens = self
                .token_request(&[
                    ("grant_type", "authorization_code"),
                    ("code", code),
                    ("redirect_uri", redirect_uri),
                    ("code_verifier", verifier),
                ])
                .await?;
            let entities = self.discover_tenants(&tokens.access_token).await?;
            Ok((tokens, entities))
        })
    }

    fn refresh<'a>(&'a self, refresh_token: &'a str) -> OAuthCall<'a, OAuthTokens> {
        Box::pin(async move {
            self.token_request(&[
                ("grant_type", "refresh_token"),
                ("refresh_token", refresh_token),
            ])
            .await
        })
    }

    fn probe<'a>(
        &'a self,
        access_token: &'a str,
        entity_id: &'a str,
    ) -> OAuthCall<'a, DiscoveredEntity> {
        Box::pin(async move {
            let tenant_id = validate_tenant_id(entity_id).map_err(|_| OAuthError::InvalidGrant)?;
            let api = self
                .xero_for(access_token, &tenant_id)
                .map_err(|_| OAuthError::InvalidResponse)?;
            let org = api
                .read_organisation()
                .await
                .map_err(ledger_to_oauth_error)?;
            Ok(DiscoveredEntity {
                entity_id: tenant_id.clone(),
                entity_name: org
                    .name
                    .unwrap_or_else(|| format!("Xero organisation {tenant_id}")),
                currency: org.base_currency.unwrap_or_else(|| "USD".into()),
            })
        })
    }

    fn revoke<'a>(&'a self, refresh_token: &'a str) -> OAuthCall<'a, ()> {
        Box::pin(async move {
            let mut response = self
                .oauth_client
                .post(self.revoke_endpoint.clone())
                .form(&[("token", refresh_token)])
                .send()
                .await
                .map_err(|_| OAuthError::Unavailable)?;
            let status = response.status();
            let retry_after = retry_after_seconds(response.headers());
            let bytes = read_bounded(&mut response, MAX_TOKEN_BYTES)
                .await
                .unwrap_or_default();
            if status.is_success() || status.as_u16() == 400 {
                return Ok(());
            }
            let parsed = serde_json::from_slice::<Value>(&bytes).ok();
            Err(map_oauth_error(
                status.as_u16(),
                parsed.as_ref(),
                retry_after,
            ))
        })
    }

    fn build_ledger(
        &self,
        access_token: &str,
        entity_id: &str,
    ) -> Result<Box<dyn Ledger>, LedgerError> {
        Ok(Box::new(self.xero_for(access_token, entity_id)?))
    }
}

fn map_oauth_error(status: u16, body: Option<&Value>, retry_after: Option<u64>) -> OAuthError {
    let err_code = body.and_then(|v| v.get("error")).and_then(Value::as_str);
    if matches!(err_code, Some("invalid_grant" | "invalid_token")) {
        return OAuthError::InvalidGrant;
    }
    if status == 401 || status == 403 {
        return OAuthError::Unauthorized;
    }
    if status == 429 {
        return OAuthError::RateLimited {
            retry_after_seconds: retry_after,
        };
    }
    if status >= 500 {
        return OAuthError::Unavailable;
    }
    if status == 400 {
        return OAuthError::InvalidGrant;
    }
    OAuthError::InvalidResponse
}

fn ledger_to_oauth_error(err: LedgerError) -> OAuthError {
    match err.code {
        Code::NeedsAuth => OAuthError::Unauthorized,
        Code::Concurrency => OAuthError::RateLimited {
            retry_after_seconds: None,
        },
        Code::Timeout => OAuthError::Unavailable,
        _ => OAuthError::InvalidResponse,
    }
}

// ── Xero Accounting API v2 adapter ──────────────────────────────────────────

struct OrganisationMeta {
    name: Option<String>,
    base_currency: Option<String>,
    lock_date: Option<NaiveDate>,
}

/// Xero Accounting API v2 adapter. Intentionally omits `Debug` and `Serialize`
/// so the bearer token cannot appear in logs.
pub struct Xero {
    client: Client,
    api_base: Url,
    page_size: usize,
}

impl Xero {
    pub fn new(tenant_id: &str, access_token: &str) -> Result<Self, LedgerError> {
        let base = Url::parse(API_BASE_URL).expect("fixed Xero API base URL");
        Self::from_base(base, tenant_id, access_token, DEFAULT_PAGE_SIZE)
    }

    /// Debug-only loopback override for offline tests.
    pub fn sandbox_at(
        origin: &str,
        tenant_id: &str,
        access_token: &str,
    ) -> Result<Self, LedgerError> {
        let base = validate_loopback_origin(origin)
            .map_err(|_| LedgerError::new(Code::MissingField, "Invalid Xero sandbox origin"))?;
        let api_base = base
            .join("/api.xro/2.0/")
            .map_err(|_| LedgerError::new(Code::MissingField, "Invalid Xero sandbox API base"))?;
        Self::from_base(api_base, tenant_id, access_token, DEFAULT_PAGE_SIZE)
    }

    fn from_base(
        api_base: Url,
        tenant_id: &str,
        access_token: &str,
        page_size: usize,
    ) -> Result<Self, LedgerError> {
        let tenant = validate_tenant_id(tenant_id)
            .map_err(|msg| LedgerError::new(Code::MissingField, msg))?;
        let token = access_token.trim();
        if token.is_empty() {
            return Err(LedgerError::new(
                Code::NeedsAuth,
                "Xero access token is missing",
            ));
        }
        let mut headers = header::HeaderMap::new();
        let mut auth = header::HeaderValue::from_str(&format!("Bearer {token}"))
            .map_err(|_| LedgerError::new(Code::NeedsAuth, "Invalid Xero access token"))?;
        auth.set_sensitive(true);
        headers.insert(header::AUTHORIZATION, auth);
        let tenant_header = header::HeaderValue::from_str(&tenant)
            .map_err(|_| LedgerError::new(Code::MissingField, "Invalid Xero tenant ID"))?;
        headers.insert(
            header::HeaderName::from_static("xero-tenant-id"),
            tenant_header,
        );
        headers.insert(
            header::ACCEPT,
            header::HeaderValue::from_static("application/json"),
        );
        let client = Client::builder()
            .default_headers(headers)
            .redirect(reqwest::redirect::Policy::none())
            .timeout(LEDGER_CALL_TIMEOUT)
            .build()
            .map_err(|_| LedgerError::new(Code::MissingField, "Could not configure Xero client"))?;
        Ok(Self {
            client,
            api_base,
            page_size: page_size.max(1),
        })
    }

    fn build_url(&self, rel_path: &str, query: &[(&str, &str)]) -> Result<Url, XeroApiError> {
        let mut url = self.api_base.join(rel_path).map_err(|_| {
            XeroApiError::Other(LedgerError::new(
                Code::MissingField,
                "Invalid Xero API path",
            ))
        })?;
        if !query.is_empty() {
            let mut pairs = url.query_pairs_mut();
            for (k, v) in query {
                pairs.append_pair(k, v);
            }
        }
        Ok(url)
    }

    async fn get_json(&self, rel_path: &str, query: &[(&str, &str)]) -> Result<Value, LedgerError> {
        self.get_json_raw(rel_path, query)
            .await
            .map_err(XeroApiError::into_ledger)
    }

    async fn get_json_raw(
        &self,
        rel_path: &str,
        query: &[(&str, &str)],
    ) -> Result<Value, XeroApiError> {
        let url = self.build_url(rel_path, query)?;
        let mut response = self
            .client
            .request(Method::GET, url)
            .send()
            .await
            .map_err(|e| XeroApiError::Other(xero_transport_error(e)))?;
        parse_xero_response(&mut response, MAX_READ_BYTES).await
    }

    async fn send_json_raw(
        &self,
        method: Method,
        rel_path: &str,
        query: &[(&str, &str)],
        idempotency_key: &str,
        body: Option<&Value>,
    ) -> Result<Value, XeroApiError> {
        let url = self.build_url(rel_path, query)?;
        let mut req = self
            .client
            .request(method, url)
            .header("Idempotency-Key", idempotency_key);
        if let Some(payload) = body {
            req = req.json(payload);
        }
        let mut response = req
            .send()
            .await
            .map_err(|e| XeroApiError::Other(xero_transport_error(e)))?;
        parse_xero_response(&mut response, MAX_WRITE_BYTES).await
    }

    async fn read_organisation(&self) -> Result<OrganisationMeta, LedgerError> {
        let body = self.get_json("Organisation", &[]).await?;
        let org = body
            .get("Organisations")
            .and_then(Value::as_array)
            .and_then(|arr| arr.first())
            .ok_or_else(|| {
                LedgerError::new(
                    Code::Timeout,
                    "Xero returned an empty Organisation response; try again",
                )
            })?;
        let name = str_field(org, "Name").or_else(|| str_field(org, "LegalName"));
        let base_currency = str_field(org, "BaseCurrency")
            .filter(|s| s.len() == 3 && s.bytes().all(|b| b.is_ascii_alphabetic()))
            .map(|s| s.to_ascii_uppercase());
        let period_lock = org
            .get("PeriodLockDate")
            .and_then(Value::as_str)
            .and_then(parse_xero_date);
        let eoy_lock = org
            .get("EndOfYearLockDate")
            .and_then(Value::as_str)
            .and_then(parse_xero_date);
        let lock_date = match (period_lock, eoy_lock) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        };
        Ok(OrganisationMeta {
            name,
            base_currency,
            lock_date,
        })
    }

    async fn list_suppliers(&self) -> Result<Vec<Value>, LedgerError> {
        let mut out = Vec::new();
        let size_str = self.page_size.to_string();
        for page in 1..=MAX_PAGES {
            let page_str = page.to_string();
            let body = self
                .get_json(
                    "Contacts",
                    &[
                        ("where", "IsSupplier==true"),
                        ("includeArchived", "true"),
                        ("order", "ContactID ASC"),
                        ("page", &page_str),
                        ("pageSize", &size_str),
                    ],
                )
                .await?;
            let rows = body
                .get("Contacts")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let count = rows.len();
            out.extend(rows);
            if count < self.page_size {
                return Ok(out);
            }
        }
        Err(LedgerError::new(
            Code::Timeout,
            "Xero returned more supplier pages than Payvy supports in one sync",
        ))
    }

    async fn find_bill_by_key(
        &self,
        vendor_id: &str,
        txn_date: NaiveDate,
        invoice_number: &str,
        currency: &str,
        external_key: &str,
        expected_total_scaled: i128,
    ) -> Result<Option<Posted>, LedgerError> {
        let where_clause = format!(
            "Type==\"ACCPAY\"&&Contact.ContactID==Guid(\"{vendor_id}\")&&Date=={}",
            xero_where_date(txn_date)
        );
        let marker = format!("[{external_key}]");
        let size_str = self.page_size.to_string();
        for page in 1..=MAX_PAGES {
            let page_str = page.to_string();
            let body = self
                .get_json(
                    "Invoices",
                    &[
                        ("where", &where_clause),
                        ("order", "InvoiceID ASC"),
                        ("page", &page_str),
                        ("pageSize", &size_str),
                    ],
                )
                .await?;
            let rows = body
                .get("Invoices")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let count = rows.len();
            for mut row in rows {
                let status = row.get("Status").and_then(Value::as_str).unwrap_or("");
                if matches!(status, "VOIDED" | "DELETED") {
                    continue;
                }
                let id = required_id(&row, "InvoiceID", "Invoice")?;
                // List responses without LineItems (summary mode) must fetch the full
                // invoice so we can inspect LineItems[0].Description for Payvy's marker.
                let has_lines = row
                    .get("LineItems")
                    .and_then(Value::as_array)
                    .is_some_and(|l| !l.is_empty());
                if !has_lines
                    && let Ok(full_resp) = self.get_json(&format!("Invoices/{id}"), &[]).await
                    && let Some(full) = full_resp
                        .get("Invoices")
                        .and_then(Value::as_array)
                        .and_then(|a| a.first())
                {
                    row = full.clone();
                }

                let found_vendor = row.pointer("/Contact/ContactID").and_then(Value::as_str);
                let found_date = row
                    .get("DateString")
                    .or_else(|| row.get("Date"))
                    .and_then(Value::as_str)
                    .and_then(parse_xero_date);
                let found_currency = row
                    .get("CurrencyCode")
                    .and_then(Value::as_str)
                    .map(str::to_ascii_uppercase);
                let found_total = row.get("Total").and_then(|v| value_to_scaled(v, 3));
                let found_inv_num = row
                    .get("InvoiceNumber")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .unwrap_or("");

                let fields_match = found_vendor.is_some_and(|v| v.eq_ignore_ascii_case(vendor_id))
                    && found_date == Some(txn_date)
                    && found_currency.as_deref() == Some(currency)
                    && found_total == Some(expected_total_scaled);

                match line_items_marker_state(&row, &marker, "[payvy:bill:") {
                    MarkerState::MatchesExpected => {
                        if fields_match {
                            return Ok(Some(Posted {
                                external_id: id,
                                external_key: external_key.to_owned(),
                            }));
                        }
                        return Err(LedgerError::new(
                            Code::Conflict,
                            "Xero already has a different bill for this Payvy key",
                        )
                        .keep_link());
                    }
                    MarkerState::BelongsToOther => continue,
                    MarkerState::None => {
                        // Natural-key fallback: Contact + InvoiceNumber + Date + Currency + Total.
                        if !invoice_number.is_empty()
                            && found_inv_num == invoice_number
                            && fields_match
                        {
                            return Ok(Some(Posted {
                                external_id: id,
                                external_key: external_key.to_owned(),
                            }));
                        }
                    }
                }
            }
            if count < self.page_size {
                return Ok(None);
            }
        }
        Err(LedgerError::new(
            Code::Timeout,
            "Xero returned more bill pages than Payvy supports in one lookup",
        ))
    }

    async fn find_payment_by_key(
        &self,
        bill_id: &str,
        tran_date: NaiveDate,
        external_key: &str,
        expected_amount_scaled: i128,
    ) -> Result<Option<String>, LedgerError> {
        let where_clause =
            format!("Invoice.InvoiceID==Guid(\"{bill_id}\")&&Status==\"AUTHORISED\"");
        let marker = format!("[{external_key}]");
        let body = self
            .get_json(
                "Payments",
                &[("where", &where_clause), ("order", "PaymentID ASC")],
            )
            .await?;
        let rows = body
            .get("Payments")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        for row in rows {
            if !ref_has_marker(&row, "Reference", &marker) {
                continue;
            }
            let id = required_id(&row, "PaymentID", "Payment")?;
            let found_date = row
                .get("Date")
                .and_then(Value::as_str)
                .and_then(parse_xero_date);
            let found_amt = row.get("Amount").and_then(|v| value_to_scaled(v, 3));
            if found_date == Some(tran_date) && found_amt == Some(expected_amount_scaled) {
                return Ok(Some(id));
            }
            return Err(LedgerError::new(
                Code::Conflict,
                "Xero already has a different payment for this Payvy key",
            )
            .keep_link());
        }
        Ok(None)
    }

    async fn find_credit_note_by_key(
        &self,
        vendor_id: &str,
        paid_on: NaiveDate,
        credit_number: &str,
        currency: &str,
        external_key: &str,
        expected_total_scaled: i128,
    ) -> Result<Option<Value>, LedgerError> {
        let where_clause = format!(
            "Type==\"ACCPAYCREDIT\"&&Contact.ContactID==Guid(\"{vendor_id}\")&&Date=={}",
            xero_where_date(paid_on)
        );
        let marker = format!("[{external_key}]");
        let body = self
            .get_json(
                "CreditNotes",
                &[("where", &where_clause), ("order", "CreditNoteID ASC")],
            )
            .await?;
        let rows = body
            .get("CreditNotes")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        for mut row in rows {
            let status = row.get("Status").and_then(Value::as_str).unwrap_or("");
            if matches!(status, "VOIDED" | "DELETED") {
                continue;
            }
            let id = required_id(&row, "CreditNoteID", "CreditNote")?;
            let has_lines = row
                .get("LineItems")
                .and_then(Value::as_array)
                .is_some_and(|l| !l.is_empty());
            if !has_lines
                && let Ok(full_resp) = self.get_json(&format!("CreditNotes/{id}"), &[]).await
                && let Some(full) = full_resp
                    .get("CreditNotes")
                    .and_then(Value::as_array)
                    .and_then(|a| a.first())
            {
                row = full.clone();
            }

            let found_vendor = row.pointer("/Contact/ContactID").and_then(Value::as_str);
            let found_date = row
                .get("DateString")
                .or_else(|| row.get("Date"))
                .and_then(Value::as_str)
                .and_then(parse_xero_date);
            let found_currency = row
                .get("CurrencyCode")
                .and_then(Value::as_str)
                .map(str::to_ascii_uppercase);
            let found_total = row.get("Total").and_then(|v| value_to_scaled(v, 3));
            let found_cn_num = row
                .get("CreditNoteNumber")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            let fields_match = found_vendor.is_some_and(|v| v.eq_ignore_ascii_case(vendor_id))
                && found_date == Some(paid_on)
                && found_currency.as_deref() == Some(currency)
                && found_total == Some(expected_total_scaled);

            match line_items_marker_state(&row, &marker, "[payvy:bill-credit:") {
                MarkerState::MatchesExpected => {
                    if fields_match {
                        return Ok(Some(row));
                    }
                    return Err(LedgerError::new(
                        Code::Conflict,
                        "Xero already has a different credit note for this Payvy key",
                    )
                    .keep_link());
                }
                MarkerState::BelongsToOther => continue,
                MarkerState::None => {
                    if !credit_number.is_empty() && found_cn_num == credit_number && fields_match {
                        return Ok(Some(row));
                    }
                }
            }
        }
        Ok(None)
    }

    async fn find_attachment(
        &self,
        bill_id: &str,
        filename: &str,
        expected_len: usize,
    ) -> Result<Option<String>, LedgerError> {
        let body = self
            .get_json(&format!("Invoices/{bill_id}/Attachments"), &[])
            .await?;
        let rows = body
            .get("Attachments")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        for row in rows {
            if row.get("FileName").and_then(Value::as_str) != Some(filename) {
                continue;
            }
            let len = row
                .get("ContentLength")
                .and_then(Value::as_u64)
                .map(|n| n as usize);
            if len == Some(expected_len) {
                return Ok(Some(required_id(&row, "AttachmentID", "Attachment")?));
            }
            return Err(LedgerError::new(
                Code::Conflict,
                format!(
                    "file {filename} was already attached to this Xero bill with different bytes"
                ),
            ));
        }
        Ok(None)
    }
}

impl Ledger for Xero {
    fn capabilities(&self) -> Capabilities {
        Provider::Xero.capabilities()
    }

    fn catalog<'a>(&'a self) -> Call<'a, Catalog> {
        Box::pin(async move {
            let org = self.read_organisation().await?;
            let acct_resp = self.get_json("Accounts", &[]).await?;
            let raw_accounts = acct_resp
                .get("Accounts")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let raw_contacts = self.list_suppliers().await?;
            let track_resp = self
                .get_json("TrackingCategories", &[("includeArchived", "true")])
                .await?;
            let raw_categories = track_resp
                .get("TrackingCategories")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();

            let mut accounts = Vec::with_capacity(raw_accounts.len());
            for row in &raw_accounts {
                if let Some(acct) = map_account(row)? {
                    accounts.push(acct);
                }
            }
            let vendors = raw_contacts
                .iter()
                .map(map_vendor)
                .collect::<Result<Vec<_>, _>>()?;
            let mut segments = Vec::new();
            for cat in &raw_categories {
                let cat_id = required_id(cat, "TrackingCategoryID", "TrackingCategory")?;
                let cat_name = str_field(cat, "Name").unwrap_or_else(|| "Tracking".into());
                let cat_active = cat
                    .get("Status")
                    .and_then(Value::as_str)
                    .is_none_or(|s| s.eq_ignore_ascii_case("ACTIVE"));
                if let Some(options) = cat.get("Options").and_then(Value::as_array) {
                    for opt in options {
                        let opt_id = required_id(opt, "TrackingOptionID", "TrackingOption")?;
                        let opt_name = str_field(opt, "Name").unwrap_or_default();
                        let opt_active = cat_active
                            && opt
                                .get("Status")
                                .and_then(Value::as_str)
                                .is_none_or(|s| s.eq_ignore_ascii_case("ACTIVE"));
                        segments.push(CatalogSegment {
                            id: opt_id,
                            name: opt_name,
                            code: None,
                            active: opt_active,
                            accepts_postings: opt_active,
                            type_id: cat_id.clone(),
                            type_name: cat_name.clone(),
                        });
                    }
                }
            }

            let mut periods = Vec::new();
            if let Some(lock) = org.lock_date {
                periods.push(CatalogPeriod {
                    id: "xero_lock_date".into(),
                    name: format!("Locked books through {lock}"),
                    start: NaiveDate::from_ymd_opt(1900, 1, 1).expect("valid start date"),
                    end: lock,
                    status: "locked".into(),
                });
            }

            Ok(Catalog {
                home_currency: org.base_currency,
                entity_name: org.name,
                accounts,
                periods,
                ledger_start_date: None,
                vendors,
                segments,
                segmentation_enabled: false,
                open_http_features: None,
            })
        })
    }

    fn post_bill<'a>(&'a self, body: &'a BillBody) -> Call<'a, Posted> {
        Box::pin(async move {
            let vendor_id = validate_uuid(&body.vendor_external_id, "vendor")?;
            let txn_date = parse_iso_date(
                body.post_date.as_deref().unwrap_or(&body.invoice_date),
                "bill date",
            )?;
            let due_date = match body.due_date.as_deref() {
                Some(d) => parse_iso_date(d, "due date")?,
                None => txn_date,
            };
            validate_currency_code(&body.currency)?;
            if body.lines.is_empty() {
                return Err(LedgerError::new(
                    Code::MissingField,
                    "A bill must have at least one line to post to Xero",
                ));
            }
            let mut xero_lines = Vec::with_capacity(body.lines.len());
            let mut total_scaled: i128 = 0;
            for (idx, line) in body.lines.iter().enumerate() {
                let account_code = validate_account_code(&line.account_id)?;
                let scaled = parse_decimal_to_scaled(&line.amount, 3)?;
                total_scaled = total_scaled.checked_add(scaled).ok_or_else(|| {
                    LedgerError::new(
                        Code::MissingField,
                        "Bill line amounts exceed supported range",
                    )
                })?;
                if line.segment_ids.len() > 2 {
                    return Err(LedgerError::new(
                        Code::MissingField,
                        "Xero supports at most two tracking categories per bill line",
                    ));
                }
                // Xero's OpenAPI spec restricts `Reference` to ACCREC invoices, so
                // ACCPAY bills embed Payvy's `[payvy:bill:<uuid>]` marker in the
                // first line's Description, which Xero always persists and returns.
                let description = if idx == 0 {
                    let text = if line.memo.trim().is_empty() {
                        body.memo.as_str()
                    } else {
                        line.memo.as_str()
                    };
                    build_marked_description(&body.external_key, text)
                } else {
                    let desc = truncate_chars(line.memo.trim(), XERO_DESC_MAX);
                    if desc.is_empty() {
                        "Bill line".to_owned()
                    } else {
                        desc
                    }
                };
                xero_lines.push(json!({
                    "Description": description,
                    "Quantity": 1,
                    "UnitAmount": decimal_json_value(&line.amount)?,
                    "AccountCode": account_code,
                    "TaxType": "NONE",
                }));
            }
            if total_scaled <= 0 {
                return Err(LedgerError::new(
                    Code::MissingField,
                    "Bill total must be greater than zero",
                ));
            }

            let inv_num = truncate_chars(&body.invoice_number, XERO_INVOICE_NUM_MAX);

            // Lookup before create: match on line-description marker or natural key
            // (Contact + InvoiceNumber + Date + Currency + Total) so we never create a second bill.
            if let Some(existing) = self
                .find_bill_by_key(
                    &vendor_id,
                    txn_date,
                    &inv_num,
                    &body.currency,
                    &body.external_key,
                    total_scaled,
                )
                .await?
            {
                return Ok(existing);
            }

            let mut invoice = json!({
                "Type": "ACCPAY",
                "Status": "AUTHORISED",
                "Contact": { "ContactID": vendor_id },
                "Date": txn_date.to_string(),
                "DueDate": due_date.to_string(),
                "CurrencyCode": body.currency,
                "LineAmountTypes": "NoTax",
                "LineItems": xero_lines,
            });
            if !inv_num.is_empty() {
                invoice["InvoiceNumber"] = json!(inv_num);
            }

            let idem = xero_idempotency_key(
                "bill",
                &format!("{}:{}", body.external_key, body_hash(body)),
            );
            let created = match self
                .send_json_raw(
                    Method::POST,
                    "Invoices",
                    &[],
                    &idem,
                    Some(&json!({ "Invoices": [invoice] })),
                )
                .await
            {
                Ok(val) => val,
                Err(err) => {
                    let ledger_err = err.into_ledger();
                    if ledger_err.code == Code::Timeout
                        && let Ok(Some(adopted)) = self
                            .find_bill_by_key(
                                &vendor_id,
                                txn_date,
                                &inv_num,
                                &body.currency,
                                &body.external_key,
                                total_scaled,
                            )
                            .await
                    {
                        return Ok(adopted);
                    }
                    return Err(ledger_err);
                }
            };
            let inv = created
                .get("Invoices")
                .and_then(Value::as_array)
                .and_then(|arr| arr.first())
                .ok_or_else(|| {
                    LedgerError::new(
                        Code::Timeout,
                        "Xero returned an empty invoice response; try again",
                    )
                })?;
            let external_id = required_id(inv, "InvoiceID", "Invoice")?;
            Ok(Posted {
                external_id,
                external_key: body.external_key.clone(),
            })
        })
    }

    fn post_payment<'a>(&'a self, body: &'a PaymentBody) -> Call<'a, Posted> {
        Box::pin(async move {
            let bill_id = validate_uuid(&body.bill_external_id, "bill")?;
            let _vendor_id = validate_uuid(&body.vendor_external_id, "vendor")?;
            let account_ref = build_xero_account_ref(&body.account_id)?;
            let tran_date = parse_iso_date(&body.tran_date, "payment date")?;
            validate_currency_code(&body.currency)?;
            let amount_scaled = parse_decimal_to_scaled(&body.amount, 3)?;
            if amount_scaled <= 0 {
                return Err(LedgerError::new(
                    Code::MissingField,
                    "Payment amount must be greater than zero",
                ));
            }
            let amount_json = decimal_json_value(&body.amount)?;

            // Lookup before create: never create a second Xero Payment.
            if let Some(existing_id) = self
                .find_payment_by_key(&bill_id, tran_date, &body.external_key, amount_scaled)
                .await?
            {
                return Ok(Posted {
                    external_id: existing_id,
                    external_key: body.external_key.clone(),
                });
            }

            let payment = json!({
                "Invoice": { "InvoiceID": bill_id },
                "Account": account_ref,
                "Date": tran_date.to_string(),
                "Amount": amount_json,
                "Reference": build_reference(&body.external_key, &body.memo),
            });
            let idem = xero_idempotency_key(
                "payment",
                &format!("{}:{}", body.external_key, body_hash(body)),
            );
            let created = match self
                .send_json_raw(
                    Method::PUT,
                    "Payments",
                    &[],
                    &idem,
                    Some(&json!({ "Payments": [payment] })),
                )
                .await
            {
                Ok(val) => val,
                Err(err) => {
                    let ledger_err = err.into_ledger();
                    if ledger_err.code == Code::Timeout
                        && let Ok(Some(adopted)) = self
                            .find_payment_by_key(
                                &bill_id,
                                tran_date,
                                &body.external_key,
                                amount_scaled,
                            )
                            .await
                    {
                        return Ok(Posted {
                            external_id: adopted,
                            external_key: body.external_key.clone(),
                        });
                    }
                    return Err(ledger_err);
                }
            };
            let pay = created
                .get("Payments")
                .and_then(Value::as_array)
                .and_then(|arr| arr.first())
                .ok_or_else(|| {
                    LedgerError::new(
                        Code::Timeout,
                        "Xero returned an empty payment response; try again",
                    )
                })?;
            let external_id = required_id(pay, "PaymentID", "Payment")?;
            Ok(Posted {
                external_id,
                external_key: body.external_key.clone(),
            })
        })
    }

    fn post_credit_adjustment<'a>(&'a self, body: &'a CreditAdjustment) -> Call<'a, Posted> {
        Box::pin(async move {
            let bill_id = validate_uuid(&body.bill_external_id, "bill")?;
            if body.credits.is_empty() {
                return Err(LedgerError::new(
                    Code::MissingField,
                    "Credit adjustment requires at least one credit line",
                ));
            }
            let total_cents = body
                .credits
                .iter()
                .try_fold(0i64, |acc, c| {
                    if c.amount_cents <= 0 {
                        None
                    } else {
                        acc.checked_add(c.amount_cents)
                    }
                })
                .ok_or_else(|| {
                    LedgerError::new(
                        Code::MissingField,
                        "Credit adjustment amounts must be positive",
                    )
                })?;
            let total_str = cents_to_amount(total_cents);
            let total_scaled = parse_decimal_to_scaled(&total_str, 3)?;
            let total_json = decimal_json_value(&total_str)?;

            // Read the posted Xero Invoice to inherit ContactID, CurrencyCode, and AccountCode.
            let inv_resp = self.get_json(&format!("Invoices/{bill_id}"), &[]).await?;
            let inv = inv_resp
                .get("Invoices")
                .and_then(Value::as_array)
                .and_then(|arr| arr.first())
                .ok_or_else(|| {
                    LedgerError::new(
                        Code::Conflict,
                        "Xero bill was not found for credit adjustment",
                    )
                })?;
            let vendor_id = inv
                .pointer("/Contact/ContactID")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    LedgerError::new(
                        Code::Timeout,
                        "Xero returned the bill without a supplier contact; try again",
                    )
                })?;
            let vendor_id = validate_uuid(vendor_id, "vendor")?;
            let currency = str_field(inv, "CurrencyCode").unwrap_or_else(|| "USD".into());
            let account_code = inv
                .get("LineItems")
                .and_then(Value::as_array)
                .and_then(|lines| {
                    lines
                        .iter()
                        .find_map(|l| l.get("AccountCode").and_then(Value::as_str))
                })
                .ok_or_else(|| {
                    LedgerError::new(
                        Code::UnknownAccount,
                        "Xero bill has no expense account code for the credit note",
                    )
                })?;
            let account_code = validate_account_code(account_code)?.to_owned();

            let credit_num = body
                .credits
                .first()
                .map(|first| truncate_chars(&first.credit_number, XERO_INVOICE_NUM_MAX))
                .unwrap_or_default();

            // Step 1: Lookup or create ACCPAYCREDIT CreditNote carrying `[external_key]`
            // in the first line's Description (Xero drops `Reference` on ACCPAYCREDIT).
            let hash = body_hash(body);
            let existing_cn = self
                .find_credit_note_by_key(
                    &vendor_id,
                    body.paid_on,
                    &credit_num,
                    &currency,
                    &body.external_key,
                    total_scaled,
                )
                .await?;
            let (cn_id, existing_alloc) = match existing_cn {
                Some(row) => {
                    let id = required_id(&row, "CreditNoteID", "CreditNote")?;
                    let alloc = find_allocation_on_cn(&row, &bill_id, total_scaled);
                    (id, alloc)
                }
                None => {
                    let mut lines = Vec::with_capacity(body.credits.len());
                    for (idx, credit) in body.credits.iter().enumerate() {
                        let amt = cents_to_amount(credit.amount_cents);
                        let desc = if idx == 0 {
                            build_marked_description(&body.external_key, &credit.credit_number)
                        } else {
                            let d = truncate_chars(&credit.credit_number, XERO_DESC_MAX);
                            if d.is_empty() {
                                "Vendor credit".to_owned()
                            } else {
                                d
                            }
                        };
                        lines.push(json!({
                            "Description": desc,
                            "Quantity": 1,
                            "UnitAmount": decimal_json_value(&amt)?,
                            "AccountCode": account_code,
                            "TaxType": "NONE",
                        }));
                    }
                    let mut cn_payload = json!({
                        "Type": "ACCPAYCREDIT",
                        "Status": "AUTHORISED",
                        "Contact": { "ContactID": vendor_id },
                        "Date": body.paid_on.to_string(),
                        "CurrencyCode": currency,
                        "LineAmountTypes": "NoTax",
                        "LineItems": lines,
                    });
                    if !credit_num.is_empty() {
                        cn_payload["CreditNoteNumber"] = json!(credit_num);
                    }
                    let idem = xero_idempotency_key(
                        "creditnote",
                        &format!("{}:{hash}", body.external_key),
                    );
                    let created = match self
                        .send_json_raw(
                            Method::POST,
                            "CreditNotes",
                            &[],
                            &idem,
                            Some(&json!({ "CreditNotes": [cn_payload] })),
                        )
                        .await
                    {
                        Ok(val) => val,
                        Err(err) => {
                            let ledger_err = err.into_ledger();
                            if ledger_err.code == Code::Timeout
                                && let Ok(Some(adopted)) = self
                                    .find_credit_note_by_key(
                                        &vendor_id,
                                        body.paid_on,
                                        &credit_num,
                                        &currency,
                                        &body.external_key,
                                        total_scaled,
                                    )
                                    .await
                            {
                                json!({ "CreditNotes": [adopted] })
                            } else {
                                return Err(ledger_err);
                            }
                        }
                    };
                    let cn = created
                        .get("CreditNotes")
                        .and_then(Value::as_array)
                        .and_then(|arr| arr.first())
                        .ok_or_else(|| {
                            LedgerError::new(
                                Code::Timeout,
                                "Xero returned an empty credit note response; try again",
                            )
                        })?;
                    let id = required_id(cn, "CreditNoteID", "CreditNote")?;
                    let alloc = find_allocation_on_cn(cn, &bill_id, total_scaled);
                    (id, alloc)
                }
            };

            // Step 2: Allocate the CreditNote to the posted Bill if not already allocated.
            let alloc_id = match existing_alloc {
                Some(id) => id,
                None => {
                    let alloc_payload = json!({
                        "Allocations": [{
                            "Amount": total_json,
                            "Date": body.paid_on.to_string(),
                            "Invoice": { "InvoiceID": bill_id },
                        }]
                    });
                    let idem = xero_idempotency_key(
                        "creditalloc",
                        &format!("{}:{hash}", body.external_key),
                    );
                    let alloc_path = format!("CreditNotes/{cn_id}/Allocations");
                    let resp = match self
                        .send_json_raw(Method::PUT, &alloc_path, &[], &idem, Some(&alloc_payload))
                        .await
                    {
                        Ok(val) => val,
                        Err(err) => {
                            let ledger_err = err.into_ledger();
                            if ledger_err.code == Code::Timeout
                                && let Ok(cn_body) =
                                    self.get_json(&format!("CreditNotes/{cn_id}"), &[]).await
                                && let Some(cn_row) = cn_body
                                    .get("CreditNotes")
                                    .and_then(Value::as_array)
                                    .and_then(|a| a.first())
                                && let Some(found_alloc) =
                                    find_allocation_on_cn(cn_row, &bill_id, total_scaled)
                            {
                                json!({ "Allocations": [{ "AllocationID": found_alloc }] })
                            } else {
                                return Err(ledger_err);
                            }
                        }
                    };
                    resp.get("Allocations")
                        .and_then(Value::as_array)
                        .and_then(|a| a.first())
                        .and_then(|a| str_field(a, "AllocationID"))
                        .unwrap_or_default()
                }
            };

            let external_id = if alloc_id.is_empty() {
                format!("cn:{cn_id}")
            } else {
                format!("cn:{cn_id}|alloc:{alloc_id}")
            };
            Ok(Posted {
                external_id,
                external_key: body.external_key.clone(),
            })
        })
    }

    fn void_credit_adjustment<'a>(&'a self, external_id: &'a str) -> Call<'a, ()> {
        Box::pin(async move {
            let (cn_id, alloc_id) = parse_xero_credit_external_id(external_id)?;
            if let Some(alloc) = alloc_id {
                let idem = xero_idempotency_key("del-alloc", &format!("{cn_id}:{alloc}"));
                match self
                    .send_json_raw(
                        Method::DELETE,
                        &format!("CreditNotes/{cn_id}/Allocations/{alloc}"),
                        &[],
                        &idem,
                        None,
                    )
                    .await
                {
                    Ok(_) | Err(XeroApiError::NotFound) => {}
                    Err(err) => return Err(err.into_ledger()),
                }
            }
            let current = match self
                .get_json_raw(&format!("CreditNotes/{cn_id}"), &[])
                .await
            {
                Ok(val) => val,
                Err(XeroApiError::NotFound) => return Ok(()),
                Err(err) => return Err(err.into_ledger()),
            };
            let status = current
                .get("CreditNotes")
                .and_then(Value::as_array)
                .and_then(|a| a.first())
                .and_then(|c| c.get("Status"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if matches!(status, "VOIDED" | "DELETED") {
                return Ok(());
            }
            let idem = xero_idempotency_key("void-cn", &cn_id);
            self.send_json_raw(
                Method::POST,
                &format!("CreditNotes/{cn_id}"),
                &[],
                &idem,
                Some(&json!({ "CreditNotes": [{ "CreditNoteID": cn_id, "Status": "VOIDED" }] })),
            )
            .await
            .map(|_| ())
            .map_err(XeroApiError::into_ledger)
        })
    }

    fn void_bill<'a>(&'a self, external_id: &'a str) -> Call<'a, ()> {
        Box::pin(async move {
            let id = validate_uuid(external_id, "bill")?;
            let current = match self.get_json_raw(&format!("Invoices/{id}"), &[]).await {
                Ok(val) => val,
                Err(XeroApiError::NotFound) => {
                    return Err(LedgerError::new(Code::Conflict, "Xero bill was not found"));
                }
                Err(err) => return Err(err.into_ledger()),
            };
            let status = current
                .get("Invoices")
                .and_then(Value::as_array)
                .and_then(|a| a.first())
                .and_then(|i| i.get("Status"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if matches!(status, "VOIDED" | "DELETED") {
                return Ok(());
            }
            let idem = xero_idempotency_key("void-bill", &id);
            self.send_json_raw(
                Method::POST,
                &format!("Invoices/{id}"),
                &[],
                &idem,
                Some(&json!({ "Invoices": [{ "InvoiceID": id, "Status": "VOIDED" }] })),
            )
            .await
            .map(|_| ())
            .map_err(XeroApiError::into_ledger)
        })
    }

    fn void_payment<'a>(&'a self, external_id: &'a str) -> Call<'a, ()> {
        Box::pin(async move {
            let id = validate_uuid(external_id, "payment")?;
            let current = match self.get_json_raw(&format!("Payments/{id}"), &[]).await {
                Ok(val) => val,
                Err(XeroApiError::NotFound) => {
                    return Err(LedgerError::new(
                        Code::Conflict,
                        "Xero payment was not found",
                    ));
                }
                Err(err) => return Err(err.into_ledger()),
            };
            let status = current
                .get("Payments")
                .and_then(Value::as_array)
                .and_then(|a| a.first())
                .and_then(|p| p.get("Status"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if status.eq_ignore_ascii_case("DELETED") {
                return Ok(());
            }
            let idem = xero_idempotency_key("delete-payment", &id);
            self.send_json_raw(
                Method::POST,
                &format!("Payments/{id}"),
                &[],
                &idem,
                Some(&json!({ "Status": "DELETED" })),
            )
            .await
            .map(|_| ())
            .map_err(XeroApiError::into_ledger)
        })
    }

    fn set_document_link<'a>(&'a self, _bill_external_key: &'a str, _url: &'a str) -> Call<'a, ()> {
        Box::pin(async {
            Err(LedgerError::new(
                Code::Unsupported,
                "Xero uses native file attachments instead of document links",
            ))
        })
    }

    fn set_bank_reference<'a>(
        &'a self,
        _payment_external_key: &'a str,
        _payment_external_id: Option<&'a str>,
        _reference: &'a str,
    ) -> Call<'a, ()> {
        Box::pin(async {
            Err(LedgerError::new(
                Code::Unsupported,
                "Xero payments cannot be edited after posting",
            ))
        })
    }

    fn attach_file<'a>(
        &'a self,
        bill_external_id: &'a str,
        name: &'a str,
        bytes: &'a [u8],
    ) -> Call<'a, String> {
        Box::pin(async move {
            let bill_id = validate_uuid(bill_external_id, "bill")?;
            let filename = sanitize_filename(name)?;
            if bytes.is_empty() {
                return Err(LedgerError::new(
                    Code::MissingField,
                    "Cannot attach an empty file to Xero",
                ));
            }
            if bytes.len() > MAX_ATTACH_BYTES {
                return Err(LedgerError::new(
                    Code::MissingField,
                    "File exceeds Xero's 10 MB attachment limit",
                ));
            }

            // Lookup before upload: never re-upload an existing attachment.
            if let Some(existing_id) = self
                .find_attachment(&bill_id, &filename, bytes.len())
                .await?
            {
                return Ok(existing_id);
            }

            let sha = hex::encode(Sha256::digest(bytes));
            let idem = xero_idempotency_key("attach", &format!("{bill_id}:{filename}:{sha}"));
            let encoded_name = percent_encode_segment(&filename);
            let rel_path = format!("Invoices/{bill_id}/Attachments/{encoded_name}");
            let url = self
                .build_url(&rel_path, &[("IncludeOnline", "false")])
                .map_err(XeroApiError::into_ledger)?;
            let content_type = content_type_for_filename(&filename);
            let response = self
                .client
                .put(url)
                .header("Idempotency-Key", &idem)
                .header(header::CONTENT_TYPE, content_type)
                .body(bytes.to_vec())
                .send()
                .await;
            let resp = match response {
                Ok(mut r) => parse_xero_response(&mut r, MAX_WRITE_BYTES).await,
                Err(e) => Err(XeroApiError::Other(xero_transport_error(e))),
            };
            let body = match resp {
                Ok(val) => val,
                Err(err) => {
                    let ledger_err = err.into_ledger();
                    if ledger_err.code == Code::Timeout
                        && let Ok(Some(adopted)) =
                            self.find_attachment(&bill_id, &filename, bytes.len()).await
                    {
                        return Ok(adopted);
                    }
                    return Err(ledger_err);
                }
            };
            let att = body
                .get("Attachments")
                .and_then(Value::as_array)
                .and_then(|a| a.first())
                .ok_or_else(|| {
                    LedgerError::new(
                        Code::Timeout,
                        "Xero returned an empty attachment response; try again",
                    )
                })?;
            required_id(att, "AttachmentID", "Attachment")
        })
    }
}

// ── Response & error mapping ────────────────────────────────────────────────

enum XeroApiError {
    NotFound,
    Other(LedgerError),
}

impl XeroApiError {
    fn into_ledger(self) -> LedgerError {
        match self {
            Self::NotFound => {
                LedgerError::new(Code::Conflict, "Xero could not find the requested record")
            }
            Self::Other(err) => err,
        }
    }
}

async fn parse_xero_response(
    response: &mut reqwest::Response,
    cap: usize,
) -> Result<Value, XeroApiError> {
    let status = response.status();
    let retry_after = retry_after_seconds(response.headers());
    let bytes = read_bounded(response, cap).await.map_err(|_| {
        XeroApiError::Other(LedgerError::new(
            Code::Timeout,
            "Xero response was too large or interrupted; try again",
        ))
    })?;
    if status.is_redirection() {
        return Err(XeroApiError::Other(LedgerError::new(
            Code::NeedsAuth,
            "Xero redirected the request unexpectedly",
        )));
    }
    let parsed = serde_json::from_slice::<Value>(&bytes).ok();
    if status.as_u16() == 404 {
        return Err(XeroApiError::NotFound);
    }
    if !status.is_success() {
        return Err(XeroApiError::Other(xero_response_error(
            status.as_u16(),
            parsed.as_ref(),
            retry_after,
        )));
    }
    if status.as_u16() == 204 || bytes.is_empty() {
        return Ok(json!({}));
    }
    parsed.ok_or_else(|| {
        XeroApiError::Other(LedgerError::new(
            Code::Timeout,
            "Xero returned an unreadable response; try again",
        ))
    })
}

fn xero_transport_error(err: reqwest::Error) -> LedgerError {
    if err.is_timeout() {
        return LedgerError::new(Code::Timeout, "Xero did not answer in time; try again");
    }
    LedgerError::new(Code::Timeout, "Xero could not be reached; try again")
}

/// Maps Xero HTTP statuses and `ValidationException` messages to Payvy codes
/// WITHOUT ever copying raw Xero error prose into Payvy errors or history.
fn xero_response_error(status: u16, body: Option<&Value>, retry_after: Option<u64>) -> LedgerError {
    if status == 401 || status == 403 {
        return LedgerError::new(
            Code::NeedsAuth,
            "Xero rejected the authorization; reconnect in Settings → Ledger",
        );
    }
    if status == 429 {
        let detail = match retry_after {
            Some(secs) => format!("Xero rate-limited the request; retry after {secs} seconds"),
            None => "Xero rate-limited the request; try again shortly".into(),
        };
        return LedgerError::new(Code::Concurrency, detail);
    }
    if status >= 500 {
        return LedgerError::new(Code::Timeout, "Xero is temporarily unavailable; try again");
    }
    if status == 400
        && let Some(val) = body
    {
        let mut combined = String::new();
        if let Some(msg) = val.get("Message").and_then(Value::as_str) {
            combined.push_str(msg);
            combined.push(' ');
        }
        if let Some(elements) = val.get("Elements").and_then(Value::as_array) {
            for elem in elements {
                if let Some(errs) = elem.get("ValidationErrors").and_then(Value::as_array) {
                    for err in errs {
                        if let Some(msg) = err.get("Message").and_then(Value::as_str) {
                            combined.push_str(msg);
                            combined.push(' ');
                        }
                    }
                }
            }
        }
        let lower = combined.to_ascii_lowercase();
        if lower.contains("lock date")
            || lower.contains("locked period")
            || lower.contains("closed period")
        {
            return LedgerError::new(
                Code::PeriodClosed,
                "Xero refused the transaction because its date is on or before the lock date",
            );
        }
        if lower.contains("invoice # must be unique")
            || lower.contains("invoice number must be unique")
            || lower.contains("already exists")
            || lower.contains("duplicate")
        {
            return LedgerError::new(
                Code::DuplicateInvoice,
                "Xero already has a bill with this invoice number for this supplier",
            );
        }
        if lower.contains("account code")
            || lower.contains("account is not valid")
            || lower.contains("invalid account")
        {
            return LedgerError::new(
                Code::UnknownAccount,
                "Xero rejected the account code on this transaction",
            );
        }
        if lower.contains("currency") {
            return LedgerError::new(
                Code::Currency,
                "Xero rejected the transaction currency; books and bill currency must match",
            );
        }
        return LedgerError::new(
            Code::MissingField,
            "Xero rejected the record because a required field or reference is invalid",
        );
    }
    LedgerError::new(Code::Timeout, "Xero rejected the request; try again")
}

// ── Field & parsing helpers ─────────────────────────────────────────────────

fn str_field(row: &Value, key: &str) -> Option<String> {
    match row.get(key)? {
        Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_owned()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn required_id(row: &Value, field: &str, entity: &str) -> Result<String, LedgerError> {
    str_field(row, field).ok_or_else(|| {
        LedgerError::new(
            Code::Timeout,
            format!("Xero returned a {entity} without {field}; try again"),
        )
    })
}

fn validate_uuid(raw: &str, label: &str) -> Result<String, LedgerError> {
    Uuid::parse_str(raw.trim())
        .map(|u| u.hyphenated().to_string())
        .map_err(|_| LedgerError::new(Code::MissingField, format!("Invalid Xero {label} id")))
}

fn parse_xero_credit_external_id(raw: &str) -> Result<(String, Option<String>), LedgerError> {
    if let Some((cn_part, alloc_part)) = raw.split_once('|') {
        let cn = cn_part
            .strip_prefix("cn:")
            .ok_or_else(|| LedgerError::new(Code::Conflict, "Invalid Xero credit reference"))?;
        let alloc = alloc_part
            .strip_prefix("alloc:")
            .ok_or_else(|| LedgerError::new(Code::Conflict, "Invalid Xero credit reference"))?;
        Ok((
            validate_uuid(cn, "credit note")?,
            Some(validate_uuid(alloc, "allocation")?),
        ))
    } else {
        let cn = raw.strip_prefix("cn:").unwrap_or(raw);
        Ok((validate_uuid(cn, "credit note")?, None))
    }
}

fn validate_account_code(raw: &str) -> Result<&str, LedgerError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 64 || trimmed.chars().any(char::is_control) {
        return Err(LedgerError::new(
            Code::UnknownAccount,
            "Invalid Xero account code",
        ));
    }
    Ok(trimmed)
}

fn build_xero_account_ref(account_id: &str) -> Result<Value, LedgerError> {
    let trimmed = account_id.trim();
    if trimmed.is_empty() || trimmed.len() > 64 || trimmed.chars().any(char::is_control) {
        return Err(LedgerError::new(
            Code::PaymentUnmapped,
            "Invalid Xero payment account reference",
        ));
    }
    if let Ok(uuid) = Uuid::parse_str(trimmed) {
        Ok(json!({ "AccountID": uuid.hyphenated().to_string() }))
    } else {
        Ok(json!({ "Code": trimmed }))
    }
}

fn parse_iso_date(raw: &str, label: &str) -> Result<NaiveDate, LedgerError> {
    let trimmed = raw.trim();
    if trimmed.len() != 10 {
        return Err(LedgerError::new(
            Code::MissingField,
            format!("Invalid {label} for Xero"),
        ));
    }
    NaiveDate::parse_from_str(trimmed, "%Y-%m-%d")
        .map_err(|_| LedgerError::new(Code::MissingField, format!("Invalid {label} for Xero")))
}

/// Parses both ISO (`YYYY-MM-DD`, `YYYY-MM-DDTHH:MM:SS`) and Xero's legacy
/// Microsoft JSON date format (`/Date(1703980800000+0000)/`).
fn parse_xero_date(raw: &str) -> Option<NaiveDate> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(prefix) = trimmed.get(..10)
        && let Ok(d) = NaiveDate::parse_from_str(prefix, "%Y-%m-%d")
    {
        return Some(d);
    }
    if let Some(rest) = trimmed.strip_prefix("/Date(")
        && let Some(inner) = rest.strip_suffix(")/")
    {
        let end = inner
            .find(['+', '-'])
            .filter(|&idx| idx > 0)
            .unwrap_or(inner.len());
        let millis: i64 = inner[..end].parse().ok()?;
        let dt = DateTime::from_timestamp_millis(millis)?;
        return Some(dt.date_naive());
    }
    None
}

fn xero_where_date(date: NaiveDate) -> String {
    use chrono::Datelike as _;
    format!("DateTime({},{},{})", date.year(), date.month(), date.day())
}

fn validate_currency_code(raw: &str) -> Result<(), LedgerError> {
    if raw.len() != 3 || !raw.bytes().all(|b| b.is_ascii_uppercase()) {
        return Err(LedgerError::new(
            Code::Currency,
            "Invalid ISO currency code for Xero",
        ));
    }
    Ok(())
}

fn parse_decimal_to_scaled(raw: &str, scale: u32) -> Result<i128, LedgerError> {
    let s = raw.trim();
    let (neg, unsigned) = match s.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, s),
    };
    if unsigned.is_empty() {
        return Err(LedgerError::new(
            Code::MissingField,
            "Invalid decimal amount",
        ));
    }
    let (whole_str, frac_str) = match unsigned.split_once('.') {
        Some((w, f)) => (w, f),
        None => (unsigned, ""),
    };
    if whole_str.is_empty()
        || !whole_str.bytes().all(|b| b.is_ascii_digit())
        || !frac_str.bytes().all(|b| b.is_ascii_digit())
    {
        return Err(LedgerError::new(
            Code::MissingField,
            "Invalid decimal amount",
        ));
    }
    let scale_usize = scale as usize;
    if frac_str.len() > scale_usize && frac_str[scale_usize..].bytes().any(|b| b != b'0') {
        return Err(LedgerError::new(
            Code::MissingField,
            "Invalid decimal amount",
        ));
    }
    let whole: i128 = whole_str
        .parse()
        .map_err(|_| LedgerError::new(Code::MissingField, "Amount exceeds supported range"))?;
    let mult = 10i128.pow(scale);
    let mut frac_padded = String::with_capacity(scale_usize);
    for ch in frac_str.chars().take(scale_usize) {
        frac_padded.push(ch);
    }
    while frac_padded.len() < scale_usize {
        frac_padded.push('0');
    }
    let frac: i128 = if frac_padded.is_empty() {
        0
    } else {
        frac_padded
            .parse()
            .map_err(|_| LedgerError::new(Code::MissingField, "Invalid decimal amount"))?
    };
    let total = whole
        .checked_mul(mult)
        .and_then(|v| v.checked_add(frac))
        .ok_or_else(|| LedgerError::new(Code::MissingField, "Amount exceeds supported range"))?;
    Ok(if neg { -total } else { total })
}

fn value_to_scaled(val: &Value, scale: u32) -> Option<i128> {
    match val {
        Value::Number(n) => parse_decimal_to_scaled(&n.to_string(), scale).ok(),
        Value::String(s) => parse_decimal_to_scaled(s, scale).ok(),
        _ => None,
    }
}

fn decimal_json_value(raw: &str) -> Result<Value, LedgerError> {
    let _ = parse_decimal_to_scaled(raw, 3)?;
    let num: serde_json::Number = serde_json::from_str(raw.trim())
        .map_err(|_| LedgerError::new(Code::MissingField, "Invalid decimal amount"))?;
    Ok(Value::Number(num))
}

/// Deterministic UUID-formatted `Idempotency-Key` header for Xero.
fn xero_idempotency_key(kind: &str, key: &str) -> String {
    let digest = Sha256::digest(format!("payvy-xero:{kind}:{key}").as_bytes());
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    // Set RFC 4122 v5 version & variant bits for strict UUID validators.
    bytes[6] = (bytes[6] & 0x0f) | 0x50;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Uuid::from_bytes(bytes).hyphenated().to_string()
}

fn truncate_chars(raw: &str, max_chars: usize) -> String {
    raw.chars()
        .filter(|c| !c.is_control() || *c == ' ')
        .take(max_chars)
        .collect::<String>()
        .trim()
        .to_owned()
}

fn build_reference(marker: &str, memo: &str) -> String {
    let prefix = format!("[{marker}]");
    let memo = truncate_chars(memo, XERO_REF_MAX);
    if memo.is_empty() {
        prefix
    } else {
        truncate_chars(&format!("{prefix} {memo}"), XERO_REF_MAX)
    }
}

fn build_marked_description(marker: &str, memo: &str) -> String {
    let prefix = format!("[{marker}]");
    let memo = truncate_chars(memo, XERO_DESC_MAX);
    if memo.is_empty() {
        prefix
    } else {
        truncate_chars(&format!("{prefix} {memo}"), XERO_DESC_MAX)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MarkerState {
    MatchesExpected,
    BelongsToOther,
    None,
}

fn line_items_marker_state(row: &Value, expected_marker: &str, marker_prefix: &str) -> MarkerState {
    let Some(lines) = row.get("LineItems").and_then(Value::as_array) else {
        return MarkerState::None;
    };
    let mut saw_other = false;
    for line in lines {
        let Some(desc) = line.get("Description").and_then(Value::as_str) else {
            continue;
        };
        if desc.contains(expected_marker) {
            return MarkerState::MatchesExpected;
        }
        if desc.contains(marker_prefix) {
            saw_other = true;
        }
    }
    if saw_other {
        MarkerState::BelongsToOther
    } else {
        MarkerState::None
    }
}

fn ref_has_marker(row: &Value, field: &str, marker: &str) -> bool {
    row.get(field)
        .and_then(Value::as_str)
        .is_some_and(|text| text.contains(marker))
}

fn find_allocation_on_cn(cn: &Value, bill_id: &str, expected_scaled: i128) -> Option<String> {
    let allocs = cn.get("Allocations")?.as_array()?;
    for alloc in allocs {
        let inv_id = alloc.pointer("/Invoice/InvoiceID").and_then(Value::as_str);
        let amt = alloc.get("Amount").and_then(|v| value_to_scaled(v, 3));
        if inv_id.is_some_and(|v| v.eq_ignore_ascii_case(bill_id)) && amt == Some(expected_scaled) {
            return Some(str_field(alloc, "AllocationID").unwrap_or_default());
        }
    }
    None
}

fn map_account(row: &Value) -> Result<Option<CatalogAccount>, LedgerError> {
    let account_id = str_field(row, "AccountID");
    let code = str_field(row, "Code");
    let Some(id) = code.clone().or(account_id) else {
        return Ok(None);
    };
    let name = str_field(row, "Name").unwrap_or_default();
    let raw_type = str_field(row, "Type")
        .unwrap_or_default()
        .to_ascii_uppercase();
    let system = str_field(row, "SystemAccount")
        .unwrap_or_default()
        .to_ascii_uppercase();
    let enable_payments = row
        .get("EnablePaymentsToAccount")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let active = row
        .get("Status")
        .and_then(Value::as_str)
        .is_none_or(|s| s.eq_ignore_ascii_case("ACTIVE"));
    let (account_type, sub_type) = match raw_type.as_str() {
        "BANK" => ("bank".into(), Some("bank".into())),
        "DIRECTCOSTS" => ("cogs".into(), None),
        "EXPENSE" | "OVERHEADS" | "DEPRECIATN" => ("expense".into(), None),
        "CURRLIAB" | "LIABILITY" | "TERMLIAB" => {
            if system == "CREDITORS" {
                ("accounts_payable".into(), None)
            } else if enable_payments {
                ("credit_card".into(), Some("credit_card".into()))
            } else {
                ("liability".into(), None)
            }
        }
        "CURRENT" | "FIXED" | "INVENTORY" | "PREPAYMENT" => {
            if enable_payments {
                ("asset".into(), Some("bank".into()))
            } else {
                ("asset".into(), None)
            }
        }
        "REVENUE" | "SALES" | "OTHERINCOME" => ("income".into(), None),
        "EQUITY" => ("equity".into(), None),
        other => (other.to_ascii_lowercase(), None),
    };
    Ok(Some(CatalogAccount {
        id,
        number: code,
        name,
        account_type,
        sub_type,
        active,
        required_segment_type_ids: Vec::new(),
    }))
}

fn map_vendor(row: &Value) -> Result<CatalogVendor, LedgerError> {
    let id = required_id(row, "ContactID", "Contact")?;
    let name = str_field(row, "Name").unwrap_or_default();
    let email = str_field(row, "EmailAddress");
    let archived = row
        .get("ContactStatus")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.eq_ignore_ascii_case("ACTIVE"));
    let currency = str_field(row, "DefaultCurrency")
        .filter(|s| s.len() == 3 && s.bytes().all(|b| b.is_ascii_alphabetic()))
        .map(|s| s.to_ascii_uppercase());
    let default_expense_account_id = str_field(row, "PurchasesDefaultAccountCode");
    Ok(CatalogVendor {
        id,
        name,
        email,
        archived,
        ap_owner: None,
        default_expense_account_id,
        currency,
        external_source: None,
        external_id: None,
    })
}

fn sanitize_filename(name: &str) -> Result<String, LedgerError> {
    let base = name
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(name)
        .chars()
        .filter(|c| !c.is_control() && !matches!(c, '"' | '\'' | ';' | '<' | '>' | '?' | '#'))
        .take(100)
        .collect::<String>()
        .trim()
        .to_owned();
    if base.is_empty() || base == "." || base == ".." {
        return Err(LedgerError::new(
            Code::MissingField,
            "Invalid attachment filename",
        ));
    }
    Ok(base)
}

fn percent_encode_segment(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn content_type_for_filename(name: &str) -> &'static str {
    match name
        .rsplit('.')
        .next()
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("pdf") => "application/pdf",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("tif" | "tiff") => "image/tiff",
        Some("csv") => "text/csv",
        Some("txt") => "text/plain",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        Json, Router,
        body::Bytes,
        extract::{Path, Query, State},
        http::{HeaderMap, StatusCode},
        response::IntoResponse,
        routing::{delete, get, post, put},
    };
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    const TENANT_A: &str = "11111111-2222-3333-4444-555555555555";
    const TENANT_B: &str = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
    const SUPPLIER_1: &str = "22222222-3333-4444-5555-666666666666";

    #[derive(Default)]
    struct FakeXeroState {
        token_status: Option<(StatusCode, Value, Option<u64>)>,
        api_status: Option<(StatusCode, Value, Option<u64>)>,
        revoked: Vec<String>,
        invoices: HashMap<String, Value>,
        payments: HashMap<String, Value>,
        credit_notes: HashMap<String, Value>,
        attachments: HashMap<String, Vec<Value>>,
        post_invoice_calls: usize,
        put_payment_calls: usize,
        post_cn_calls: usize,
        upload_calls: usize,
        seen_idem_keys: Vec<(String, String)>,
        idem_cache: HashMap<String, Value>,
        omit_list_line_items: bool,
        seen_contact_queries: Vec<String>,
        fail_after_invoice_create: bool,
        fail_after_payment_create: bool,
        fail_after_cn_create: bool,
        fail_after_upload: bool,
        contacts_override: Option<Vec<Value>>,
        next_seq: u128,
    }

    impl FakeXeroState {
        fn next_uuid(&mut self) -> String {
            self.next_seq += 1;
            Uuid::from_u128(0x9999_0000_0000_0000_0000_0000_0000_0000 + self.next_seq)
                .hyphenated()
                .to_string()
        }
    }

    async fn spawn_fake(state: Arc<Mutex<FakeXeroState>>) -> (String, tokio::task::JoinHandle<()>) {
        let app = Router::new()
            .route(
                "/connect/token",
                post(
                    |State(st): State<Arc<Mutex<FakeXeroState>>>, body: String| async move {
                        let mut s = st.lock().unwrap();
                        if let Some((code, val, retry)) = s.token_status.take() {
                            let mut resp = (code, Json(val)).into_response();
                            if let Some(secs) = retry {
                                resp.headers_mut().insert(
                                    header::RETRY_AFTER,
                                    header::HeaderValue::from_str(&secs.to_string()).unwrap(),
                                );
                            }
                            return resp;
                        }
                        if body.contains("grant_type=refresh_token") {
                            return (
                                StatusCode::OK,
                                Json(json!({
                                    "access_token": "xero-refreshed-access",
                                    "refresh_token": "xero-rotated-refresh",
                                    "expires_in": 1800,
                                    "token_type": "Bearer"
                                })),
                            )
                                .into_response();
                        }
                        (
                            StatusCode::OK,
                            Json(json!({
                                "access_token": "xero-access-1",
                                "refresh_token": "xero-refresh-1",
                                "expires_in": 1800,
                                "token_type": "Bearer"
                            })),
                        )
                            .into_response()
                    },
                ),
            )
            .route(
                "/connect/revocation",
                post(
                    |State(st): State<Arc<Mutex<FakeXeroState>>>, body: String| async move {
                        if let Some(tok) = body.strip_prefix("token=") {
                            st.lock().unwrap().revoked.push(tok.to_owned());
                        }
                        StatusCode::OK
                    },
                ),
            )
            .route(
                "/connections",
                get(|| async {
                    (
                        StatusCode::OK,
                        Json(json!([
                            { "tenantId": TENANT_A, "tenantType": "ORGANISATION", "tenantName": "Alpha Pty Ltd" },
                            { "tenantId": TENANT_B, "tenantType": "ORGANISATION", "tenantName": "Beta Ltd" },
                            { "tenantId": "33333333-3333-3333-3333-333333333333", "tenantType": "PRACTICE", "tenantName": "Ignored Practice" }
                        ])),
                    )
                }),
            )
            .route(
                "/api.xro/2.0/Organisation",
                get(
                    |State(st): State<Arc<Mutex<FakeXeroState>>>, headers: HeaderMap| async move {
                        let mut s = st.lock().unwrap();
                        if let Some((code, val, retry)) = s.api_status.take() {
                            let mut resp = (code, Json(val)).into_response();
                            if let Some(secs) = retry {
                                resp.headers_mut().insert(
                                    header::RETRY_AFTER,
                                    header::HeaderValue::from_str(&secs.to_string()).unwrap(),
                                );
                            }
                            return resp;
                        }
                        let tenant = headers
                            .get("xero-tenant-id")
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or(TENANT_A);
                        let (name, cur) = if tenant == TENANT_B {
                            ("Beta Ltd", "GBP")
                        } else {
                            ("Alpha Pty Ltd", "AUD")
                        };
                        (
                            StatusCode::OK,
                            Json(json!({
                                "Organisations": [{
                                    "Name": name,
                                    "BaseCurrency": cur,
                                    "PeriodLockDate": "/Date(1798675200000+0000)/",
                                    "EndOfYearLockDate": "2025-12-31"
                                }]
                            })),
                        )
                            .into_response()
                    },
                ),
            )
            .route(
                "/api.xro/2.0/Accounts",
                get(|| async {
                    (
                        StatusCode::OK,
                        Json(json!({
                            "Accounts": [
                                { "AccountID": "a1", "Code": "090", "Name": "Business Bank", "Type": "BANK", "Status": "ACTIVE", "EnablePaymentsToAccount": true },
                                { "AccountID": "a2", "Code": "805", "Name": "Corporate Card", "Type": "CURRLIAB", "Status": "ACTIVE", "EnablePaymentsToAccount": true },
                                { "AccountID": "a3", "Code": "400", "Name": "Advertising", "Type": "EXPENSE", "Status": "ACTIVE" },
                                { "AccountID": "a4", "Code": "500", "Name": "Direct Costs", "Type": "DIRECTCOSTS", "Status": "ACTIVE" },
                                { "AccountID": "a5", "Code": "499", "Name": "Archived Expense", "Type": "EXPENSE", "Status": "ARCHIVED" }
                            ]
                        })),
                    )
                }),
            )
            .route(
                "/api.xro/2.0/Contacts",
                get(
                    |State(st): State<Arc<Mutex<FakeXeroState>>>,
                     Query(params): Query<HashMap<String, String>>| async move {
                        let mut s = st.lock().unwrap();
                        s.seen_contact_queries.push(format!("{params:?}"));
                        let include_archived = params
                            .get("includeArchived")
                            .is_some_and(|v| v == "true");
                        let page: usize = params
                            .get("page")
                            .and_then(|v| v.parse().ok())
                            .unwrap_or(1);
                        let page_size: usize = params
                            .get("pageSize")
                            .and_then(|v| v.parse().ok())
                            .unwrap_or(DEFAULT_PAGE_SIZE);
                        let all = s.contacts_override.clone().unwrap_or_else(|| {
                            vec![
                                json!({
                                    "ContactID": SUPPLIER_1,
                                    "Name": "Allied Waste",
                                    "EmailAddress": "ap@allied.test",
                                    "ContactStatus": "ACTIVE",
                                    "DefaultCurrency": "AUD",
                                    "PurchasesDefaultAccountCode": "400"
                                }),
                                json!({
                                    "ContactID": "77777777-8888-9999-aaaa-bbbbbbbbbbbb",
                                    "Name": "Retired Supplier",
                                    "ContactStatus": "ARCHIVED"
                                }),
                            ]
                        });
                        let filtered: Vec<Value> = all
                            .into_iter()
                            .filter(|c| {
                                include_archived
                                    || c.get("ContactStatus")
                                        .and_then(Value::as_str)
                                        .is_none_or(|st| st == "ACTIVE")
                            })
                            .collect();
                        let start = (page - 1) * page_size;
                        let slice = if start >= filtered.len() {
                            Vec::new()
                        } else {
                            let end = (start + page_size).min(filtered.len());
                            filtered[start..end].to_vec()
                        };
                        (StatusCode::OK, Json(json!({ "Contacts": slice })))
                    },
                ),
            )
            .route(
                "/api.xro/2.0/TrackingCategories",
                get(|| async {
                    (
                        StatusCode::OK,
                        Json(json!({
                            "TrackingCategories": [{
                                "TrackingCategoryID": "tc-1",
                                "Name": "Region",
                                "Status": "ACTIVE",
                                "Options": [
                                    { "TrackingOptionID": "to-1", "Name": "North", "Status": "ACTIVE" },
                                    { "TrackingOptionID": "to-2", "Name": "Old South", "Status": "ARCHIVED" }
                                ]
                            }]
                        })),
                    )
                }),
            )
            .route(
                "/api.xro/2.0/Invoices",
                get(|State(st): State<Arc<Mutex<FakeXeroState>>>| async move {
                    let s = st.lock().unwrap();
                    let list: Vec<Value> = s
                        .invoices
                        .values()
                        .cloned()
                        .map(|mut inv| {
                            if s.omit_list_line_items
                                && let Some(obj) = inv.as_object_mut()
                            {
                                obj.insert("LineItems".into(), json!([]));
                            }
                            inv
                        })
                        .collect();
                    (StatusCode::OK, Json(json!({ "Invoices": list })))
                })
                .post(
                    |State(st): State<Arc<Mutex<FakeXeroState>>>,
                     headers: HeaderMap,
                     Json(body): Json<Value>| async move {
                        let mut s = st.lock().unwrap();
                        let idem = headers
                            .get("idempotency-key")
                            .and_then(|v| v.to_str().ok())
                            .map(str::to_owned);
                        if let Some(k) = &idem {
                            s.seen_idem_keys.push(("invoice".into(), k.clone()));
                            if let Some(cached) = s.idem_cache.get(k).cloned() {
                                return (StatusCode::OK, Json(cached));
                            }
                        }
                        if let Some((code, val, _)) = s.api_status.take() {
                            return (code, Json(val));
                        }
                        s.post_invoice_calls += 1;
                        let mut inv = body["Invoices"][0].clone();
                        // Real Xero behavior (xero_accounting.yaml): Reference is ACCREC-only
                        // and is never stored on ACCPAY bills.
                        if inv.get("Type").and_then(Value::as_str) == Some("ACCPAY")
                            && let Some(obj) = inv.as_object_mut()
                        {
                            obj.remove("Reference");
                        }
                        let id = s.next_uuid();
                        let total: f64 = inv["LineItems"]
                            .as_array()
                            .map(|ls| {
                                ls.iter()
                                    .filter_map(|l| l.get("UnitAmount").and_then(Value::as_f64))
                                    .sum()
                            })
                            .unwrap_or(0.0);
                        inv["InvoiceID"] = json!(id);
                        inv["Total"] = json!((total * 100.0).round() / 100.0);
                        inv["DateString"] = inv["Date"].clone();
                        s.invoices.insert(id, inv.clone());
                        let resp = json!({ "Invoices": [inv] });
                        if let Some(k) = idem {
                            s.idem_cache.insert(k, resp.clone());
                        }
                        if s.fail_after_invoice_create {
                            s.fail_after_invoice_create = false;
                            return (
                                StatusCode::SERVICE_UNAVAILABLE,
                                Json(json!({ "Message": "transient" })),
                            );
                        }
                        (StatusCode::OK, Json(resp))
                    },
                ),
            )
            .route(
                "/api.xro/2.0/Invoices/{id}",
                get(
                    |State(st): State<Arc<Mutex<FakeXeroState>>>, Path(id): Path<String>| async move {
                        let s = st.lock().unwrap();
                        match s.invoices.get(&id) {
                            Some(inv) => (StatusCode::OK, Json(json!({ "Invoices": [inv] }))),
                            None => (StatusCode::NOT_FOUND, Json(json!({}))),
                        }
                    },
                )
                .post(
                    |State(st): State<Arc<Mutex<FakeXeroState>>>,
                     Path(id): Path<String>,
                     Json(body): Json<Value>| async move {
                        let mut s = st.lock().unwrap();
                        let Some(inv) = s.invoices.get_mut(&id) else {
                            return (StatusCode::NOT_FOUND, Json(json!({})));
                        };
                        if let Some(status) = body["Invoices"][0].get("Status") {
                            inv["Status"] = status.clone();
                        }
                        (StatusCode::OK, Json(json!({ "Invoices": [inv.clone()] })))
                    },
                ),
            )
            .route(
                "/api.xro/2.0/Invoices/{id}/Attachments",
                get(
                    |State(st): State<Arc<Mutex<FakeXeroState>>>, Path(id): Path<String>| async move {
                        let s = st.lock().unwrap();
                        let list = s.attachments.get(&id).cloned().unwrap_or_default();
                        (StatusCode::OK, Json(json!({ "Attachments": list })))
                    },
                ),
            )
            .route(
                "/api.xro/2.0/Invoices/{id}/Attachments/{name}",
                put(
                    |State(st): State<Arc<Mutex<FakeXeroState>>>,
                     Path((id, name)): Path<(String, String)>,
                     body: Bytes| async move {
                        let mut s = st.lock().unwrap();
                        s.upload_calls += 1;
                        let att_id = s.next_uuid();
                        let att = json!({
                            "AttachmentID": att_id,
                            "FileName": name,
                            "ContentLength": body.len(),
                        });
                        s.attachments.entry(id).or_default().push(att.clone());
                        if s.fail_after_upload {
                            s.fail_after_upload = false;
                            return (StatusCode::SERVICE_UNAVAILABLE, Json(json!({})));
                        }
                        (StatusCode::OK, Json(json!({ "Attachments": [att] })))
                    },
                ),
            )
            .route(
                "/api.xro/2.0/Payments",
                get(|State(st): State<Arc<Mutex<FakeXeroState>>>| async move {
                    let s = st.lock().unwrap();
                    let list: Vec<Value> = s.payments.values().cloned().collect();
                    (StatusCode::OK, Json(json!({ "Payments": list })))
                })
                .put(
                    |State(st): State<Arc<Mutex<FakeXeroState>>>,
                     headers: HeaderMap,
                     Json(body): Json<Value>| async move {
                        let mut s = st.lock().unwrap();
                        if let Some(k) = headers.get("idempotency-key").and_then(|v| v.to_str().ok())
                        {
                            s.seen_idem_keys.push(("payment".into(), k.to_owned()));
                        }
                        s.put_payment_calls += 1;
                        let mut pay = body["Payments"][0].clone();
                        let id = s.next_uuid();
                        pay["PaymentID"] = json!(id);
                        pay["Status"] = json!("AUTHORISED");
                        s.payments.insert(id, pay.clone());
                        if s.fail_after_payment_create {
                            s.fail_after_payment_create = false;
                            return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({})));
                        }
                        (StatusCode::OK, Json(json!({ "Payments": [pay] })))
                    },
                ),
            )
            .route(
                "/api.xro/2.0/Payments/{id}",
                get(
                    |State(st): State<Arc<Mutex<FakeXeroState>>>, Path(id): Path<String>| async move {
                        let s = st.lock().unwrap();
                        match s.payments.get(&id) {
                            Some(p) => (StatusCode::OK, Json(json!({ "Payments": [p] }))),
                            None => (StatusCode::NOT_FOUND, Json(json!({}))),
                        }
                    },
                )
                .post(
                    |State(st): State<Arc<Mutex<FakeXeroState>>>,
                     Path(id): Path<String>,
                     Json(body): Json<Value>| async move {
                        let mut s = st.lock().unwrap();
                        let Some(p) = s.payments.get_mut(&id) else {
                            return (StatusCode::NOT_FOUND, Json(json!({})));
                        };
                        if let Some(status) = body.get("Status") {
                            p["Status"] = status.clone();
                        }
                        (StatusCode::OK, Json(json!({ "Payments": [p.clone()] })))
                    },
                ),
            )
            .route(
                "/api.xro/2.0/CreditNotes",
                get(|State(st): State<Arc<Mutex<FakeXeroState>>>| async move {
                    let s = st.lock().unwrap();
                    let list: Vec<Value> = s
                        .credit_notes
                        .values()
                        .cloned()
                        .map(|mut cn| {
                            if s.omit_list_line_items
                                && let Some(obj) = cn.as_object_mut()
                            {
                                obj.insert("LineItems".into(), json!([]));
                            }
                            cn
                        })
                        .collect();
                    (StatusCode::OK, Json(json!({ "CreditNotes": list })))
                })
                .post(
                    |State(st): State<Arc<Mutex<FakeXeroState>>>,
                     headers: HeaderMap,
                     Json(body): Json<Value>| async move {
                        let mut s = st.lock().unwrap();
                        let idem = headers
                            .get("idempotency-key")
                            .and_then(|v| v.to_str().ok())
                            .map(str::to_owned);
                        if let Some(k) = &idem {
                            s.seen_idem_keys.push(("creditnote".into(), k.clone()));
                            if let Some(cached) = s.idem_cache.get(k).cloned() {
                                return (StatusCode::OK, Json(cached));
                            }
                        }
                        s.post_cn_calls += 1;
                        let mut cn = body["CreditNotes"][0].clone();
                        // Real Xero behavior (xero_accounting.yaml): Reference is ACCRECCREDIT-only
                        // and is never stored on ACCPAYCREDIT vendor credits.
                        if cn.get("Type").and_then(Value::as_str) == Some("ACCPAYCREDIT")
                            && let Some(obj) = cn.as_object_mut()
                        {
                            obj.remove("Reference");
                        }
                        let id = s.next_uuid();
                        let total: f64 = cn["LineItems"]
                            .as_array()
                            .map(|ls| {
                                ls.iter()
                                    .filter_map(|l| l.get("UnitAmount").and_then(Value::as_f64))
                                    .sum()
                            })
                            .unwrap_or(0.0);
                        cn["CreditNoteID"] = json!(id);
                        cn["Total"] = json!((total * 100.0).round() / 100.0);
                        cn["DateString"] = cn["Date"].clone();
                        cn["Allocations"] = json!([]);
                        s.credit_notes.insert(id, cn.clone());
                        let resp = json!({ "CreditNotes": [cn] });
                        if let Some(k) = idem {
                            s.idem_cache.insert(k, resp.clone());
                        }
                        if s.fail_after_cn_create {
                            s.fail_after_cn_create = false;
                            return (StatusCode::SERVICE_UNAVAILABLE, Json(json!({})));
                        }
                        (StatusCode::OK, Json(resp))
                    },
                ),
            )
            .route(
                "/api.xro/2.0/CreditNotes/{id}",
                get(
                    |State(st): State<Arc<Mutex<FakeXeroState>>>, Path(id): Path<String>| async move {
                        let s = st.lock().unwrap();
                        match s.credit_notes.get(&id) {
                            Some(cn) => (StatusCode::OK, Json(json!({ "CreditNotes": [cn] }))),
                            None => (StatusCode::NOT_FOUND, Json(json!({}))),
                        }
                    },
                )
                .post(
                    |State(st): State<Arc<Mutex<FakeXeroState>>>,
                     Path(id): Path<String>,
                     Json(body): Json<Value>| async move {
                        let mut s = st.lock().unwrap();
                        let Some(cn) = s.credit_notes.get_mut(&id) else {
                            return (StatusCode::NOT_FOUND, Json(json!({})));
                        };
                        if let Some(status) = body["CreditNotes"][0].get("Status") {
                            cn["Status"] = status.clone();
                        }
                        (StatusCode::OK, Json(json!({ "CreditNotes": [cn.clone()] })))
                    },
                ),
            )
            .route(
                "/api.xro/2.0/CreditNotes/{id}/Allocations",
                put(
                    |State(st): State<Arc<Mutex<FakeXeroState>>>,
                     Path(id): Path<String>,
                     Json(body): Json<Value>| async move {
                        let mut s = st.lock().unwrap();
                        let alloc_id = s.next_uuid();
                        let mut alloc = body["Allocations"][0].clone();
                        alloc["AllocationID"] = json!(alloc_id);
                        let Some(cn) = s.credit_notes.get_mut(&id) else {
                            return (StatusCode::NOT_FOUND, Json(json!({})));
                        };
                        cn["Allocations"]
                            .as_array_mut()
                            .unwrap()
                            .push(alloc.clone());
                        (StatusCode::OK, Json(json!({ "Allocations": [alloc] })))
                    },
                ),
            )
            .route(
                "/api.xro/2.0/CreditNotes/{id}/Allocations/{alloc}",
                delete(
                    |State(st): State<Arc<Mutex<FakeXeroState>>>,
                     Path((id, alloc)): Path<(String, String)>| async move {
                        let mut s = st.lock().unwrap();
                        let Some(cn) = s.credit_notes.get_mut(&id) else {
                            return StatusCode::NOT_FOUND;
                        };
                        if let Some(arr) = cn["Allocations"].as_array_mut() {
                            arr.retain(|a| a["AllocationID"].as_str() != Some(alloc.as_str()));
                        }
                        StatusCode::NO_CONTENT
                    },
                ),
            )
            .with_state(state);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (format!("http://{addr}"), handle)
    }

    #[tokio::test]
    async fn oauth_multi_tenant_discovery_pkce_refresh_and_redaction() {
        let state = Arc::new(Mutex::new(FakeXeroState::default()));
        let (origin, handle) = spawn_fake(state.clone()).await;
        let oauth = XeroOAuth::sandbox_at(
            &origin,
            "xero-cid",
            "xero-secret",
            "https://app.payvy.example/settings/ledger",
        )
        .unwrap();

        assert!(oauth.uses_pkce());
        let url = oauth.authorize_url("st-1", Some("challenge-xyz")).unwrap();
        assert!(url.contains("code_challenge=challenge-xyz"));
        assert!(url.contains("code_challenge_method=S256"));
        assert!(oauth.authorize_url("st-1", None).is_err());

        let (tokens, entities) = oauth
            .exchange_code(
                "code-1",
                "https://app.payvy.example/settings/ledger",
                Some("verifier-abc"),
                None,
            )
            .await
            .unwrap();
        assert_eq!(tokens.access_token, "xero-access-1");
        assert_eq!(tokens.refresh_token.as_deref(), Some("xero-refresh-1"));
        assert_eq!(entities.len(), 2);
        assert_eq!(entities[0].entity_id, TENANT_A);
        assert_eq!(entities[0].currency, "AUD");
        assert_eq!(entities[1].entity_id, TENANT_B);
        assert_eq!(entities[1].currency, "GBP");

        let refreshed = oauth.refresh("xero-refresh-1").await.unwrap();
        assert_eq!(
            refreshed.refresh_token.as_deref(),
            Some("xero-rotated-refresh")
        );

        let probed = oauth
            .probe("xero-refreshed-access", TENANT_B)
            .await
            .unwrap();
        assert_eq!(probed.entity_name, "Beta Ltd");
        assert_eq!(probed.currency, "GBP");

        oauth.revoke("xero-rotated-refresh").await.unwrap();
        assert_eq!(state.lock().unwrap().revoked, vec!["xero-rotated-refresh"]);

        // 429 rate-limit honors Retry-After without leaking upstream prose.
        state.lock().unwrap().token_status = Some((
            StatusCode::TOO_MANY_REQUESTS,
            json!({ "error": "rate_limited", "error_description": "PRIVATE-XERO-DETAIL" }),
            Some(45),
        ));
        let err = match oauth.refresh("tok").await {
            Ok(_) => panic!("expected rate limit"),
            Err(e) => e,
        };
        assert_eq!(
            err,
            OAuthError::RateLimited {
                retry_after_seconds: Some(45)
            }
        );
        assert!(!err.to_string().contains("PRIVATE-XERO-DETAIL"));

        handle.abort();
    }

    #[tokio::test]
    async fn catalog_reads_accounts_archived_suppliers_tracking_and_lock_date() {
        let state = Arc::new(Mutex::new(FakeXeroState::default()));
        let (origin, handle) = spawn_fake(state.clone()).await;
        let oauth = XeroOAuth::sandbox_at(
            &origin,
            "xero-cid",
            "xero-secret",
            "https://app.payvy.example/settings/ledger",
        )
        .unwrap()
        .with_page_size(1);
        let xero = oauth.build_ledger("xero-access-1", TENANT_A).unwrap();
        let cat = xero.catalog().await.unwrap();

        assert_eq!(cat.entity_name.as_deref(), Some("Alpha Pty Ltd"));
        assert_eq!(cat.home_currency.as_deref(), Some("AUD"));
        assert_eq!(cat.accounts.len(), 5);
        assert_eq!(cat.accounts[0].account_type, "bank");
        assert_eq!(cat.accounts[1].account_type, "credit_card");
        assert_eq!(cat.accounts[2].account_type, "expense");
        assert_eq!(cat.accounts[3].account_type, "cogs");
        assert!(!cat.accounts[4].active);

        // Both active and archived suppliers arrive across paginated reads.
        assert_eq!(cat.vendors.len(), 2);
        assert_eq!(cat.vendors[0].name, "Allied Waste");
        assert_eq!(
            cat.vendors[0].default_expense_account_id.as_deref(),
            Some("400")
        );
        assert!(!cat.vendors[0].archived);
        assert!(cat.vendors[1].archived);

        assert_eq!(cat.segments.len(), 2);
        assert!(cat.segments[0].active);
        assert!(!cat.segments[1].active);

        // PeriodLockDate (/Date(1798675200000+0000)/ = 2026-12-31) > EndOfYearLockDate (2025-12-31).
        assert_eq!(cat.periods.len(), 1);
        assert_eq!(cat.periods[0].id, "xero_lock_date");
        assert_eq!(
            cat.periods[0].end,
            NaiveDate::from_ymd_opt(2026, 12, 31).unwrap()
        );
        assert_eq!(cat.periods[0].status, "locked");

        handle.abort();
    }

    #[tokio::test]
    async fn posting_idempotency_lookup_recovery_credits_attachments_and_voids() {
        let state = Arc::new(Mutex::new(FakeXeroState::default()));
        let (origin, handle) = spawn_fake(state.clone()).await;
        let xero = Xero::sandbox_at(&origin, TENANT_A, "xero-access-1").unwrap();

        // 1. Bill create + unclear-answer 503 recovery -> adopts without creating a second bill.
        state.lock().unwrap().fail_after_invoice_create = true;
        let bill_body = BillBody {
            external_key: "payvy:bill:11111111-1111-1111-1111-111111111111".into(),
            post_date: None,
            ap_account_id: None,
            service_period: None,
            vendor_external_id: SUPPLIER_1.into(),
            subsidiary_id: TENANT_A.into(),
            invoice_number: "INV-XERO-1".into(),
            invoice_date: "2027-01-15".into(),
            due_date: Some("2027-02-15".into()),
            memo: "Hauling".into(),
            currency: "AUD".into(),
            lines: vec![crate::BillLineBody {
                segment_ids: vec![],
                account_id: "400".into(),
                amount: "250.00".into(),
                memo: "Hauling".into(),
                department_id: None,
                class_id: None,
                location_id: None,
            }],
        };
        let posted_bill = xero.post_bill(&bill_body).await.unwrap();
        assert_eq!(state.lock().unwrap().post_invoice_calls, 1);
        assert!(Uuid::parse_str(&state.lock().unwrap().seen_idem_keys[0].1).is_ok());

        // Repeat adopts via lookup with zero extra POST.
        let replay = xero.post_bill(&bill_body).await.unwrap();
        assert_eq!(replay.external_id, posted_bill.external_id);
        assert_eq!(state.lock().unwrap().post_invoice_calls, 1);

        // Mutated bill with same key refuses as Conflict.
        let mut mutated = bill_body.clone();
        mutated.lines[0].amount = "999.00".into();
        let conflict = xero.post_bill(&mutated).await.unwrap_err();
        assert_eq!(conflict.code, Code::Conflict);
        assert!(!conflict.write_link);

        // ValidationException mapping: duplicate invoice & lock date never echo raw Xero text.
        state.lock().unwrap().api_status = Some((
            StatusCode::BAD_REQUEST,
            json!({
                "Elements": [{ "ValidationErrors": [{ "Message": "Invoice # must be unique. SECRET-XERO" }] }]
            }),
            None,
        ));
        let mut bill2 = bill_body.clone();
        bill2.external_key = "payvy:bill:22222222-2222-2222-2222-222222222222".into();
        let dup_err = xero.post_bill(&bill2).await.unwrap_err();
        assert_eq!(dup_err.code, Code::DuplicateInvoice);
        assert!(!dup_err.detail.contains("SECRET-XERO"));

        state.lock().unwrap().api_status = Some((
            StatusCode::BAD_REQUEST,
            json!({
                "Elements": [{ "ValidationErrors": [{ "Message": "Transaction date is before Lock Date SECRET-LOCK" }] }]
            }),
            None,
        ));
        let lock_err = xero.post_bill(&bill2).await.unwrap_err();
        assert_eq!(lock_err.code, Code::PeriodClosed);
        assert!(!lock_err.detail.contains("SECRET-LOCK"));

        // 2. Payment with unclear-answer 500 recovery.
        state.lock().unwrap().fail_after_payment_create = true;
        let pay_body = PaymentBody {
            external_key: "payvy:payment:33333333-3333-3333-3333-333333333333".into(),
            bill_external_id: posted_bill.external_id.clone(),
            vendor_external_id: SUPPLIER_1.into(),
            subsidiary_id: TENANT_A.into(),
            account_id: "090".into(),
            ap_account_id: None,
            bank_account_type: Some("bank".into()),
            tran_date: "2027-01-18".into(),
            memo: "ach".into(),
            currency: "AUD".into(),
            amount: "200.00".into(),
        };
        let posted_pay = xero.post_payment(&pay_body).await.unwrap();
        assert_eq!(state.lock().unwrap().put_payment_calls, 1);
        assert_eq!(
            xero.post_payment(&pay_body).await.unwrap().external_id,
            posted_pay.external_id
        );
        assert_eq!(state.lock().unwrap().put_payment_calls, 1);

        // 3. Attachment with unclear-answer recovery, idempotent replay, and conflict.
        state.lock().unwrap().fail_after_upload = true;
        let att_id = xero
            .attach_file(&posted_bill.external_id, "invoice.pdf", b"%PDF-1.7 xero")
            .await
            .unwrap();
        assert_eq!(state.lock().unwrap().upload_calls, 1);
        assert_eq!(
            xero.attach_file(&posted_bill.external_id, "invoice.pdf", b"%PDF-1.7 xero")
                .await
                .unwrap(),
            att_id
        );
        assert_eq!(state.lock().unwrap().upload_calls, 1);
        assert_eq!(
            xero.attach_file(
                &posted_bill.external_id,
                "invoice.pdf",
                b"%PDF-1.7 DIFFERENT-SIZE"
            )
            .await
            .unwrap_err()
            .code,
            Code::Conflict
        );

        // 4. Credit adjustment (CreditNote + Allocation) with unclear-answer recovery + void.
        state.lock().unwrap().fail_after_cn_create = true;
        let adj = CreditAdjustment {
            external_key: "payvy:bill-credit:11111111-1111-1111-1111-111111111111:1".into(),
            bill_external_id: posted_bill.external_id.clone(),
            paid_on: NaiveDate::from_ymd_opt(2027, 1, 18).unwrap(),
            credits: vec![crate::CreditLine {
                credit_id: Uuid::nil(),
                credit_number: "CN-1".into(),
                amount_cents: 5_000,
            }],
        };
        let posted_adj = xero.post_credit_adjustment(&adj).await.unwrap();
        assert!(posted_adj.external_id.starts_with("cn:"));
        assert!(posted_adj.external_id.contains("|alloc:"));
        assert_eq!(state.lock().unwrap().post_cn_calls, 1);

        // Void credit adjustment -> delete payment -> void bill (all idempotent on repeat).
        xero.void_credit_adjustment(&posted_adj.external_id)
            .await
            .unwrap();
        xero.void_credit_adjustment(&posted_adj.external_id)
            .await
            .unwrap();
        xero.void_payment(&posted_pay.external_id).await.unwrap();
        xero.void_payment(&posted_pay.external_id).await.unwrap();
        xero.void_bill(&posted_bill.external_id).await.unwrap();
        xero.void_bill(&posted_bill.external_id).await.unwrap();

        handle.abort();
    }

    #[tokio::test]
    async fn retry_after_idempotency_window_expires_adopts_existing_bill_and_credit_without_reference()
     {
        let state = Arc::new(Mutex::new(FakeXeroState::default()));
        let (origin, handle) = spawn_fake(state.clone()).await;
        let xero = Xero::sandbox_at(&origin, TENANT_A, "xero-access-1").unwrap();

        let bill_body = BillBody {
            external_key: "payvy:bill:55555555-5555-5555-5555-555555555555".into(),
            post_date: None,
            ap_account_id: None,
            service_period: None,
            vendor_external_id: SUPPLIER_1.into(),
            subsidiary_id: TENANT_A.into(),
            invoice_number: "INV-POST-WINDOW-1".into(),
            invoice_date: "2027-01-15".into(),
            due_date: Some("2027-02-15".into()),
            memo: "Crusher parts".into(),
            currency: "AUD".into(),
            lines: vec![crate::BillLineBody {
                segment_ids: vec![],
                account_id: "400".into(),
                amount: "320.00".into(),
                memo: "Crusher parts".into(),
                department_id: None,
                class_id: None,
                location_id: None,
            }],
        };

        // 1. Initial post succeeds; verify Xero stored NO Reference and DID store marker in LineItems[0].Description.
        let posted = xero.post_bill(&bill_body).await.unwrap();
        {
            let s = state.lock().unwrap();
            let stored = &s.invoices[&posted.external_id];
            assert!(
                stored.get("Reference").is_none(),
                "ACCPAY invoice must not rely on Reference"
            );
            assert!(
                stored["LineItems"][0]["Description"]
                    .as_str()
                    .unwrap()
                    .starts_with("[payvy:bill:55555555-5555-5555-5555-555555555555]")
            );
        }

        // 2. Expire Xero's Idempotency-Key cache AND simulate summary list rows without LineItems:
        // retry must fetch full invoice, match line-description marker, and NOT issue a second POST.
        {
            let mut s = state.lock().unwrap();
            s.idem_cache.clear();
            s.omit_list_line_items = true;
        }
        let after_window = xero.post_bill(&bill_body).await.unwrap();
        assert_eq!(after_window.external_id, posted.external_id);
        assert_eq!(state.lock().unwrap().post_invoice_calls, 1);

        // 3. Even if someone stripped the [payvy:...] marker from LineItems[0].Description after
        // the idempotency window expired, the natural key (Contact + InvoiceNumber + Date + Currency + Total)
        // still finds and adopts the existing bill without creating a duplicate.
        {
            let mut s = state.lock().unwrap();
            s.idem_cache.clear();
            let stored = s.invoices.get_mut(&posted.external_id).unwrap();
            stored["LineItems"][0]["Description"] = json!("Crusher parts (edited by bookkeeper)");
        }
        let natural_adopted = xero.post_bill(&bill_body).await.unwrap();
        assert_eq!(natural_adopted.external_id, posted.external_id);
        assert_eq!(state.lock().unwrap().post_invoice_calls, 1);

        // 4. Same post-idempotency-window check for ACCPAYCREDIT credit notes (Reference dropped).
        let adj = CreditAdjustment {
            external_key: "payvy:bill-credit:55555555-5555-5555-5555-555555555555:1".into(),
            bill_external_id: posted.external_id.clone(),
            paid_on: NaiveDate::from_ymd_opt(2027, 1, 18).unwrap(),
            credits: vec![crate::CreditLine {
                credit_id: Uuid::nil(),
                credit_number: "CN-POST-WINDOW-1".into(),
                amount_cents: 4_000,
            }],
        };
        let posted_cn = xero.post_credit_adjustment(&adj).await.unwrap();
        assert_eq!(state.lock().unwrap().post_cn_calls, 1);
        {
            let s = state.lock().unwrap();
            let cn = s.credit_notes.values().next().unwrap();
            assert!(
                cn.get("Reference").is_none(),
                "ACCPAYCREDIT must not rely on Reference"
            );
            assert!(
                cn["LineItems"][0]["Description"]
                    .as_str()
                    .unwrap()
                    .starts_with("[payvy:bill-credit:55555555-5555-5555-5555-555555555555:1]")
            );
        }

        // Expire idempotency cache and retry: adopts existing CreditNote + Allocation with zero second POST.
        state.lock().unwrap().idem_cache.clear();
        let after_window_cn = xero.post_credit_adjustment(&adj).await.unwrap();
        assert_eq!(after_window_cn.external_id, posted_cn.external_id);
        assert_eq!(state.lock().unwrap().post_cn_calls, 1);

        // Strip marker from CreditNote line description: natural key (Contact + CreditNoteNumber + Date + Total) still adopts!
        {
            let mut s = state.lock().unwrap();
            s.idem_cache.clear();
            let cn = s.credit_notes.values_mut().next().unwrap();
            cn["LineItems"][0]["Description"] = json!("CN-POST-WINDOW-1");
        }
        let natural_cn = xero.post_credit_adjustment(&adj).await.unwrap();
        assert_eq!(natural_cn.external_id, posted_cn.external_id);
        assert_eq!(state.lock().unwrap().post_cn_calls, 1);

        handle.abort();
    }

    #[test]
    fn tenant_id_and_sandbox_origin_fail_closed() {
        assert!(Xero::new("not-a-uuid", "tok").is_err());
        assert!(Xero::new("../evil", "tok").is_err());
        assert!(Xero::sandbox_at("https://evil.example", TENANT_A, "tok").is_err());
        assert!(
            parse_xero_date("/Date(1798675200000+0000)/") == NaiveDate::from_ymd_opt(2026, 12, 31)
        );
        assert!(parse_xero_date("2026-12-31T00:00:00") == NaiveDate::from_ymd_opt(2026, 12, 31));
    }
}
