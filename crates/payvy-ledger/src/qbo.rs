//! QuickBooks Online OAuth 2.0 client, catalog sync (#276), and posting adapter (#277).
//!
//! Credentials are installed as sensitive HTTP headers and neither `QboOAuth`
//! nor `Qbo` implements `Debug` or `Serialize`. Raw Intuit error prose never
//! enters Payvy errors or history. Every mutating call sends a deterministic
//! `requestid`, and creates look up existing `[payvy:...]` records first so an
//! unclear response or crash never creates a second bill, payment, or credit.

use std::future::Future;
use std::pin::Pin;

use base64::Engine as _;
use chrono::NaiveDate;
use reqwest::{Client, Method, Url, header};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::oauth::{DiscoveredEntity, LedgerOAuthProvider, OAuthCall, OAuthError, OAuthTokens};
use crate::{
    BillBody, Capabilities, Catalog, CatalogAccount, CatalogPeriod, CatalogSegment, CatalogVendor,
    Code, CreditAdjustment, LEDGER_CALL_TIMEOUT, Ledger, LedgerError, PaymentBody, Posted,
    Provider, body_hash, cents_to_amount,
};

type Call<'a, T> = Pin<Box<dyn Future<Output = Result<T, LedgerError>> + Send + 'a>>;

const SCOPE: &str = "com.intuit.quickbooks.accounting";
const MINOR_VERSION: &str = "75";
const AUTHORIZE_URL: &str = "https://appcenter.intuit.com/connect/oauth2";
const TOKEN_URL: &str = "https://oauth.platform.intuit.com/oauth2/v1/tokens/bearer";
const REVOKE_URL: &str = "https://developer.api.intuit.com/v2/oauth2/tokens/revoke";
const PROD_API_ORIGIN: &str = "https://quickbooks.api.intuit.com";
const SANDBOX_API_ORIGIN: &str = "https://sandbox-quickbooks.api.intuit.com";

const MAX_TOKEN_BYTES: usize = 65_536;
const MAX_WRITE_BYTES: usize = 262_144;
const MAX_READ_BYTES: usize = 4 * 1024 * 1024;
const MAX_ATTACH_BYTES: usize = 20 * 1024 * 1024;
const DEFAULT_PAGE_SIZE: usize = 200;
const MAX_PAGES: usize = 500;
const STALE_TOKEN_ATTEMPTS: usize = 3;
const QBO_DOC_NUMBER_MAX: usize = 21;
const QBO_NOTE_MAX: usize = 4000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QboEnvironment {
    Sandbox,
    Production,
}

impl QboEnvironment {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Sandbox => "sandbox",
            Self::Production => "production",
        }
    }

    pub fn api_origin(self) -> &'static str {
        match self {
            Self::Sandbox => SANDBOX_API_ORIGIN,
            Self::Production => PROD_API_ORIGIN,
        }
    }
}

fn validate_realm_id(realm_id: &str) -> Result<&str, &'static str> {
    let trimmed = realm_id.trim();
    if trimmed.is_empty() || trimmed.len() > 32 || !trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return Err("QuickBooks company realm ID must be a numeric identifier");
    }
    Ok(trimmed)
}

fn validate_redirect_uri(raw: &str) -> Result<Url, OAuthError> {
    let url = Url::parse(raw.trim())
        .map_err(|_| OAuthError::InvalidConfig("PAYVY_QBO_REDIRECT_URI must be a valid URL"))?;
    let loopback_http = cfg!(any(test, debug_assertions))
        && url.scheme() == "http"
        && matches!(url.host_str(), Some("127.0.0.1" | "localhost"));
    if (url.scheme() != "https" && !loopback_http)
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
    {
        return Err(OAuthError::InvalidConfig(
            "PAYVY_QBO_REDIRECT_URI must be an HTTPS URL without credentials or a fragment",
        ));
    }
    Ok(url)
}

fn validate_loopback_origin(raw: &str) -> Result<Url, OAuthError> {
    if !cfg!(any(test, debug_assertions)) {
        return Err(OAuthError::InvalidConfig(
            "PAYVY_QBO_SANDBOX_URL is only allowed in debug builds",
        ));
    }
    let url = Url::parse(raw.trim()).map_err(|_| {
        OAuthError::InvalidConfig("PAYVY_QBO_SANDBOX_URL must be a valid loopback HTTP URL")
    })?;
    if url.scheme() != "http"
        || url.host_str() != Some("127.0.0.1")
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || url.path() != "/"
    {
        return Err(OAuthError::InvalidConfig(
            "PAYVY_QBO_SANDBOX_URL must be an http://127.0.0.1:<port> origin",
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
            "PAYVY_QBO_CLIENT_ID and PAYVY_QBO_CLIENT_SECRET are required",
        ));
    }
    let encoded =
        base64::engine::general_purpose::STANDARD.encode(format!("{client_id}:{client_secret}"));
    let mut val = header::HeaderValue::from_str(&format!("Basic {encoded}"))
        .map_err(|_| OAuthError::InvalidConfig("Invalid QuickBooks OAuth credentials"))?;
    val.set_sensitive(true);
    Ok(val)
}

fn http_client(headers: header::HeaderMap) -> Result<Client, OAuthError> {
    Client::builder()
        .default_headers(headers)
        .redirect(reqwest::redirect::Policy::none())
        .timeout(LEDGER_CALL_TIMEOUT)
        .build()
        .map_err(|_| OAuthError::InvalidConfig("Could not configure QuickBooks HTTP client"))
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

// ── QuickBooks Online OAuth 2.0 client ──────────────────────────────────────

/// Server-configured QuickBooks Online OAuth 2.0 provider. Intentionally omits
/// `Debug` and `Serialize` so `client_secret` cannot leak into logs.
pub struct QboOAuth {
    environment: QboEnvironment,
    client_id: String,
    redirect_uri: String,
    authorize_endpoint: Url,
    token_endpoint: Url,
    revoke_endpoint: Url,
    api_origin: Url,
    oauth_client: Client,
    page_size: usize,
}

impl QboOAuth {
    pub fn new(
        environment: QboEnvironment,
        client_id: impl Into<String>,
        client_secret: impl AsRef<str>,
        redirect_uri: impl Into<String>,
    ) -> Result<Self, OAuthError> {
        let client_id = client_id.into().trim().to_owned();
        let redirect_uri = redirect_uri.into().trim().to_owned();
        validate_redirect_uri(&redirect_uri)?;
        let mut headers = header::HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            basic_auth_header(&client_id, client_secret.as_ref().trim())?,
        );
        headers.insert(
            header::ACCEPT,
            header::HeaderValue::from_static("application/json"),
        );
        let oauth_client = http_client(headers)?;
        Ok(Self {
            environment,
            client_id,
            redirect_uri,
            authorize_endpoint: Url::parse(AUTHORIZE_URL).expect("fixed Intuit authorize URL"),
            token_endpoint: Url::parse(TOKEN_URL).expect("fixed Intuit token URL"),
            revoke_endpoint: Url::parse(REVOKE_URL).expect("fixed Intuit revoke URL"),
            api_origin: Url::parse(environment.api_origin()).expect("fixed Intuit API origin"),
            oauth_client,
            page_size: DEFAULT_PAGE_SIZE,
        })
    }

    /// Loopback HTTP fake override for sandbox development and offline tests.
    /// Refused in release builds and for any non-`127.0.0.1` origin.
    pub fn sandbox_at(
        origin: &str,
        client_id: impl Into<String>,
        client_secret: impl AsRef<str>,
        redirect_uri: impl Into<String>,
    ) -> Result<Self, OAuthError> {
        let base = validate_loopback_origin(origin)?;
        let mut built = Self::new(
            QboEnvironment::Sandbox,
            client_id,
            client_secret,
            redirect_uri,
        )?;
        built.authorize_endpoint = base
            .join("/connect/oauth2")
            .map_err(|_| OAuthError::InvalidConfig("Invalid sandbox authorize URL"))?;
        built.token_endpoint = base
            .join("/oauth2/v1/tokens/bearer")
            .map_err(|_| OAuthError::InvalidConfig("Invalid sandbox token URL"))?;
        built.revoke_endpoint = base
            .join("/v2/oauth2/tokens/revoke")
            .map_err(|_| OAuthError::InvalidConfig("Invalid sandbox revoke URL"))?;
        built.api_origin = base;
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
        let refresh_token_expires_in = body
            .get("x_refresh_token_expires_in")
            .or_else(|| body.get("refresh_token_expires_in"))
            .and_then(Value::as_u64)
            .filter(|v| *v > 0);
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
            refresh_token_expires_in,
            scope,
        })
    }

    fn qbo_for(&self, access_token: &str, realm_id: &str) -> Result<Qbo, LedgerError> {
        Qbo::from_origin(
            self.api_origin.clone(),
            realm_id,
            access_token,
            self.page_size,
        )
    }

    async fn discover_entity(
        &self,
        access_token: &str,
        realm_id: &str,
    ) -> Result<DiscoveredEntity, OAuthError> {
        let realm = validate_realm_id(realm_id).map_err(|_| OAuthError::InvalidResponse)?;
        let api = self
            .qbo_for(access_token, realm)
            .map_err(|_| OAuthError::InvalidResponse)?;
        let info = api
            .read_company_info()
            .await
            .map_err(ledger_to_oauth_error)?;
        let prefs = api
            .read_preferences()
            .await
            .map_err(ledger_to_oauth_error)?;
        let entity_name = info
            .entity_name
            .unwrap_or_else(|| format!("QuickBooks company {realm}"));
        let currency = prefs
            .home_currency
            .or(info.fallback_currency)
            .unwrap_or_else(|| "USD".into());
        Ok(DiscoveredEntity {
            entity_id: realm.to_owned(),
            entity_name,
            currency,
        })
    }
}

impl LedgerOAuthProvider for QboOAuth {
    fn provider(&self) -> Provider {
        Provider::Qbo
    }

    fn environment(&self) -> &'static str {
        self.environment.as_str()
    }

    fn client_id(&self) -> &str {
        &self.client_id
    }

    fn redirect_uri(&self) -> &str {
        &self.redirect_uri
    }

    fn uses_pkce(&self) -> bool {
        false
    }

    fn authorize_url(
        &self,
        state: &str,
        _pkce_challenge: Option<&str>,
    ) -> Result<String, OAuthError> {
        let mut url = self.authorize_endpoint.clone();
        url.query_pairs_mut()
            .append_pair("client_id", &self.client_id)
            .append_pair("response_type", "code")
            .append_pair("scope", SCOPE)
            .append_pair("redirect_uri", &self.redirect_uri)
            .append_pair("state", state);
        Ok(url.into())
    }

    fn exchange_code<'a>(
        &'a self,
        code: &'a str,
        redirect_uri: &'a str,
        _pkce_verifier: Option<&'a str>,
        realm_id: Option<&'a str>,
    ) -> OAuthCall<'a, (OAuthTokens, Vec<DiscoveredEntity>)> {
        Box::pin(async move {
            let realm = realm_id
                .and_then(|r| validate_realm_id(r).ok())
                .ok_or(OAuthError::InvalidResponse)?;
            let tokens = self
                .token_request(&[
                    ("grant_type", "authorization_code"),
                    ("code", code),
                    ("redirect_uri", redirect_uri),
                ])
                .await?;
            let entity = self.discover_entity(&tokens.access_token, realm).await?;
            Ok((tokens, vec![entity]))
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
        Box::pin(async move { self.discover_entity(access_token, entity_id).await })
    }

    fn revoke<'a>(&'a self, refresh_token: &'a str) -> OAuthCall<'a, ()> {
        Box::pin(async move {
            let mut response = self
                .oauth_client
                .post(self.revoke_endpoint.clone())
                .json(&json!({ "token": refresh_token }))
                .send()
                .await
                .map_err(|_| OAuthError::Unavailable)?;
            let status = response.status();
            let retry_after = retry_after_seconds(response.headers());
            let bytes = read_bounded(&mut response, MAX_WRITE_BYTES)
                .await
                .map_err(|_| OAuthError::Unavailable)?;
            if status.is_redirection() {
                return Err(OAuthError::InvalidResponse);
            }
            if !status.is_success() {
                let parsed = serde_json::from_slice::<Value>(&bytes).ok();
                return Err(map_oauth_error(
                    status.as_u16(),
                    parsed.as_ref(),
                    retry_after,
                ));
            }
            Ok(())
        })
    }

    fn build_ledger(
        &self,
        access_token: &str,
        entity_id: &str,
    ) -> Result<Box<dyn Ledger>, LedgerError> {
        Ok(Box::new(self.qbo_for(access_token, entity_id)?))
    }
}

fn map_oauth_error(status: u16, body: Option<&Value>, retry_after: Option<u64>) -> OAuthError {
    if status == 401 {
        return OAuthError::Unauthorized;
    }
    if status == 429 {
        return OAuthError::RateLimited {
            retry_after_seconds: retry_after,
        };
    }
    if status == 400 || status == 403 {
        let code = body.and_then(|v| v.get("error")).and_then(Value::as_str);
        if matches!(
            code,
            Some("invalid_grant" | "invalid_client" | "unauthorized_client")
        ) {
            return OAuthError::InvalidGrant;
        }
        return OAuthError::InvalidGrant;
    }
    if status >= 500 {
        return OAuthError::Unavailable;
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

// ── QuickBooks Online Accounting API adapter (read-only in #276) ────────────

/// Authenticated QuickBooks Online accounting client for one company (`realmId`).
/// Deliberately omits `Debug` and `Serialize`.
pub struct Qbo {
    client: Client,
    api_origin: Url,
    realm_id: String,
    page_size: usize,
}

struct CompanyInfoMeta {
    entity_name: Option<String>,
    fallback_currency: Option<String>,
}

struct PreferencesMeta {
    home_currency: Option<String>,
    closing_date: Option<NaiveDate>,
    department_label: String,
}

impl Qbo {
    pub fn new(
        environment: QboEnvironment,
        realm_id: &str,
        access_token: &str,
    ) -> Result<Self, LedgerError> {
        let origin = Url::parse(environment.api_origin()).expect("fixed Intuit API origin");
        Self::from_origin(origin, realm_id, access_token, DEFAULT_PAGE_SIZE)
    }

    pub fn sandbox_at(
        origin: &str,
        realm_id: &str,
        access_token: &str,
    ) -> Result<Self, LedgerError> {
        let url = validate_loopback_origin(origin)
            .map_err(|e| LedgerError::new(Code::MissingField, e.to_string()))?;
        Self::from_origin(url, realm_id, access_token, DEFAULT_PAGE_SIZE)
    }

    fn from_origin(
        api_origin: Url,
        realm_id: &str,
        access_token: &str,
        page_size: usize,
    ) -> Result<Self, LedgerError> {
        let realm =
            validate_realm_id(realm_id).map_err(|msg| LedgerError::new(Code::MissingField, msg))?;
        let token = access_token.trim();
        if token.is_empty() {
            return Err(LedgerError::new(
                Code::NeedsAuth,
                "QuickBooks Online access token is missing",
            ));
        }
        let mut headers = header::HeaderMap::new();
        let mut auth = header::HeaderValue::from_str(&format!("Bearer {token}"))
            .map_err(|_| LedgerError::new(Code::NeedsAuth, "Invalid QuickBooks access token"))?;
        auth.set_sensitive(true);
        headers.insert(header::AUTHORIZATION, auth);
        headers.insert(
            header::ACCEPT,
            header::HeaderValue::from_static("application/json"),
        );
        let client = Client::builder()
            .default_headers(headers)
            .redirect(reqwest::redirect::Policy::none())
            .timeout(LEDGER_CALL_TIMEOUT)
            .build()
            .map_err(|_| {
                LedgerError::new(Code::MissingField, "Could not configure QuickBooks client")
            })?;
        Ok(Self {
            client,
            api_origin,
            realm_id: realm.to_owned(),
            page_size: page_size.max(1),
        })
    }

    async fn get_json(&self, path: &str, query: &[(&str, &str)]) -> Result<Value, LedgerError> {
        self.get_json_raw(path, query)
            .await
            .map_err(QboApiError::into_ledger)
    }

    async fn get_json_raw(&self, path: &str, query: &[(&str, &str)]) -> Result<Value, QboApiError> {
        let url = self.build_url(path, query)?;
        let mut response = self
            .client
            .request(Method::GET, url)
            .send()
            .await
            .map_err(|e| QboApiError::Other(qbo_transport_error(e)))?;
        parse_qbo_response(&mut response, MAX_READ_BYTES).await
    }

    async fn post_json_raw(
        &self,
        path: &str,
        query: &[(&str, &str)],
        body: &Value,
    ) -> Result<Value, QboApiError> {
        let url = self.build_url(path, query)?;
        let mut response = self
            .client
            .request(Method::POST, url)
            .json(body)
            .send()
            .await
            .map_err(|e| QboApiError::Other(qbo_transport_error(e)))?;
        parse_qbo_response(&mut response, MAX_WRITE_BYTES).await
    }

    async fn post_multipart_raw(
        &self,
        path: &str,
        query: &[(&str, &str)],
        boundary: &str,
        body: Vec<u8>,
    ) -> Result<Value, QboApiError> {
        let url = self.build_url(path, query)?;
        let content_type = format!("multipart/form-data; boundary={boundary}");
        let mut response = self
            .client
            .request(Method::POST, url)
            .header(header::CONTENT_TYPE, content_type)
            .body(body)
            .send()
            .await
            .map_err(|e| QboApiError::Other(qbo_transport_error(e)))?;
        parse_qbo_response(&mut response, MAX_WRITE_BYTES).await
    }

    fn build_url(&self, path: &str, query: &[(&str, &str)]) -> Result<Url, QboApiError> {
        let mut url = self.api_origin.join(path).map_err(|_| {
            QboApiError::Other(LedgerError::new(
                Code::MissingField,
                "Invalid QuickBooks API path",
            ))
        })?;
        {
            let mut pairs = url.query_pairs_mut();
            for (k, v) in query {
                pairs.append_pair(k, v);
            }
            pairs.append_pair("minorversion", MINOR_VERSION);
        }
        Ok(url)
    }

    async fn query_where(
        &self,
        entity: &str,
        where_clause: &str,
    ) -> Result<Vec<Value>, LedgerError> {
        let path = format!("/v3/company/{}/query", self.realm_id);
        let mut out = Vec::new();
        for page in 0..MAX_PAGES {
            let start = page * self.page_size + 1;
            let sql = format!(
                "SELECT * FROM {entity} WHERE {where_clause} ORDERBY Id STARTPOSITION {start} MAXRESULTS {}",
                self.page_size
            );
            let body = self.get_json(&path, &[("query", &sql)]).await?;
            let Some(resp) = body.get("QueryResponse").and_then(Value::as_object) else {
                return Err(LedgerError::new(
                    Code::Timeout,
                    "QuickBooks Online returned a query response without QueryResponse; try again",
                ));
            };
            let Some(rows) = resp.get(entity).and_then(Value::as_array) else {
                return Ok(out);
            };
            let count = rows.len();
            out.extend(rows.iter().cloned());
            if count < self.page_size {
                return Ok(out);
            }
        }
        Err(LedgerError::new(
            Code::Timeout,
            "QuickBooks Online returned more pages than Payvy supports in one sync",
        ))
    }

    async fn find_bill_by_key(
        &self,
        vendor_id: &str,
        txn_date: &str,
        external_key: &str,
        expected_total_scaled: i128,
    ) -> Result<Option<Posted>, LedgerError> {
        let where_clause = format!("VendorRef = '{vendor_id}' AND TxnDate = '{txn_date}'");
        let rows = self.query_where("Bill", &where_clause).await?;
        let marker = format!("[{external_key}]");
        for row in rows {
            if !note_has_marker(&row, &marker) {
                continue;
            }
            let id = required_id(&row, "Bill")?;
            let found_vendor = row.pointer("/VendorRef/value").and_then(Value::as_str);
            let found_date = row.get("TxnDate").and_then(Value::as_str);
            let found_total = row.get("TotalAmt").and_then(|v| value_to_scaled(v, 3));
            if found_vendor == Some(vendor_id)
                && found_date == Some(txn_date)
                && found_total == Some(expected_total_scaled)
            {
                return Ok(Some(Posted {
                    external_id: id,
                    external_key: external_key.to_owned(),
                }));
            }
            return Err(LedgerError::new(
                Code::Conflict,
                "QuickBooks Online already has a different bill for this Payvy key",
            )
            .keep_link());
        }
        Ok(None)
    }

    async fn find_bill_payment_by_key(
        &self,
        vendor_id: &str,
        tran_date: &str,
        marker_key: &str,
        expected_bill_id: &str,
        expected_total_scaled: i128,
        require_non_voided: bool,
    ) -> Result<Option<String>, LedgerError> {
        let where_clause = format!("VendorRef = '{vendor_id}' AND TxnDate = '{tran_date}'");
        let rows = self.query_where("BillPayment", &where_clause).await?;
        let marker = format!("[{marker_key}]");
        for row in rows {
            if !note_has_marker(&row, &marker) {
                continue;
            }
            if require_non_voided && is_voided_bill_payment(&row) {
                continue;
            }
            let id = required_id(&row, "BillPayment")?;
            let found_vendor = row.pointer("/VendorRef/value").and_then(Value::as_str);
            let found_date = row.get("TxnDate").and_then(Value::as_str);
            let found_total = row.get("TotalAmt").and_then(|v| value_to_scaled(v, 3));
            let links_bill = bill_payment_links_txn(&row, "Bill", expected_bill_id);
            if found_vendor == Some(vendor_id)
                && found_date == Some(tran_date)
                && found_total == Some(expected_total_scaled)
                && links_bill
            {
                return Ok(Some(id));
            }
            return Err(LedgerError::new(
                Code::Conflict,
                "QuickBooks Online already has a different payment for this Payvy key",
            )
            .keep_link());
        }
        Ok(None)
    }

    async fn find_vendor_credit_by_key(
        &self,
        vendor_id: &str,
        txn_date: &str,
        external_key: &str,
        expected_total_scaled: i128,
    ) -> Result<Option<String>, LedgerError> {
        let where_clause = format!("VendorRef = '{vendor_id}' AND TxnDate = '{txn_date}'");
        let rows = self.query_where("VendorCredit", &where_clause).await?;
        let marker = format!("[{external_key}]");
        for row in rows {
            if !note_has_marker(&row, &marker) {
                continue;
            }
            let id = required_id(&row, "VendorCredit")?;
            let found_vendor = row.pointer("/VendorRef/value").and_then(Value::as_str);
            let found_date = row.get("TxnDate").and_then(Value::as_str);
            let found_total = row.get("TotalAmt").and_then(|v| value_to_scaled(v, 3));
            if found_vendor == Some(vendor_id)
                && found_date == Some(txn_date)
                && found_total == Some(expected_total_scaled)
            {
                return Ok(Some(id));
            }
            return Err(LedgerError::new(
                Code::Conflict,
                "QuickBooks Online already has a different vendor credit for this Payvy key",
            )
            .keep_link());
        }
        Ok(None)
    }

    async fn find_attachable(
        &self,
        bill_external_id: &str,
        filename: &str,
        file_tag: &str,
    ) -> Result<Option<String>, LedgerError> {
        let where_clause = format!(
            "AttachableRef.EntityRef.Type = 'Bill' AND AttachableRef.EntityRef.Value = '{bill_external_id}'"
        );
        let rows = self.query_where("Attachable", &where_clause).await?;
        let expected_marker = format!("[{file_tag}]");
        for row in rows {
            if row.get("FileName").and_then(Value::as_str) != Some(filename) {
                continue;
            }
            let note = row.get("Note").and_then(Value::as_str).unwrap_or("");
            if note.contains(&expected_marker) {
                return Ok(Some(required_id(&row, "Attachable")?));
            }
            if note.contains("[payvy:file:") {
                return Err(LedgerError::new(
                    Code::Conflict,
                    format!(
                        "file {filename} was already attached to this QuickBooks bill with different bytes"
                    ),
                ));
            }
        }
        Ok(None)
    }

    async fn delete_entity_idempotent(
        &self,
        entity_path: &str,
        entity_key: &str,
        id: &str,
        kind_tag: &str,
    ) -> Result<(), LedgerError> {
        let get_path = format!("/v3/company/{}/{entity_path}/{id}", self.realm_id);
        let post_path = format!("/v3/company/{}/{entity_path}", self.realm_id);
        for _ in 0..STALE_TOKEN_ATTEMPTS {
            let current = match self.get_json_raw(&get_path, &[]).await {
                Ok(v) => v,
                Err(QboApiError::NotFound) => return Ok(()),
                Err(err) => return Err(err.into_ledger()),
            };
            let entity = current.get(entity_key).unwrap_or(&current);
            let sync_token = str_field(entity, "SyncToken").ok_or_else(|| {
                LedgerError::new(
                    Code::Timeout,
                    format!(
                        "QuickBooks Online returned a {entity_key} without a SyncToken; try again"
                    ),
                )
            })?;
            let req_id = qbo_request_id(kind_tag, &format!("{id}:{sync_token}"));
            let payload = json!({
                "Id": id,
                "SyncToken": sync_token,
            });
            match self
                .post_json_raw(
                    &post_path,
                    &[("operation", "delete"), ("requestid", &req_id)],
                    &payload,
                )
                .await
            {
                Ok(_) | Err(QboApiError::NotFound) => return Ok(()),
                Err(QboApiError::StaleObject) => continue,
                Err(err) => return Err(err.into_ledger()),
            }
        }
        Err(LedgerError::new(
            Code::Concurrency,
            format!(
                "QuickBooks Online reported a stale version while deleting {entity_key}; try again"
            ),
        ))
    }

    async fn read_company_info(&self) -> Result<CompanyInfoMeta, LedgerError> {
        let path = format!(
            "/v3/company/{}/companyinfo/{}",
            self.realm_id, self.realm_id
        );
        let body = self.get_json(&path, &[]).await?;
        let info = body.get("CompanyInfo").unwrap_or(&body);
        let entity_name = str_field(info, "CompanyName").or_else(|| str_field(info, "LegalName"));
        let fallback_currency = match str_field(info, "Country").as_deref() {
            Some("US") => Some("USD".into()),
            Some("CA") => Some("CAD".into()),
            Some("GB") => Some("GBP".into()),
            Some("AU") => Some("AUD".into()),
            _ => None,
        };
        Ok(CompanyInfoMeta {
            entity_name,
            fallback_currency,
        })
    }

    async fn read_preferences(&self) -> Result<PreferencesMeta, LedgerError> {
        let path = format!("/v3/company/{}/preferences", self.realm_id);
        let body = self.get_json(&path, &[]).await?;
        let prefs = body.get("Preferences").unwrap_or(&body);
        let home_currency = prefs
            .pointer("/CurrencyPrefs/HomeCurrency/value")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| s.len() == 3 && s.bytes().all(|b| b.is_ascii_alphabetic()))
            .map(str::to_ascii_uppercase);
        let closing_raw = prefs
            .pointer("/AccountingInfoPrefs/BookCloseDate")
            .or_else(|| prefs.pointer("/AccountingInfoPrefs/ClosingDate"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let closing_date = match closing_raw {
            Some(raw) => {
                // QBO may return YYYY-MM-DD or YYYY-MM-DDT00:00:00Z.
                let prefix = raw.get(..10).unwrap_or(raw);
                Some(NaiveDate::parse_from_str(prefix, "%Y-%m-%d").map_err(|_| {
                    LedgerError::new(
                        Code::Timeout,
                        "QuickBooks Online returned an unreadable closing date; try again",
                    )
                })?)
            }
            None => None,
        };
        let department_label = prefs
            .pointer("/AccountingInfoPrefs/DepartmentTerminology")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("Location")
            .to_owned();
        Ok(PreferencesMeta {
            home_currency,
            closing_date,
            department_label,
        })
    }

    async fn query_all(&self, entity: &str) -> Result<Vec<Value>, LedgerError> {
        self.query_where(entity, "Active IN (true, false)").await
    }
}

impl Ledger for Qbo {
    fn capabilities(&self) -> Capabilities {
        Provider::Qbo.capabilities()
    }

    fn catalog<'a>(&'a self) -> Call<'a, Catalog> {
        Box::pin(async move {
            let info = self.read_company_info().await?;
            let prefs = self.read_preferences().await?;
            let raw_accounts = self.query_all("Account").await?;
            let raw_vendors = self.query_all("Vendor").await?;
            let raw_classes = self.query_all("Class").await?;
            let raw_departments = self.query_all("Department").await?;

            let accounts = raw_accounts
                .iter()
                .map(map_account)
                .collect::<Result<Vec<_>, _>>()?;
            let vendors = raw_vendors
                .iter()
                .map(map_vendor)
                .collect::<Result<Vec<_>, _>>()?;
            let mut segments = Vec::with_capacity(raw_classes.len() + raw_departments.len());
            for row in &raw_classes {
                segments.push(map_segment(row, "class", "Class")?);
            }
            for row in &raw_departments {
                segments.push(map_segment(row, "department", &prefs.department_label)?);
            }

            let mut periods = Vec::new();
            if let Some(closing) = prefs.closing_date {
                periods.push(CatalogPeriod {
                    id: "qbo_closing_date".into(),
                    name: format!("Closed books through {closing}"),
                    start: NaiveDate::from_ymd_opt(1900, 1, 1).expect("valid start date"),
                    end: closing,
                    status: "closed".into(),
                });
            }

            Ok(Catalog {
                home_currency: prefs.home_currency.or(info.fallback_currency),
                entity_name: info.entity_name,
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
            let vendor_id = validate_qbo_id(&body.vendor_external_id, "vendor")?;
            let txn_date = validate_iso_date(
                body.post_date.as_deref().unwrap_or(&body.invoice_date),
                "bill date",
            )?;
            let due_date = match body.due_date.as_deref() {
                Some(d) => validate_iso_date(d, "due date")?,
                None => txn_date,
            };
            validate_currency_code(&body.currency)?;
            let ap_account = match body.ap_account_id.as_deref() {
                Some(id) => Some(validate_qbo_id(id, "AP account")?),
                None => None,
            };
            if body.lines.is_empty() {
                return Err(LedgerError::new(
                    Code::MissingField,
                    "A bill must have at least one line to post to QuickBooks Online",
                ));
            }
            // QBO DepartmentRef is transaction-level, never line-level. Refuse
            // conflicting line departments rather than silently dropping one.
            let mut header_department: Option<&str> = None;
            let mut qbo_lines = Vec::with_capacity(body.lines.len());
            let mut total_scaled: i128 = 0;
            for line in &body.lines {
                let account_id = validate_qbo_id(&line.account_id, "expense account")?;
                let scaled = parse_decimal_to_scaled(&line.amount, 3)?;
                total_scaled = total_scaled.checked_add(scaled).ok_or_else(|| {
                    LedgerError::new(
                        Code::MissingField,
                        "Bill line amounts exceed supported range",
                    )
                })?;
                if let Some(dept) = line.department_id.as_deref() {
                    let dept = validate_qbo_id(dept, "department")?;
                    match header_department {
                        None => header_department = Some(dept),
                        Some(existing) if existing == dept => {}
                        Some(_) => {
                            return Err(LedgerError::new(
                                Code::MissingField,
                                "QuickBooks Online supports only one department/location per bill",
                            ));
                        }
                    }
                }
                let mut detail = json!({
                    "AccountRef": { "value": account_id }
                });
                if let Some(class_id) = line.class_id.as_deref() {
                    let class_id = validate_qbo_id(class_id, "class")?;
                    detail["ClassRef"] = json!({ "value": class_id });
                }
                let mut qbo_line = json!({
                    "DetailType": "AccountBasedExpenseLineDetail",
                    "Amount": decimal_json_value(&line.amount)?,
                    "AccountBasedExpenseLineDetail": detail,
                });
                let desc = truncate_chars(line.memo.trim(), QBO_NOTE_MAX);
                if !desc.is_empty() {
                    qbo_line["Description"] = json!(desc);
                }
                qbo_lines.push(qbo_line);
            }
            if total_scaled <= 0 {
                return Err(LedgerError::new(
                    Code::MissingField,
                    "Bill total must be greater than zero",
                ));
            }

            // Lookup before create: never create a second Bill if a previous attempt
            // already landed in QuickBooks under this Payvy external key.
            if let Some(existing) = self
                .find_bill_by_key(vendor_id, txn_date, &body.external_key, total_scaled)
                .await?
            {
                return Ok(existing);
            }

            let mut payload = json!({
                "VendorRef": { "value": vendor_id },
                "TxnDate": txn_date,
                "DueDate": due_date,
                "PrivateNote": build_private_note(&body.external_key, &body.memo),
                "Line": qbo_lines,
            });
            if let Some(ap) = ap_account {
                payload["APAccountRef"] = json!({ "value": ap });
            }
            if let Some(doc_num) = sanitize_doc_number(&body.invoice_number) {
                payload["DocNumber"] = json!(doc_num);
            }
            if let Some(dept) = header_department {
                payload["DepartmentRef"] = json!({ "value": dept });
            }

            let req_id = qbo_request_id(
                "bill",
                &format!("{}:{}", body.external_key, body_hash(body)),
            );
            let path = format!("/v3/company/{}/bill", self.realm_id);
            let created = match self
                .post_json_raw(&path, &[("requestid", &req_id)], &payload)
                .await
            {
                Ok(val) => val,
                Err(err) => {
                    let ledger_err = err.into_ledger();
                    if ledger_err.code == Code::Timeout
                        && let Ok(Some(adopted)) = self
                            .find_bill_by_key(vendor_id, txn_date, &body.external_key, total_scaled)
                            .await
                    {
                        return Ok(adopted);
                    }
                    return Err(ledger_err);
                }
            };
            let bill = created.get("Bill").unwrap_or(&created);
            let external_id = required_id(bill, "Bill")?;
            Ok(Posted {
                external_id,
                external_key: body.external_key.clone(),
            })
        })
    }

    fn post_payment<'a>(&'a self, body: &'a PaymentBody) -> Call<'a, Posted> {
        Box::pin(async move {
            let vendor_id = validate_qbo_id(&body.vendor_external_id, "vendor")?;
            let bill_id = validate_qbo_id(&body.bill_external_id, "bill")?;
            let bank_account_id = validate_qbo_id(&body.account_id, "payment account")?;
            let tran_date = validate_iso_date(&body.tran_date, "payment date")?;
            validate_currency_code(&body.currency)?;
            let ap_account = match body.ap_account_id.as_deref() {
                Some(id) => Some(validate_qbo_id(id, "AP account")?),
                None => None,
            };
            let amount_scaled = parse_decimal_to_scaled(&body.amount, 3)?;
            if amount_scaled <= 0 {
                return Err(LedgerError::new(
                    Code::MissingField,
                    "Payment amount must be greater than zero",
                ));
            }
            let amount_json = decimal_json_value(&body.amount)?;
            let is_credit_card = match body.bank_account_type.as_deref() {
                Some("credit_card") => true,
                Some("bank") | None => false,
                Some(_) => {
                    return Err(LedgerError::new(
                        Code::PaymentUnmapped,
                        "Mapped QuickBooks payment account must be a Bank or Credit Card account",
                    ));
                }
            };

            // Lookup before create: never create a second BillPayment on retry.
            if let Some(existing_id) = self
                .find_bill_payment_by_key(
                    vendor_id,
                    tran_date,
                    &body.external_key,
                    bill_id,
                    amount_scaled,
                    true,
                )
                .await?
            {
                return Ok(Posted {
                    external_id: existing_id,
                    external_key: body.external_key.clone(),
                });
            }

            let mut payload = json!({
                "VendorRef": { "value": vendor_id },
                "TxnDate": tran_date,
                "TotalAmt": amount_json,
                "PrivateNote": build_private_note(&body.external_key, &body.memo),
                "Line": [{
                    "Amount": amount_json,
                    "LinkedTxn": [{
                        "TxnId": bill_id,
                        "TxnType": "Bill",
                    }]
                }]
            });
            if is_credit_card {
                payload["PayType"] = json!("CreditCard");
                payload["CreditCardPayment"] = json!({
                    "CCAccountRef": { "value": bank_account_id }
                });
            } else {
                payload["PayType"] = json!("Check");
                payload["CheckPayment"] = json!({
                    "BankAccountRef": { "value": bank_account_id }
                });
            }
            if let Some(ap) = ap_account {
                payload["APAccountRef"] = json!({ "value": ap });
            }

            let req_id = qbo_request_id(
                "payment",
                &format!("{}:{}", body.external_key, body_hash(body)),
            );
            let path = format!("/v3/company/{}/billpayment", self.realm_id);
            let created = match self
                .post_json_raw(&path, &[("requestid", &req_id)], &payload)
                .await
            {
                Ok(val) => val,
                Err(err) => {
                    let ledger_err = err.into_ledger();
                    if ledger_err.code == Code::Timeout
                        && let Ok(Some(adopted_id)) = self
                            .find_bill_payment_by_key(
                                vendor_id,
                                tran_date,
                                &body.external_key,
                                bill_id,
                                amount_scaled,
                                true,
                            )
                            .await
                    {
                        return Ok(Posted {
                            external_id: adopted_id,
                            external_key: body.external_key.clone(),
                        });
                    }
                    return Err(ledger_err);
                }
            };
            let bp = created.get("BillPayment").unwrap_or(&created);
            let external_id = required_id(bp, "BillPayment")?;
            Ok(Posted {
                external_id,
                external_key: body.external_key.clone(),
            })
        })
    }

    fn post_credit_adjustment<'a>(&'a self, body: &'a CreditAdjustment) -> Call<'a, Posted> {
        Box::pin(async move {
            let bill_id = validate_qbo_id(&body.bill_external_id, "bill")?;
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
            let paid_on = body.paid_on.to_string();

            // Read the posted Bill to inherit its VendorRef, APAccountRef, and expense AccountRef.
            let bill_path = format!("/v3/company/{}/bill/{bill_id}", self.realm_id);
            let bill_resp = self.get_json(&bill_path, &[]).await?;
            let bill = bill_resp.get("Bill").unwrap_or(&bill_resp);
            let vendor_id = bill
                .pointer("/VendorRef/value")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    LedgerError::new(
                        Code::Timeout,
                        "QuickBooks Online returned the bill without a vendor reference; try again",
                    )
                })?;
            let vendor_id = validate_qbo_id(vendor_id, "vendor")?.to_owned();
            let ap_account = bill
                .pointer("/APAccountRef/value")
                .and_then(Value::as_str)
                .and_then(|id| validate_qbo_id(id, "AP account").ok())
                .map(str::to_owned);
            let expense_account = bill
                .get("Line")
                .and_then(Value::as_array)
                .and_then(|lines| {
                    lines.iter().find_map(|line| {
                        line.pointer("/AccountBasedExpenseLineDetail/AccountRef/value")
                            .and_then(Value::as_str)
                    })
                })
                .ok_or_else(|| {
                    LedgerError::new(
                        Code::UnknownAccount,
                        "QuickBooks bill has no expense account for the vendor credit",
                    )
                })?;
            let expense_account = validate_qbo_id(expense_account, "expense account")?.to_owned();

            // Step 1: Lookup or create VendorCredit carrying `[external_key]`.
            let hash = body_hash(body);
            let vendor_credit_id = match self
                .find_vendor_credit_by_key(&vendor_id, &paid_on, &body.external_key, total_scaled)
                .await?
            {
                Some(id) => id,
                None => {
                    let mut lines = Vec::with_capacity(body.credits.len());
                    for credit in &body.credits {
                        let amt_str = cents_to_amount(credit.amount_cents);
                        lines.push(json!({
                            "DetailType": "AccountBasedExpenseLineDetail",
                            "Amount": decimal_json_value(&amt_str)?,
                            "Description": truncate_chars(&credit.credit_number, QBO_NOTE_MAX),
                            "AccountBasedExpenseLineDetail": {
                                "AccountRef": { "value": expense_account }
                            }
                        }));
                    }
                    let mut vc_payload = json!({
                        "VendorRef": { "value": vendor_id },
                        "TxnDate": paid_on,
                        "PrivateNote": build_private_note(&body.external_key, "Payvy vendor credit"),
                        "Line": lines,
                    });
                    if let Some(ap) = &ap_account {
                        vc_payload["APAccountRef"] = json!({ "value": ap });
                    }
                    if let Some(first) = body.credits.first()
                        && let Some(doc_num) = sanitize_doc_number(&first.credit_number)
                    {
                        vc_payload["DocNumber"] = json!(doc_num);
                    }
                    let req_id =
                        qbo_request_id("vendorcredit", &format!("{}:{hash}", body.external_key));
                    let vc_path = format!("/v3/company/{}/vendorcredit", self.realm_id);
                    let created = match self
                        .post_json_raw(&vc_path, &[("requestid", &req_id)], &vc_payload)
                        .await
                    {
                        Ok(val) => val,
                        Err(err) => {
                            let ledger_err = err.into_ledger();
                            if ledger_err.code == Code::Timeout
                                && let Ok(Some(adopted)) = self
                                    .find_vendor_credit_by_key(
                                        &vendor_id,
                                        &paid_on,
                                        &body.external_key,
                                        total_scaled,
                                    )
                                    .await
                            {
                                adopted_wrap(adopted)
                            } else {
                                return Err(ledger_err);
                            }
                        }
                    };
                    let vc = created.get("VendorCredit").unwrap_or(&created);
                    required_id(vc, "VendorCredit")?
                }
            };

            // Step 2: Lookup or create a $0 BillPayment linking the VendorCredit to the Bill.
            let apply_key = format!("{}:apply", body.external_key);
            let bill_payment_id = match self
                .find_bill_payment_by_key(&vendor_id, &paid_on, &apply_key, bill_id, 0, false)
                .await?
            {
                Some(id) => id,
                None => {
                    let mut bp_payload = json!({
                        "VendorRef": { "value": vendor_id },
                        "TxnDate": paid_on,
                        "TotalAmt": 0,
                        "PayType": "Check",
                        "CheckPayment": {},
                        "PrivateNote": build_private_note(&apply_key, "Apply vendor credit"),
                        "Line": [
                            {
                                "Amount": total_json,
                                "LinkedTxn": [{
                                    "TxnId": bill_id,
                                    "TxnType": "Bill",
                                }]
                            },
                            {
                                "Amount": total_json,
                                "LinkedTxn": [{
                                    "TxnId": vendor_credit_id,
                                    "TxnType": "VendorCredit",
                                }]
                            }
                        ]
                    });
                    if let Some(ap) = &ap_account {
                        bp_payload["APAccountRef"] = json!({ "value": ap });
                    }
                    let req_id =
                        qbo_request_id("creditapply", &format!("{}:{hash}", body.external_key));
                    let bp_path = format!("/v3/company/{}/billpayment", self.realm_id);
                    let created = match self
                        .post_json_raw(&bp_path, &[("requestid", &req_id)], &bp_payload)
                        .await
                    {
                        Ok(val) => val,
                        Err(err) => {
                            let ledger_err = err.into_ledger();
                            if ledger_err.code == Code::Timeout
                                && let Ok(Some(adopted)) = self
                                    .find_bill_payment_by_key(
                                        &vendor_id, &paid_on, &apply_key, bill_id, 0, false,
                                    )
                                    .await
                            {
                                adopted_bp_wrap(adopted)
                            } else {
                                return Err(ledger_err);
                            }
                        }
                    };
                    let bp = created.get("BillPayment").unwrap_or(&created);
                    required_id(bp, "BillPayment")?
                }
            };

            Ok(Posted {
                external_id: format!("vc:{vendor_credit_id}|bp:{bill_payment_id}"),
                external_key: body.external_key.clone(),
            })
        })
    }

    fn void_credit_adjustment<'a>(&'a self, external_id: &'a str) -> Call<'a, ()> {
        Box::pin(async move {
            let (vc_id, bp_id) = parse_credit_external_id(external_id)?;
            // Remove the linking $0 BillPayment first so QBO permits deleting the VendorCredit.
            self.delete_entity_idempotent("billpayment", "BillPayment", bp_id, "void-credit-bp")
                .await?;
            self.delete_entity_idempotent("vendorcredit", "VendorCredit", vc_id, "void-credit-vc")
                .await
        })
    }

    fn void_bill<'a>(&'a self, external_id: &'a str) -> Call<'a, ()> {
        Box::pin(async move {
            let id = validate_qbo_id(external_id, "bill")?;
            self.delete_entity_idempotent("bill", "Bill", id, "void-bill")
                .await
        })
    }

    fn void_payment<'a>(&'a self, external_id: &'a str) -> Call<'a, ()> {
        Box::pin(async move {
            let id = validate_qbo_id(external_id, "payment")?;
            let get_path = format!("/v3/company/{}/billpayment/{id}", self.realm_id);
            let post_path = format!("/v3/company/{}/billpayment", self.realm_id);
            for _ in 0..STALE_TOKEN_ATTEMPTS {
                let current = match self.get_json_raw(&get_path, &[]).await {
                    Ok(v) => v,
                    Err(QboApiError::NotFound) => {
                        return Err(LedgerError::new(
                            Code::Conflict,
                            "QuickBooks Online payment was not found",
                        ));
                    }
                    Err(err) => return Err(err.into_ledger()),
                };
                let bp = current.get("BillPayment").unwrap_or(&current);
                if is_voided_bill_payment(bp) {
                    return Ok(());
                }
                let sync_token = str_field(bp, "SyncToken").ok_or_else(|| {
                    LedgerError::new(
                        Code::Timeout,
                        "QuickBooks Online returned a BillPayment without a SyncToken; try again",
                    )
                })?;
                let req_id = qbo_request_id("void-payment", &format!("{id}:{sync_token}"));
                let payload = json!({
                    "Id": id,
                    "SyncToken": sync_token,
                    "sparse": true,
                });
                match self
                    .post_json_raw(
                        &post_path,
                        &[
                            ("operation", "update"),
                            ("include", "void"),
                            ("requestid", &req_id),
                        ],
                        &payload,
                    )
                    .await
                {
                    Ok(_) => return Ok(()),
                    Err(QboApiError::StaleObject) => continue,
                    Err(err) => return Err(err.into_ledger()),
                }
            }
            Err(LedgerError::new(
                Code::Concurrency,
                "QuickBooks Online reported a stale version while voiding payment; try again",
            ))
        })
    }

    fn set_document_link<'a>(&'a self, _bill_external_key: &'a str, _url: &'a str) -> Call<'a, ()> {
        Box::pin(async {
            Err(LedgerError::new(
                Code::Unsupported,
                "QuickBooks Online uses native file attachments instead of document links",
            ))
        })
    }

    fn set_bank_reference<'a>(
        &'a self,
        _payment_external_key: &'a str,
        payment_external_id: Option<&'a str>,
        reference: &'a str,
    ) -> Call<'a, ()> {
        Box::pin(async move {
            let reference = reference.trim();
            if reference.is_empty() {
                return Err(LedgerError::new(
                    Code::MissingField,
                    "Bank reference is empty",
                ));
            }
            let id = payment_external_id.ok_or_else(|| {
                LedgerError::new(
                    Code::BillNotPosted,
                    "QuickBooks payment id is required before recording a bank reference",
                )
            })?;
            let id = validate_qbo_id(id, "payment")?;
            let get_path = format!("/v3/company/{}/billpayment/{id}", self.realm_id);
            let post_path = format!("/v3/company/{}/billpayment", self.realm_id);
            let doc_num = sanitize_doc_number(reference);
            let ref_tag = format!("Bank ref: {reference}");
            for _ in 0..STALE_TOKEN_ATTEMPTS {
                let current = self
                    .get_json_raw(&get_path, &[])
                    .await
                    .map_err(QboApiError::into_ledger)?;
                let bp = current.get("BillPayment").unwrap_or(&current);
                let sync_token = str_field(bp, "SyncToken").ok_or_else(|| {
                    LedgerError::new(
                        Code::Timeout,
                        "QuickBooks Online returned a BillPayment without a SyncToken; try again",
                    )
                })?;
                let existing_note = bp.get("PrivateNote").and_then(Value::as_str).unwrap_or("");
                let existing_doc = bp.get("DocNumber").and_then(Value::as_str);
                if existing_note.contains(&ref_tag) && existing_doc == doc_num.as_deref() {
                    return Ok(());
                }
                let next_note = if existing_note.contains(&ref_tag) {
                    existing_note.to_owned()
                } else if existing_note.trim().is_empty() {
                    truncate_chars(&ref_tag, QBO_NOTE_MAX)
                } else {
                    truncate_chars(&format!("{existing_note} | {ref_tag}"), QBO_NOTE_MAX)
                };
                let mut payload = json!({
                    "Id": id,
                    "SyncToken": sync_token,
                    "sparse": true,
                    "PrivateNote": next_note,
                });
                if let Some(doc) = &doc_num {
                    payload["DocNumber"] = json!(doc);
                }
                let req_id = qbo_request_id("bankref", &format!("{id}:{sync_token}:{reference}"));
                match self
                    .post_json_raw(
                        &post_path,
                        &[("operation", "update"), ("requestid", &req_id)],
                        &payload,
                    )
                    .await
                {
                    Ok(_) => return Ok(()),
                    Err(QboApiError::StaleObject) => continue,
                    Err(err) => return Err(err.into_ledger()),
                }
            }
            Err(LedgerError::new(
                Code::Concurrency,
                "QuickBooks Online reported a stale version while saving bank reference; try again",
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
            let bill_id = validate_qbo_id(bill_external_id, "bill")?;
            let filename = sanitize_filename(name)?;
            if bytes.is_empty() {
                return Err(LedgerError::new(
                    Code::MissingField,
                    "Cannot attach an empty file to QuickBooks Online",
                ));
            }
            if bytes.len() > MAX_ATTACH_BYTES {
                return Err(LedgerError::new(
                    Code::MissingField,
                    "File exceeds QuickBooks Online's 20 MB attachment limit",
                ));
            }
            let sha = hex::encode(Sha256::digest(bytes));
            let file_tag = format!("payvy:file:{}", &sha[..16]);

            // Lookup before upload: never upload a duplicate PDF on retry.
            if let Some(existing_id) = self.find_attachable(bill_id, &filename, &file_tag).await? {
                return Ok(existing_id);
            }

            let content_type = content_type_for_filename(&filename);
            let metadata = json!({
                "AttachableRef": [{
                    "EntityRef": { "type": "Bill", "value": bill_id },
                    "IncludeOnSend": false,
                }],
                "FileName": filename,
                "ContentType": content_type,
                "Note": format!("[{file_tag}]"),
            });
            let boundary = format!("----PayvyQboUpload{}", &sha[..24]);
            let multipart =
                build_multipart_upload(&boundary, &metadata, &filename, content_type, bytes);
            let req_id = qbo_request_id("attach", &format!("{bill_id}:{filename}:{sha}"));
            let path = format!("/v3/company/{}/upload", self.realm_id);
            let resp = match self
                .post_multipart_raw(&path, &[("requestid", &req_id)], &boundary, multipart)
                .await
            {
                Ok(val) => val,
                Err(err) => {
                    let ledger_err = err.into_ledger();
                    if ledger_err.code == Code::Timeout
                        && let Ok(Some(adopted)) =
                            self.find_attachable(bill_id, &filename, &file_tag).await
                    {
                        return Ok(adopted);
                    }
                    return Err(ledger_err);
                }
            };
            let first = resp
                .get("AttachableResponse")
                .and_then(Value::as_array)
                .and_then(|arr| arr.first())
                .ok_or_else(|| {
                    LedgerError::new(
                        Code::Timeout,
                        "QuickBooks Online returned an empty attachment response; try again",
                    )
                })?;
            if let Some(fault) = first.get("Fault") {
                return Err(qbo_response_error(400, Some(&json!({ "Fault": fault }))));
            }
            let attachable = first.get("Attachable").unwrap_or(first);
            required_id(attachable, "Attachable")
        })
    }
}

enum QboApiError {
    NotFound,
    StaleObject,
    Other(LedgerError),
}

impl QboApiError {
    fn into_ledger(self) -> LedgerError {
        match self {
            Self::NotFound => LedgerError::new(
                Code::Conflict,
                "QuickBooks Online could not find the requested record",
            ),
            Self::StaleObject => LedgerError::new(
                Code::Concurrency,
                "QuickBooks Online reported a stale version of the record; try again",
            ),
            Self::Other(err) => err,
        }
    }
}

async fn parse_qbo_response(
    response: &mut reqwest::Response,
    cap: usize,
) -> Result<Value, QboApiError> {
    let status = response.status();
    let bytes = read_bounded(response, cap).await.map_err(|_| {
        QboApiError::Other(LedgerError::new(
            Code::Timeout,
            "QuickBooks Online response was too large or interrupted; try again",
        ))
    })?;
    if status.is_redirection() {
        return Err(QboApiError::Other(LedgerError::new(
            Code::NeedsAuth,
            "QuickBooks Online redirected the request unexpectedly",
        )));
    }
    let parsed = serde_json::from_slice::<Value>(&bytes).ok();
    if !status.is_success() {
        let fault = qbo_fault_code(parsed.as_ref());
        if status.as_u16() == 404 || fault == Some("610") {
            return Err(QboApiError::NotFound);
        }
        if fault == Some("5010") {
            return Err(QboApiError::StaleObject);
        }
        return Err(QboApiError::Other(qbo_response_error(
            status.as_u16(),
            parsed.as_ref(),
        )));
    }
    let body = parsed.ok_or_else(|| {
        QboApiError::Other(LedgerError::new(
            Code::Timeout,
            "QuickBooks Online returned an unreadable response; try again",
        ))
    })?;
    if body.get("Fault").is_some() {
        let fault = qbo_fault_code(Some(&body));
        if fault == Some("610") {
            return Err(QboApiError::NotFound);
        }
        if fault == Some("5010") {
            return Err(QboApiError::StaleObject);
        }
        return Err(QboApiError::Other(qbo_response_error(400, Some(&body))));
    }
    Ok(body)
}

fn adopted_wrap(id: String) -> Value {
    json!({ "VendorCredit": { "Id": id } })
}

fn adopted_bp_wrap(id: String) -> Value {
    json!({ "BillPayment": { "Id": id } })
}

fn validate_qbo_id<'a>(id: &'a str, label: &str) -> Result<&'a str, LedgerError> {
    let trimmed = id.trim();
    if trimmed.is_empty() || trimmed.len() > 32 || !trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return Err(LedgerError::new(
            Code::MissingField,
            format!("Invalid QuickBooks {label} id"),
        ));
    }
    Ok(trimmed)
}

fn parse_credit_external_id(raw: &str) -> Result<(&str, &str), LedgerError> {
    let Some((vc_part, bp_part)) = raw.split_once('|') else {
        return Err(LedgerError::new(
            Code::Conflict,
            "Invalid QuickBooks credit adjustment reference",
        ));
    };
    let vc_raw = vc_part.strip_prefix("vc:").ok_or_else(|| {
        LedgerError::new(
            Code::Conflict,
            "Invalid QuickBooks credit adjustment reference",
        )
    })?;
    let bp_raw = bp_part.strip_prefix("bp:").ok_or_else(|| {
        LedgerError::new(
            Code::Conflict,
            "Invalid QuickBooks credit adjustment reference",
        )
    })?;
    Ok((
        validate_qbo_id(vc_raw, "vendor credit")?,
        validate_qbo_id(bp_raw, "credit payment")?,
    ))
}

fn validate_iso_date<'a>(raw: &'a str, label: &str) -> Result<&'a str, LedgerError> {
    let trimmed = raw.trim();
    if trimmed.len() != 10 || NaiveDate::parse_from_str(trimmed, "%Y-%m-%d").is_err() {
        return Err(LedgerError::new(
            Code::MissingField,
            format!("Invalid {label} for QuickBooks Online"),
        ));
    }
    Ok(trimmed)
}

fn validate_currency_code(raw: &str) -> Result<(), LedgerError> {
    if raw.len() != 3 || !raw.bytes().all(|b| b.is_ascii_uppercase()) {
        return Err(LedgerError::new(
            Code::Currency,
            "Invalid ISO currency code for QuickBooks Online",
        ));
    }
    Ok(())
}

/// Exact decimal parser to scaled integer units (no binary float drift).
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
    // Allow trailing zeros beyond `scale` (e.g. QBO returning `100.0000`), refuse non-zero precision loss.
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

fn qbo_request_id(kind: &str, key: &str) -> String {
    let digest = Sha256::digest(format!("payvy-qbo:{kind}:{key}").as_bytes());
    hex::encode(&digest[..16])
}

fn truncate_chars(raw: &str, max_chars: usize) -> String {
    raw.chars()
        .filter(|c| !c.is_control() || *c == ' ')
        .take(max_chars)
        .collect::<String>()
        .trim()
        .to_owned()
}

fn sanitize_doc_number(raw: &str) -> Option<String> {
    let cleaned = truncate_chars(raw, QBO_DOC_NUMBER_MAX);
    if cleaned.is_empty() {
        None
    } else {
        Some(cleaned)
    }
}

fn build_private_note(marker: &str, memo: &str) -> String {
    let prefix = format!("[{marker}]");
    let memo = truncate_chars(memo, QBO_NOTE_MAX);
    if memo.is_empty() {
        prefix
    } else {
        truncate_chars(&format!("{prefix} {memo}"), QBO_NOTE_MAX)
    }
}

fn note_has_marker(row: &Value, marker: &str) -> bool {
    row.get("PrivateNote")
        .and_then(Value::as_str)
        .is_some_and(|note| note.contains(marker))
}

fn is_voided_bill_payment(row: &Value) -> bool {
    let total_zero = row
        .get("TotalAmt")
        .and_then(|v| value_to_scaled(v, 3))
        .is_some_and(|v| v == 0);
    let note_voided = row
        .get("PrivateNote")
        .and_then(Value::as_str)
        .is_some_and(|note| note.contains("Voided"));
    let empty_lines = row
        .get("Line")
        .and_then(Value::as_array)
        .is_none_or(Vec::is_empty);
    total_zero && (note_voided || empty_lines)
}

fn bill_payment_links_txn(row: &Value, txn_type: &str, txn_id: &str) -> bool {
    row.get("Line")
        .and_then(Value::as_array)
        .is_some_and(|lines| {
            lines.iter().any(|line| {
                line.get("LinkedTxn")
                    .and_then(Value::as_array)
                    .is_some_and(|links| {
                        links.iter().any(|link| {
                            link.get("TxnType").and_then(Value::as_str) == Some(txn_type)
                                && link.get("TxnId").and_then(Value::as_str) == Some(txn_id)
                        })
                    })
            })
        })
}

fn sanitize_filename(name: &str) -> Result<String, LedgerError> {
    let base = name
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(name)
        .chars()
        .filter(|c| !c.is_control() && !matches!(c, '"' | '\'' | ';' | '<' | '>'))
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

fn build_multipart_upload(
    boundary: &str,
    metadata: &Value,
    filename: &str,
    content_type: &str,
    bytes: &[u8],
) -> Vec<u8> {
    let meta_json = serde_json::to_vec(metadata).expect("attachable metadata is plain JSON");
    let mut out = Vec::with_capacity(meta_json.len() + bytes.len() + 512);
    out.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
    out.extend_from_slice(
        b"Content-Disposition: form-data; name=\"file_metadata_01\"; filename=\"attachment.json\"\r\n",
    );
    out.extend_from_slice(b"Content-Type: application/json\r\n\r\n");
    out.extend_from_slice(&meta_json);
    out.extend_from_slice(b"\r\n");
    out.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
    out.extend_from_slice(
        format!(
            "Content-Disposition: form-data; name=\"file_content_01\"; filename=\"{filename}\"\r\n"
        )
        .as_bytes(),
    );
    out.extend_from_slice(format!("Content-Type: {content_type}\r\n\r\n").as_bytes());
    out.extend_from_slice(bytes);
    out.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    out
}

fn str_field(row: &Value, key: &str) -> Option<String> {
    match row.get(key)? {
        Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_owned()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn required_id(row: &Value, entity: &str) -> Result<String, LedgerError> {
    str_field(row, "Id").ok_or_else(|| {
        LedgerError::new(
            Code::Timeout,
            format!("QuickBooks Online returned a {entity} without an Id; try again"),
        )
    })
}

fn normalize_account_type(raw_type: &str, raw_sub: Option<&str>) -> (String, Option<String>) {
    let sub = raw_sub.map(|s| s.to_ascii_lowercase());
    match raw_type {
        "Expense" | "Other Expense" => ("expense".into(), sub),
        "Cost of Goods Sold" => ("cogs".into(), sub),
        "Accounts Payable" => ("accounts_payable".into(), sub),
        "Bank" => ("bank".into(), Some("bank".into())),
        "Credit Card" => ("credit_card".into(), Some("credit_card".into())),
        "Accounts Receivable" | "Other Current Asset" | "Fixed Asset" | "Other Asset" => {
            ("asset".into(), sub)
        }
        "Other Current Liability" | "Long Term Liability" => ("liability".into(), sub),
        "Equity" => ("equity".into(), sub),
        "Income" | "Other Income" => ("income".into(), sub),
        other => (other.to_ascii_lowercase(), sub),
    }
}

fn map_account(row: &Value) -> Result<CatalogAccount, LedgerError> {
    let id = required_id(row, "Account")?;
    let name = str_field(row, "FullyQualifiedName")
        .or_else(|| str_field(row, "Name"))
        .unwrap_or_default();
    let number = str_field(row, "AcctNum");
    let raw_type = str_field(row, "AccountType").unwrap_or_else(|| "other".into());
    let raw_sub = str_field(row, "AccountSubType");
    let (account_type, sub_type) = normalize_account_type(&raw_type, raw_sub.as_deref());
    let active = row.get("Active").and_then(Value::as_bool).unwrap_or(true);
    Ok(CatalogAccount {
        id,
        number,
        name,
        account_type,
        sub_type,
        active,
        required_segment_type_ids: Vec::new(),
    })
}

fn map_vendor(row: &Value) -> Result<CatalogVendor, LedgerError> {
    let id = required_id(row, "Vendor")?;
    let name = str_field(row, "DisplayName")
        .or_else(|| str_field(row, "CompanyName"))
        .unwrap_or_default();
    let email = row
        .pointer("/PrimaryEmailAddr/Address")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let active = row.get("Active").and_then(Value::as_bool).unwrap_or(true);
    let currency = row
        .pointer("/CurrencyRef/value")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| s.len() == 3 && s.bytes().all(|b| b.is_ascii_alphabetic()))
        .map(str::to_ascii_uppercase);
    Ok(CatalogVendor {
        id,
        name,
        email,
        archived: !active,
        ap_owner: None,
        default_expense_account_id: None,
        currency,
        external_source: None,
        external_id: None,
    })
}

fn map_segment(row: &Value, type_id: &str, type_name: &str) -> Result<CatalogSegment, LedgerError> {
    let id = required_id(row, type_name)?;
    let name = str_field(row, "FullyQualifiedName")
        .or_else(|| str_field(row, "Name"))
        .unwrap_or_default();
    let active = row.get("Active").and_then(Value::as_bool).unwrap_or(true);
    Ok(CatalogSegment {
        id,
        name,
        code: None,
        active,
        accepts_postings: active,
        type_id: type_id.into(),
        type_name: type_name.into(),
    })
}

fn qbo_transport_error(err: reqwest::Error) -> LedgerError {
    if err.is_timeout() {
        return LedgerError::new(
            Code::Timeout,
            "QuickBooks Online did not answer in time; try again",
        );
    }
    LedgerError::new(
        Code::Timeout,
        "QuickBooks Online could not be reached; try again",
    )
}

fn qbo_fault_code(body: Option<&Value>) -> Option<&str> {
    body.and_then(|v| {
        v.pointer("/Fault/Error/0/code")
            .or_else(|| v.pointer("/AttachableResponse/0/Fault/Error/0/code"))
    })
    .and_then(Value::as_str)
}

fn qbo_response_error(status: u16, body: Option<&Value>) -> LedgerError {
    let fault_code = qbo_fault_code(body);
    if status == 401 || matches!(fault_code, Some("3200" | "3100" | "100")) {
        return LedgerError::new(
            Code::NeedsAuth,
            "QuickBooks Online rejected the authorization; reconnect in Settings → Ledger",
        );
    }
    if status == 429 || matches!(fault_code, Some("3001")) {
        return LedgerError::new(
            Code::Concurrency,
            "QuickBooks Online rate-limited the request; try again shortly",
        );
    }
    if fault_code == Some("5010") {
        return LedgerError::new(
            Code::Concurrency,
            "QuickBooks Online reported a stale version of the record; try again",
        );
    }
    if fault_code == Some("6210") {
        return LedgerError::new(
            Code::PeriodClosed,
            "QuickBooks Online refused the transaction because its date is on or before the closing date",
        );
    }
    if fault_code == Some("6140") {
        return LedgerError::new(
            Code::DuplicateInvoice,
            "QuickBooks Online already has a bill with this invoice number for this vendor",
        );
    }
    if matches!(fault_code, Some("6000" | "2020" | "2050" | "2500" | "2010")) {
        return LedgerError::new(
            Code::MissingField,
            "QuickBooks Online rejected the record because a required field or reference is invalid",
        );
    }
    if status >= 500 {
        return LedgerError::new(
            Code::Timeout,
            "QuickBooks Online is temporarily unavailable; try again",
        );
    }
    LedgerError::new(
        Code::Timeout,
        "QuickBooks Online rejected the request; try again",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        Json, Router,
        extract::{Query, State},
        http::{HeaderMap, StatusCode},
        routing::{get, post},
    };
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    #[derive(Default)]
    struct FakeQboState {
        token_status: Option<(StatusCode, Value, Option<u64>)>,
        api_status: Option<(StatusCode, Value)>,
        last_auth_header: Option<String>,
        revoked: Vec<String>,
        closing_date: Option<String>,
        home_currency: Option<String>,
        include_classes: bool,
        include_departments: bool,
        seen_queries: Vec<String>,
        vendors_override: Option<Vec<Value>>,
        oversized_query: bool,
    }

    async fn spawn_fake(state: Arc<Mutex<FakeQboState>>) -> (String, tokio::task::JoinHandle<()>) {
        let app = Router::new()
            .route(
                "/oauth2/v1/tokens/bearer",
                post(
                    |State(st): State<Arc<Mutex<FakeQboState>>>,
                     headers: HeaderMap,
                     body: String| async move {
                        let mut s = st.lock().unwrap();
                        s.last_auth_header = headers
                            .get(header::AUTHORIZATION)
                            .and_then(|v| v.to_str().ok())
                            .map(str::to_owned);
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
                                    "access_token": "qbo-refreshed-access",
                                    "expires_in": 3600,
                                    "refresh_token": "qbo-rotated-refresh",
                                    "x_refresh_token_expires_in": 8_726_400
                                })),
                            )
                                .into_response();
                        }
                        (
                            StatusCode::OK,
                            Json(json!({
                                "access_token": "qbo-access-1",
                                "expires_in": 3600,
                                "refresh_token": "qbo-refresh-1",
                                "x_refresh_token_expires_in": 8_726_400
                            })),
                        )
                            .into_response()
                    },
                ),
            )
            .route(
                "/v2/oauth2/tokens/revoke",
                post(
                    |State(st): State<Arc<Mutex<FakeQboState>>>, Json(body): Json<Value>| async move {
                        if let Some(tok) = body.get("token").and_then(Value::as_str) {
                            st.lock().unwrap().revoked.push(tok.to_owned());
                        }
                        StatusCode::OK
                    },
                ),
            )
            .route(
                "/v3/company/{realm}/companyinfo/{realm2}",
                get(|State(st): State<Arc<Mutex<FakeQboState>>>| async move {
                    let mut s = st.lock().unwrap();
                    if let Some((code, val)) = s.api_status.take() {
                        return (code, Json(val));
                    }
                    (
                        StatusCode::OK,
                        Json(json!({
                            "CompanyInfo": {
                                "CompanyName": "Quarry Operations LLC",
                                "Country": "US"
                            }
                        })),
                    )
                }),
            )
            .route(
                "/v3/company/{realm}/preferences",
                get(|State(st): State<Arc<Mutex<FakeQboState>>>| async move {
                    let s = st.lock().unwrap();
                    let mut acct = json!({ "DepartmentTerminology": "Location" });
                    if let Some(cd) = &s.closing_date {
                        acct["BookCloseDate"] = json!(cd);
                    }
                    let mut prefs = json!({ "AccountingInfoPrefs": acct });
                    if let Some(cur) = &s.home_currency {
                        prefs["CurrencyPrefs"] = json!({
                            "HomeCurrency": { "value": cur }
                        });
                    }
                    (StatusCode::OK, Json(json!({ "Preferences": prefs })))
                }),
            )
            .route(
                "/v3/company/{realm}/query",
                get(
                    |State(st): State<Arc<Mutex<FakeQboState>>>,
                     Query(params): Query<HashMap<String, String>>| async move {
                        let mut s = st.lock().unwrap();
                        if let Some((code, val)) = s.api_status.take() {
                            return (code, Json(val));
                        }
                        let sql = params.get("query").map(String::as_str).unwrap_or("");
                        s.seen_queries.push(sql.to_owned());
                        if s.oversized_query {
                            let big = "x".repeat(MAX_READ_BYTES + 4096);
                            return (
                                StatusCode::OK,
                                Json(json!({ "QueryResponse": { "padding": big } })),
                            );
                        }
                        let include_inactive = sql.contains("WHERE Active IN (true, false)");
                        let parse_num = |kw: &str| -> Option<usize> {
                            let rest = sql.split(kw).nth(1)?;
                            rest.split_whitespace().next()?.parse().ok()
                        };
                        let start = parse_num("STARTPOSITION").unwrap_or(1).saturating_sub(1);
                        let max_results = parse_num("MAXRESULTS").unwrap_or(DEFAULT_PAGE_SIZE);
                        let slice_response = |key: &str, all: Vec<Value>| -> Value {
                            // Mirror real QBO behavior: inactive records are omitted unless
                            // explicitly requested via `WHERE Active IN (true, false)`.
                            let filtered: Vec<Value> = all
                                .into_iter()
                                .filter(|row| {
                                    include_inactive
                                        || row.get("Active").and_then(Value::as_bool).unwrap_or(true)
                                })
                                .collect();
                            if start >= filtered.len() {
                                json!({ "QueryResponse": {} })
                            } else {
                                let end = (start + max_results).min(filtered.len());
                                let page = filtered[start..end].to_vec();
                                json!({ "QueryResponse": { key: page } })
                            }
                        };
                        let body = if sql.contains("FROM Account") {
                            slice_response(
                                "Account",
                                vec![
                                    json!({ "Id": "10", "Name": "Checking", "FullyQualifiedName": "Checking", "AcctNum": "1000", "AccountType": "Bank", "AccountSubType": "Checking", "Active": true }),
                                    json!({ "Id": "20", "Name": "Corporate Card", "AccountType": "Credit Card", "AccountSubType": "CreditCard", "Active": true }),
                                    json!({ "Id": "30", "Name": "Accounts Payable", "AccountType": "Accounts Payable", "Active": true }),
                                    json!({ "Id": "40", "Name": "Equipment Repairs", "AcctNum": "6100", "AccountType": "Expense", "Active": true }),
                                    json!({ "Id": "41", "Name": "Hauling COGS", "AccountType": "Cost of Goods Sold", "Active": true }),
                                    json!({ "Id": "42", "Name": "Old Expense", "AccountType": "Expense", "Active": false }),
                                ],
                            )
                        } else if sql.contains("FROM Vendor") {
                            let vendors = s.vendors_override.clone().unwrap_or_else(|| {
                                vec![
                                    json!({
                                        "Id": "101",
                                        "DisplayName": "Allied Waste",
                                        "Active": true,
                                        "PrimaryEmailAddr": { "Address": "ap@allied.test" },
                                        "CurrencyRef": { "value": "CAD" }
                                    }),
                                    json!({
                                        "Id": "102",
                                        "DisplayName": "Retired Hauler",
                                        "Active": false
                                    }),
                                ]
                            });
                            slice_response("Vendor", vendors)
                        } else if sql.contains("FROM Class") {
                            if s.include_classes {
                                slice_response(
                                    "Class",
                                    vec![
                                        json!({ "Id": "c1", "FullyQualifiedName": "Operations:North", "Active": true }),
                                        json!({ "Id": "c2", "FullyQualifiedName": "Operations:Retired", "Active": false }),
                                    ],
                                )
                            } else {
                                json!({ "QueryResponse": {} })
                            }
                        } else if sql.contains("FROM Department") {
                            if s.include_departments {
                                slice_response(
                                    "Department",
                                    vec![
                                        json!({ "Id": "d1", "Name": "Austin Yard", "Active": true }),
                                        json!({ "Id": "d2", "Name": "Closed Yard", "Active": false }),
                                    ],
                                )
                            } else {
                                json!({ "QueryResponse": {} })
                            }
                        } else {
                            json!({ "QueryResponse": {} })
                        };
                        (StatusCode::OK, Json(body))
                    },
                ),
            )
            .with_state(state);

        use axum::response::IntoResponse;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (format!("http://127.0.0.1:{}", addr.port()), handle)
    }

    #[tokio::test]
    async fn oauth_exchange_refresh_probe_revoke_and_redaction() {
        let state = Arc::new(Mutex::new(FakeQboState {
            home_currency: Some("CAD".into()),
            ..Default::default()
        }));
        let (origin, handle) = spawn_fake(state.clone()).await;
        let oauth = QboOAuth::sandbox_at(
            &origin,
            "my-client-id",
            "super-secret-value",
            "https://app.payvy.example/settings/ledger",
        )
        .unwrap();

        let url = oauth.authorize_url("state-xyz", None).unwrap();
        assert!(
            url.contains("scope=com.intuit.quickbooks.accounting"),
            "{url}"
        );
        assert!(url.contains("state=state-xyz"), "{url}");
        assert!(url.contains("response_type=code"), "{url}");

        let (tokens, entities) = oauth
            .exchange_code(
                "auth-code",
                "https://app.payvy.example/settings/ledger",
                None,
                Some("934145001"),
            )
            .await
            .unwrap();
        assert_eq!(tokens.access_token, "qbo-access-1");
        assert_eq!(tokens.refresh_token.as_deref(), Some("qbo-refresh-1"));
        assert_eq!(tokens.refresh_token_expires_in, Some(8_726_400));
        assert_eq!(entities.len(), 1);
        assert_eq!(entities[0].entity_id, "934145001");
        assert_eq!(entities[0].entity_name, "Quarry Operations LLC");
        assert_eq!(entities[0].currency, "CAD");
        assert!(
            state
                .lock()
                .unwrap()
                .last_auth_header
                .as_deref()
                .unwrap()
                .starts_with("Basic ")
        );

        let refreshed = oauth.refresh("qbo-refresh-1").await.unwrap();
        assert_eq!(refreshed.access_token, "qbo-refreshed-access");
        assert_eq!(
            refreshed.refresh_token.as_deref(),
            Some("qbo-rotated-refresh")
        );

        let probed = oauth
            .probe("qbo-refreshed-access", "934145001")
            .await
            .unwrap();
        assert_eq!(probed.entity_name, "Quarry Operations LLC");

        oauth.revoke("qbo-rotated-refresh").await.unwrap();
        assert_eq!(state.lock().unwrap().revoked, vec!["qbo-rotated-refresh"]);

        // Error mapping never echoes private upstream detail.
        state.lock().unwrap().token_status = Some((
            StatusCode::BAD_REQUEST,
            json!({ "error": "invalid_grant", "error_description": "PRIVATE-SECRET-DETAIL" }),
            None,
        ));
        let err = match oauth.refresh("bad").await {
            Ok(_) => panic!("expected invalid_grant error"),
            Err(err) => err,
        };
        assert_eq!(err, OAuthError::InvalidGrant);
        assert!(!err.to_string().contains("PRIVATE-SECRET-DETAIL"));

        state.lock().unwrap().token_status = Some((
            StatusCode::TOO_MANY_REQUESTS,
            json!({ "error": "rate_limit" }),
            Some(90),
        ));
        let err = match oauth.refresh("throttled").await {
            Ok(_) => panic!("expected rate-limit error"),
            Err(err) => err,
        };
        assert_eq!(
            err,
            OAuthError::RateLimited {
                retry_after_seconds: Some(90)
            }
        );

        handle.abort();
    }

    #[tokio::test]
    async fn catalog_paginates_accounts_normalizes_types_and_maps_closing_date() {
        let state = Arc::new(Mutex::new(FakeQboState {
            closing_date: Some("2026-12-31".into()),
            home_currency: Some("USD".into()),
            include_classes: true,
            include_departments: true,
            ..Default::default()
        }));
        let (origin, handle) = spawn_fake(state.clone()).await;
        let oauth = QboOAuth::sandbox_at(
            &origin,
            "cid",
            "csec",
            "https://app.payvy.example/settings/ledger",
        )
        .unwrap()
        .with_page_size(2);
        let ledger = oauth.build_ledger("qbo-access-1", "934145001").unwrap();
        let cat = ledger.catalog().await.unwrap();

        assert_eq!(cat.entity_name.as_deref(), Some("Quarry Operations LLC"));
        assert_eq!(cat.home_currency.as_deref(), Some("USD"));
        // 2 rows on page 1 + 4 rows on page 2 = 6 accounts total.
        assert_eq!(cat.accounts.len(), 6);
        assert_eq!(cat.accounts[0].account_type, "bank");
        assert_eq!(cat.accounts[0].sub_type.as_deref(), Some("bank"));
        assert_eq!(cat.accounts[1].account_type, "credit_card");
        assert_eq!(cat.accounts[2].account_type, "accounts_payable");
        assert_eq!(cat.accounts[3].account_type, "expense");
        assert_eq!(cat.accounts[4].account_type, "cogs");
        assert!(!cat.accounts[5].active);

        assert_eq!(cat.vendors.len(), 2);
        assert_eq!(cat.vendors[0].name, "Allied Waste");
        assert_eq!(cat.vendors[0].email.as_deref(), Some("ap@allied.test"));
        assert_eq!(cat.vendors[0].currency.as_deref(), Some("CAD"));
        assert!(!cat.vendors[0].archived);
        assert!(cat.vendors[1].archived);

        assert_eq!(cat.segments.len(), 4);
        assert_eq!(cat.segments[0].type_id, "class");
        assert!(cat.segments[0].active);
        assert_eq!(cat.segments[1].type_id, "class");
        assert!(!cat.segments[1].active);
        assert_eq!(cat.segments[2].type_id, "department");
        assert_eq!(cat.segments[2].type_name, "Location");
        assert!(cat.segments[2].active);
        assert_eq!(cat.segments[3].type_id, "department");
        assert!(!cat.segments[3].active);

        // Every catalog query requests both active and inactive records in stable Id order.
        {
            let queries = &state.lock().unwrap().seen_queries;
            assert!(!queries.is_empty());
            for entity in ["Account", "Vendor", "Class", "Department"] {
                let prefix = format!(
                    "SELECT * FROM {entity} WHERE Active IN (true, false) ORDERBY Id STARTPOSITION "
                );
                assert!(
                    queries.iter().any(|q| q.starts_with(&prefix)),
                    "expected query for {entity} with active filter and ORDERBY Id, got {queries:?}"
                );
            }
        }

        assert_eq!(cat.periods.len(), 1);
        assert_eq!(cat.periods[0].id, "qbo_closing_date");
        assert_eq!(
            cat.periods[0].end,
            NaiveDate::from_ymd_opt(2026, 12, 31).unwrap()
        );
        assert_eq!(cat.periods[0].status, "closed");

        // Disabled tracking (empty QueryResponse) still succeeds cleanly.
        {
            let mut s = state.lock().unwrap();
            s.include_classes = false;
            s.include_departments = false;
        }
        let cat2 = ledger.catalog().await.unwrap();
        assert!(cat2.segments.is_empty());

        // Intuit 3200 auth fault maps to NeedsAuth without echoing fault text.
        state.lock().unwrap().api_status = Some((
            StatusCode::UNAUTHORIZED,
            json!({ "Fault": { "Error": [{ "code": "3200", "Detail": "PRIVATE-TOKEN-INFO" }] } }),
        ));
        let err = ledger.catalog().await.unwrap_err();
        assert_eq!(err.code, Code::NeedsAuth);
        assert!(!err.detail.contains("PRIVATE-TOKEN-INFO"));

        // 429 maps to Concurrency.
        state.lock().unwrap().api_status = Some((
            StatusCode::TOO_MANY_REQUESTS,
            json!({ "Fault": { "Error": [{ "code": "3001" }] } }),
        ));
        assert_eq!(ledger.catalog().await.unwrap_err().code, Code::Concurrency);

        handle.abort();
    }

    #[tokio::test]
    async fn catalog_handles_large_realistic_vendor_pages_and_enforces_read_cap() {
        // 750 realistic ~1.6 KB QBO vendor payloads (~1.2 MB total JSON), which
        // would overflow a 1 MB single page at 1000/page, cleanly paged at DEFAULT_PAGE_SIZE (200).
        let address_blob = "1234 Industrial Quarry Road, Suite 400, Austin, TX 78701, USA";
        let notes_blob =
            "Heavy equipment hauling, aggregate transport, and site maintenance vendor. "
                .repeat(15);
        let vendors: Vec<Value> = (1..=750)
            .map(|i| {
                json!({
                    "Id": i.to_string(),
                    "DisplayName": format!("Vendor {i:04} Operations LLC"),
                    "CompanyName": format!("Vendor {i:04} Operations LLC"),
                    "Active": i % 10 != 0,
                    "Balance": 0,
                    "PrimaryEmailAddr": { "Address": format!("ap-{i}@vendor.example") },
                    "PrimaryPhone": { "FreeFormNumber": "(512) 555-0199" },
                    "BillAddr": {
                        "Id": format!("addr-{i}"),
                        "Line1": address_blob,
                        "City": "Austin",
                        "CountrySubDivisionCode": "TX",
                        "PostalCode": "78701",
                        "Country": "USA"
                    },
                    "TermRef": { "value": "3", "name": "Net 30" },
                    "CurrencyRef": { "value": "USD", "name": "United States Dollar" },
                    "Notes": notes_blob,
                    "MetaData": {
                        "CreateTime": "2024-01-15T10:00:00-06:00",
                        "LastUpdatedTime": "2026-06-01T14:30:00-05:00"
                    }
                })
            })
            .collect();
        let approx_total_bytes = serde_json::to_vec(&vendors).unwrap().len();
        assert!(
            approx_total_bytes > 1_048_576,
            "fixture must exceed 1 MiB total to exercise multi-page realistic payloads (got {approx_total_bytes})"
        );

        let state = Arc::new(Mutex::new(FakeQboState {
            home_currency: Some("USD".into()),
            vendors_override: Some(vendors),
            ..Default::default()
        }));
        let (origin, handle) = spawn_fake(state.clone()).await;
        let oauth = QboOAuth::sandbox_at(
            &origin,
            "cid",
            "csec",
            "https://app.payvy.example/settings/ledger",
        )
        .unwrap();
        let ledger = oauth.build_ledger("qbo-access-1", "934145001").unwrap();

        let cat = ledger.catalog().await.unwrap();
        assert_eq!(cat.vendors.len(), 750);
        assert_eq!(cat.vendors.iter().filter(|v| v.archived).count(), 75);
        assert_eq!(cat.vendors[0].id, "1");
        assert_eq!(cat.vendors[749].id, "750");

        let vendor_pages: Vec<String> = state
            .lock()
            .unwrap()
            .seen_queries
            .iter()
            .filter(|q| q.contains("FROM Vendor"))
            .cloned()
            .collect();
        assert_eq!(
            vendor_pages,
            vec![
                format!(
                    "SELECT * FROM Vendor WHERE Active IN (true, false) ORDERBY Id STARTPOSITION 1 MAXRESULTS {DEFAULT_PAGE_SIZE}"
                ),
                format!(
                    "SELECT * FROM Vendor WHERE Active IN (true, false) ORDERBY Id STARTPOSITION 201 MAXRESULTS {DEFAULT_PAGE_SIZE}"
                ),
                format!(
                    "SELECT * FROM Vendor WHERE Active IN (true, false) ORDERBY Id STARTPOSITION 401 MAXRESULTS {DEFAULT_PAGE_SIZE}"
                ),
                format!(
                    "SELECT * FROM Vendor WHERE Active IN (true, false) ORDERBY Id STARTPOSITION 601 MAXRESULTS {DEFAULT_PAGE_SIZE}"
                ),
            ]
        );

        // Single response exceeding MAX_READ_BYTES is still strictly rejected.
        state.lock().unwrap().oversized_query = true;
        let err = ledger.catalog().await.unwrap_err();
        assert_eq!(err.code, Code::Timeout);

        handle.abort();
    }

    #[derive(Default)]
    struct WriteFakeState {
        next_id: u64,
        bills: HashMap<String, Value>,
        payments: HashMap<String, Value>,
        vendor_credits: HashMap<String, Value>,
        attachables: HashMap<String, Value>,
        post_bill_calls: usize,
        post_payment_calls: usize,
        post_vc_calls: usize,
        upload_calls: usize,
        seen_request_ids: Vec<(String, String)>,
        call_log: Vec<String>,
        fail_after_bill_create: bool,
        fail_after_payment_create: bool,
        fail_after_vc_create: bool,
        fail_after_upload: bool,
        next_stale_token: bool,
        next_fault: Option<(StatusCode, Value)>,
    }

    impl WriteFakeState {
        fn alloc_id(&mut self) -> String {
            self.next_id += 1;
            (1000 + self.next_id).to_string()
        }
    }

    fn fault_610() -> (StatusCode, Json<Value>) {
        (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "Fault": {
                    "Error": [{ "code": "610", "Message": "Object Not Found", "Detail": "PRIVATE-610" }]
                }
            })),
        )
    }

    fn fault_5010() -> (StatusCode, Json<Value>) {
        (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "Fault": {
                    "Error": [{ "code": "5010", "Message": "Stale Object Error", "Detail": "PRIVATE-5010" }]
                }
            })),
        )
    }

    async fn spawn_write_fake(
        state: Arc<Mutex<WriteFakeState>>,
    ) -> (String, tokio::task::JoinHandle<()>) {
        use axum::extract::Path;
        let app = Router::new()
            .route(
                "/v3/company/{realm}/bill/{id}",
                get(
                    |State(st): State<Arc<Mutex<WriteFakeState>>>,
                     Path((_realm, id)): Path<(String, String)>| async move {
                        let s = st.lock().unwrap();
                        match s.bills.get(&id) {
                            Some(b) => (StatusCode::OK, Json(json!({ "Bill": b }))),
                            None => fault_610(),
                        }
                    },
                ),
            )
            .route(
                "/v3/company/{realm}/bill",
                post(
                    |State(st): State<Arc<Mutex<WriteFakeState>>>,
                     Query(params): Query<HashMap<String, String>>,
                     Json(mut body): Json<Value>| async move {
                        let mut s = st.lock().unwrap();
                        if let Some(req_id) = params.get("requestid") {
                            s.seen_request_ids.push(("bill".into(), req_id.clone()));
                        }
                        if let Some((code, val)) = s.next_fault.take() {
                            return (code, Json(val));
                        }
                        if params.get("operation").map(String::as_str) == Some("delete") {
                            let id = body["Id"].as_str().unwrap_or("").to_owned();
                            s.call_log.push(format!("delete_bill:{id}"));
                            if s.next_stale_token {
                                s.next_stale_token = false;
                                if let Some(b) = s.bills.get_mut(&id) {
                                    b["SyncToken"] = json!("2");
                                }
                                return fault_5010();
                            }
                            if s.bills.remove(&id).is_none() {
                                return fault_610();
                            }
                            return (
                                StatusCode::OK,
                                Json(json!({ "Bill": { "Id": id, "status": "Deleted" } })),
                            );
                        }
                        s.post_bill_calls += 1;
                        let id = s.alloc_id();
                        s.call_log.push(format!("create_bill:{id}"));
                        // Compute TotalAmt from Line[] like real QBO does.
                        let total: f64 = body
                            .get("Line")
                            .and_then(Value::as_array)
                            .map(|lines| {
                                lines
                                    .iter()
                                    .filter_map(|l| l.get("Amount").and_then(Value::as_f64))
                                    .sum()
                            })
                            .unwrap_or(0.0);
                        body["Id"] = json!(id);
                        body["SyncToken"] = json!("0");
                        body["TotalAmt"] = json!((total * 100.0).round() / 100.0);
                        s.bills.insert(id.clone(), body.clone());
                        if s.fail_after_bill_create {
                            s.fail_after_bill_create = false;
                            return (
                                StatusCode::SERVICE_UNAVAILABLE,
                                Json(json!({ "error": "transient_drop" })),
                            );
                        }
                        (StatusCode::OK, Json(json!({ "Bill": body })))
                    },
                ),
            )
            .route(
                "/v3/company/{realm}/billpayment/{id}",
                get(
                    |State(st): State<Arc<Mutex<WriteFakeState>>>,
                     Path((_realm, id)): Path<(String, String)>| async move {
                        let s = st.lock().unwrap();
                        match s.payments.get(&id) {
                            Some(p) => (StatusCode::OK, Json(json!({ "BillPayment": p }))),
                            None => fault_610(),
                        }
                    },
                ),
            )
            .route(
                "/v3/company/{realm}/billpayment",
                post(
                    |State(st): State<Arc<Mutex<WriteFakeState>>>,
                     Query(params): Query<HashMap<String, String>>,
                     Json(mut body): Json<Value>| async move {
                        let mut s = st.lock().unwrap();
                        if let Some(req_id) = params.get("requestid") {
                            s.seen_request_ids
                                .push(("billpayment".into(), req_id.clone()));
                        }
                        if let Some((code, val)) = s.next_fault.take() {
                            return (code, Json(val));
                        }
                        let op = params.get("operation").map(String::as_str);
                        let include = params.get("include").map(String::as_str);
                        if op == Some("delete") {
                            let id = body["Id"].as_str().unwrap_or("").to_owned();
                            s.call_log.push(format!("delete_billpayment:{id}"));
                            if s.payments.remove(&id).is_none() {
                                return fault_610();
                            }
                            return (
                                StatusCode::OK,
                                Json(json!({ "BillPayment": { "Id": id, "status": "Deleted" } })),
                            );
                        }
                        if op == Some("update") {
                            let id = body["Id"].as_str().unwrap_or("").to_owned();
                            if s.next_stale_token {
                                s.next_stale_token = false;
                                if let Some(p) = s.payments.get_mut(&id) {
                                    p["SyncToken"] = json!("5");
                                }
                                return fault_5010();
                            }
                            let updated = {
                                let Some(existing) = s.payments.get_mut(&id) else {
                                    return fault_610();
                                };
                                if include == Some("void") {
                                    existing["TotalAmt"] = json!(0);
                                    existing["Line"] = json!([]);
                                    let note = existing["PrivateNote"].as_str().unwrap_or("");
                                    existing["PrivateNote"] = json!(format!("{note} Voided"));
                                } else {
                                    if let Some(doc) = body.get("DocNumber") {
                                        existing["DocNumber"] = doc.clone();
                                    }
                                    if let Some(note) = body.get("PrivateNote") {
                                        existing["PrivateNote"] = note.clone();
                                    }
                                }
                                let tok: u64 = existing["SyncToken"]
                                    .as_str()
                                    .and_then(|t| t.parse().ok())
                                    .unwrap_or(0);
                                existing["SyncToken"] = json!((tok + 1).to_string());
                                existing.clone()
                            };
                            if include == Some("void") {
                                s.call_log.push(format!("void_billpayment:{id}"));
                            } else {
                                s.call_log.push(format!("update_billpayment:{id}"));
                            }
                            return (StatusCode::OK, Json(json!({ "BillPayment": updated })));
                        }
                        s.post_payment_calls += 1;
                        let id = s.alloc_id();
                        s.call_log.push(format!("create_billpayment:{id}"));
                        body["Id"] = json!(id);
                        body["SyncToken"] = json!("0");
                        s.payments.insert(id.clone(), body.clone());
                        if s.fail_after_payment_create {
                            s.fail_after_payment_create = false;
                            return (
                                StatusCode::INTERNAL_SERVER_ERROR,
                                Json(json!({ "error": "dropped" })),
                            );
                        }
                        (StatusCode::OK, Json(json!({ "BillPayment": body })))
                    },
                ),
            )
            .route(
                "/v3/company/{realm}/vendorcredit/{id}",
                get(
                    |State(st): State<Arc<Mutex<WriteFakeState>>>,
                     Path((_realm, id)): Path<(String, String)>| async move {
                        let s = st.lock().unwrap();
                        match s.vendor_credits.get(&id) {
                            Some(vc) => (StatusCode::OK, Json(json!({ "VendorCredit": vc }))),
                            None => fault_610(),
                        }
                    },
                ),
            )
            .route(
                "/v3/company/{realm}/vendorcredit",
                post(
                    |State(st): State<Arc<Mutex<WriteFakeState>>>,
                     Query(params): Query<HashMap<String, String>>,
                     Json(mut body): Json<Value>| async move {
                        let mut s = st.lock().unwrap();
                        if let Some(req_id) = params.get("requestid") {
                            s.seen_request_ids
                                .push(("vendorcredit".into(), req_id.clone()));
                        }
                        if params.get("operation").map(String::as_str) == Some("delete") {
                            let id = body["Id"].as_str().unwrap_or("").to_owned();
                            s.call_log.push(format!("delete_vendorcredit:{id}"));
                            if s.vendor_credits.remove(&id).is_none() {
                                return fault_610();
                            }
                            return (
                                StatusCode::OK,
                                Json(json!({ "VendorCredit": { "Id": id, "status": "Deleted" } })),
                            );
                        }
                        s.post_vc_calls += 1;
                        let id = s.alloc_id();
                        s.call_log.push(format!("create_vendorcredit:{id}"));
                        let total: f64 = body
                            .get("Line")
                            .and_then(Value::as_array)
                            .map(|lines| {
                                lines
                                    .iter()
                                    .filter_map(|l| l.get("Amount").and_then(Value::as_f64))
                                    .sum()
                            })
                            .unwrap_or(0.0);
                        body["Id"] = json!(id);
                        body["SyncToken"] = json!("0");
                        body["TotalAmt"] = json!((total * 100.0).round() / 100.0);
                        s.vendor_credits.insert(id.clone(), body.clone());
                        if s.fail_after_vc_create {
                            s.fail_after_vc_create = false;
                            return (
                                StatusCode::SERVICE_UNAVAILABLE,
                                Json(json!({ "error": "dropped_after_vc" })),
                            );
                        }
                        (StatusCode::OK, Json(json!({ "VendorCredit": body })))
                    },
                ),
            )
            .route(
                "/v3/company/{realm}/upload",
                post(
                    |State(st): State<Arc<Mutex<WriteFakeState>>>,
                     Query(params): Query<HashMap<String, String>>,
                     body: axum::body::Bytes| async move {
                        let mut s = st.lock().unwrap();
                        if let Some(req_id) = params.get("requestid") {
                            s.seen_request_ids.push(("upload".into(), req_id.clone()));
                        }
                        s.upload_calls += 1;
                        let text = String::from_utf8_lossy(&body);
                        // Extract JSON metadata from the first multipart part.
                        let meta_start = text.find('{').unwrap();
                        let meta_end = text[meta_start..].find("\r\n--").unwrap() + meta_start;
                        let mut meta: Value =
                            serde_json::from_str(&text[meta_start..meta_end]).unwrap();
                        let id = s.alloc_id();
                        meta["Id"] = json!(id);
                        s.attachables.insert(id.clone(), meta.clone());
                        if s.fail_after_upload {
                            s.fail_after_upload = false;
                            return (
                                StatusCode::SERVICE_UNAVAILABLE,
                                Json(json!({ "error": "dropped_after_upload" })),
                            );
                        }
                        (
                            StatusCode::OK,
                            Json(json!({ "AttachableResponse": [{ "Attachable": meta }] })),
                        )
                    },
                ),
            )
            .route(
                "/v3/company/{realm}/query",
                get(
                    |State(st): State<Arc<Mutex<WriteFakeState>>>,
                     Query(params): Query<HashMap<String, String>>| async move {
                        let s = st.lock().unwrap();
                        let sql = params.get("query").map(String::as_str).unwrap_or("");
                        let body = if sql.contains("FROM Bill ") {
                            let rows: Vec<Value> = s.bills.values().cloned().collect();
                            if rows.is_empty() {
                                json!({ "QueryResponse": {} })
                            } else {
                                json!({ "QueryResponse": { "Bill": rows } })
                            }
                        } else if sql.contains("FROM BillPayment ") {
                            let rows: Vec<Value> = s.payments.values().cloned().collect();
                            if rows.is_empty() {
                                json!({ "QueryResponse": {} })
                            } else {
                                json!({ "QueryResponse": { "BillPayment": rows } })
                            }
                        } else if sql.contains("FROM VendorCredit ") {
                            let rows: Vec<Value> = s.vendor_credits.values().cloned().collect();
                            if rows.is_empty() {
                                json!({ "QueryResponse": {} })
                            } else {
                                json!({ "QueryResponse": { "VendorCredit": rows } })
                            }
                        } else if sql.contains("FROM Attachable ") {
                            let rows: Vec<Value> = s.attachables.values().cloned().collect();
                            if rows.is_empty() {
                                json!({ "QueryResponse": {} })
                            } else {
                                json!({ "QueryResponse": { "Attachable": rows } })
                            }
                        } else {
                            json!({ "QueryResponse": {} })
                        };
                        (StatusCode::OK, Json(body))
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

    fn sample_bill_body(key: &str, amount: &str) -> BillBody {
        BillBody {
            external_key: key.into(),
            post_date: None,
            ap_account_id: Some("30".into()),
            service_period: None,
            vendor_external_id: "101".into(),
            subsidiary_id: "934145001".into(),
            invoice_number: "INV-VERY-LONG-INVOICE-NUMBER-99999".into(),
            invoice_date: "2027-02-01".into(),
            due_date: Some("2027-03-01".into()),
            memo: "Quarry crusher maintenance".into(),
            currency: "USD".into(),
            lines: vec![crate::BillLineBody {
                segment_ids: vec![],
                account_id: "40".into(),
                amount: amount.into(),
                memo: "Parts and labor".into(),
                department_id: Some("501".into()),
                class_id: Some("601".into()),
                location_id: None,
            }],
        }
    }

    #[tokio::test]
    async fn post_bill_idempotent_requestid_lookup_recovery_and_department_guard() {
        let state = Arc::new(Mutex::new(WriteFakeState::default()));
        let (origin, handle) = spawn_write_fake(state.clone()).await;
        let qbo = Qbo::sandbox_at(&origin, "934145001", "tok-1").unwrap();

        let body = sample_bill_body("payvy:bill:11111111-1111-1111-1111-111111111111", "250.50");
        let posted = qbo.post_bill(&body).await.unwrap();
        assert_eq!(posted.external_key, body.external_key);
        assert_eq!(state.lock().unwrap().post_bill_calls, 1);

        // Verify DocNumber truncated to 21 chars, APAccountRef, DepartmentRef, ClassRef, PrivateNote marker.
        {
            let s = state.lock().unwrap();
            let stored = &s.bills[&posted.external_id];
            assert_eq!(stored["DocNumber"], "INV-VERY-LONG-INVOICE");
            assert_eq!(stored["APAccountRef"]["value"], "30");
            assert_eq!(stored["DepartmentRef"]["value"], "501");
            assert_eq!(
                stored["Line"][0]["AccountBasedExpenseLineDetail"]["ClassRef"]["value"],
                "601"
            );
            assert!(
                stored["PrivateNote"]
                    .as_str()
                    .unwrap()
                    .starts_with("[payvy:bill:11111111-1111-1111-1111-111111111111]")
            );
            assert_eq!(s.seen_request_ids[0].0, "bill");
            assert_eq!(s.seen_request_ids[0].1.len(), 32);
        }

        // Repeat call adopts via lookup with ZERO second POST.
        let adopted = qbo.post_bill(&body).await.unwrap();
        assert_eq!(adopted.external_id, posted.external_id);
        assert_eq!(state.lock().unwrap().post_bill_calls, 1);

        // Same external_key with a different amount refuses as Conflict, never creating a duplicate.
        let mutated = sample_bill_body("payvy:bill:11111111-1111-1111-1111-111111111111", "999.00");
        let conflict = qbo.post_bill(&mutated).await.unwrap_err();
        assert_eq!(conflict.code, Code::Conflict);
        assert!(!conflict.write_link);
        assert_eq!(state.lock().unwrap().post_bill_calls, 1);

        // Unclear answer (503 after QBO persisted Bill): recovers immediately via lookup without duplicate.
        state.lock().unwrap().fail_after_bill_create = true;
        let body2 = sample_bill_body("payvy:bill:22222222-2222-2222-2222-222222222222", "120.00");
        let recovered = qbo.post_bill(&body2).await.unwrap();
        assert_eq!(state.lock().unwrap().post_bill_calls, 2);
        assert_eq!(state.lock().unwrap().bills.len(), 2);
        assert!(
            state
                .lock()
                .unwrap()
                .bills
                .contains_key(&recovered.external_id)
        );

        // Conflicting line departments refused locally with ZERO HTTP calls.
        let mut bad_dept =
            sample_bill_body("payvy:bill:33333333-3333-3333-3333-333333333333", "50.00");
        bad_dept.lines.push(crate::BillLineBody {
            segment_ids: vec![],
            account_id: "40".into(),
            amount: "50.00".into(),
            memo: "Second dept".into(),
            department_id: Some("502".into()),
            class_id: None,
            location_id: None,
        });
        assert_eq!(
            qbo.post_bill(&bad_dept).await.unwrap_err().code,
            Code::MissingField
        );
        assert_eq!(state.lock().unwrap().post_bill_calls, 2);

        // Fault 6210 -> PeriodClosed, 6140 -> DuplicateInvoice, no raw Intuit text echoed.
        state.lock().unwrap().next_fault = Some((
            StatusCode::BAD_REQUEST,
            json!({ "Fault": { "Error": [{ "code": "6210", "Detail": "SECRET-6210-PROSE" }] } }),
        ));
        let body3 = sample_bill_body("payvy:bill:44444444-4444-4444-4444-444444444444", "10.00");
        let closed_err = qbo.post_bill(&body3).await.unwrap_err();
        assert_eq!(closed_err.code, Code::PeriodClosed);
        assert!(!closed_err.detail.contains("SECRET-6210-PROSE"));

        state.lock().unwrap().next_fault = Some((
            StatusCode::BAD_REQUEST,
            json!({ "Fault": { "Error": [{ "code": "6140", "Detail": "SECRET-6140-PROSE" }] } }),
        ));
        let dup_err = qbo.post_bill(&body3).await.unwrap_err();
        assert_eq!(dup_err.code, Code::DuplicateInvoice);
        assert!(!dup_err.detail.contains("SECRET-6140-PROSE"));

        handle.abort();
    }

    #[tokio::test]
    async fn post_payment_check_and_credit_card_lookup_recovery_bank_ref_and_voids() {
        let state = Arc::new(Mutex::new(WriteFakeState::default()));
        let (origin, handle) = spawn_write_fake(state.clone()).await;
        let qbo = Qbo::sandbox_at(&origin, "934145001", "tok-1").unwrap();

        let bill = qbo
            .post_bill(&sample_bill_body(
                "payvy:bill:aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa",
                "300.00",
            ))
            .await
            .unwrap();

        // 1. Bank payment -> PayType: Check
        let bank_pay = PaymentBody {
            external_key: "payvy:payment:bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb".into(),
            bill_external_id: bill.external_id.clone(),
            vendor_external_id: "101".into(),
            subsidiary_id: "934145001".into(),
            account_id: "10".into(),
            ap_account_id: Some("30".into()),
            bank_account_type: Some("bank".into()),
            tran_date: "2027-02-05".into(),
            memo: "ach".into(),
            currency: "USD".into(),
            amount: "150.00".into(),
        };
        let p1 = qbo.post_payment(&bank_pay).await.unwrap();
        {
            let s = state.lock().unwrap();
            let stored = &s.payments[&p1.external_id];
            assert_eq!(stored["PayType"], "Check");
            assert_eq!(stored["CheckPayment"]["BankAccountRef"]["value"], "10");
            assert_eq!(stored["Line"][0]["LinkedTxn"][0]["TxnId"], bill.external_id);
        }

        // 2. Credit card payment + unclear answer (500 after QBO persisted) -> recovers with no duplicate!
        state.lock().unwrap().fail_after_payment_create = true;
        let cc_pay = PaymentBody {
            external_key: "payvy:payment:cccccccc-cccc-cccc-cccc-cccccccccccc".into(),
            bill_external_id: bill.external_id.clone(),
            vendor_external_id: "101".into(),
            subsidiary_id: "934145001".into(),
            account_id: "20".into(),
            ap_account_id: Some("30".into()),
            bank_account_type: Some("credit_card".into()),
            tran_date: "2027-02-06".into(),
            memo: "card".into(),
            currency: "USD".into(),
            amount: "150.00".into(),
        };
        let p2 = qbo.post_payment(&cc_pay).await.unwrap();
        {
            let s = state.lock().unwrap();
            assert_eq!(s.post_payment_calls, 2);
            let stored = &s.payments[&p2.external_id];
            assert_eq!(stored["PayType"], "CreditCard");
            assert_eq!(stored["CreditCardPayment"]["CCAccountRef"]["value"], "20");
        }

        // 3. Bank reference sparse update retries on 5010 Stale Object Error and preserves Payvy marker.
        state.lock().unwrap().next_stale_token = true;
        qbo.set_bank_reference(
            &bank_pay.external_key,
            Some(&p1.external_id),
            "ACH-TRACE-8842",
        )
        .await
        .unwrap();
        {
            let s = state.lock().unwrap();
            let stored = &s.payments[&p1.external_id];
            assert_eq!(stored["DocNumber"], "ACH-TRACE-8842");
            let note = stored["PrivateNote"].as_str().unwrap();
            assert!(note.contains("[payvy:payment:bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb]"));
            assert!(note.contains("Bank ref: ACH-TRACE-8842"));
        }
        // Repeat set_bank_reference is a no-op.
        let before_updates = state.lock().unwrap().call_log.len();
        qbo.set_bank_reference(
            &bank_pay.external_key,
            Some(&p1.external_id),
            "ACH-TRACE-8842",
        )
        .await
        .unwrap();
        assert_eq!(state.lock().unwrap().call_log.len(), before_updates);

        // 4. Void payment retries on 5010 and repeat void is idempotent; void bill deletes and repeat succeeds on 610.
        state.lock().unwrap().next_stale_token = true;
        qbo.void_payment(&p1.external_id).await.unwrap();
        let after_void = state.lock().unwrap().call_log.len();
        qbo.void_payment(&p1.external_id).await.unwrap();
        assert_eq!(state.lock().unwrap().call_log.len(), after_void);

        qbo.void_payment(&p2.external_id).await.unwrap();
        state.lock().unwrap().next_stale_token = true;
        qbo.void_bill(&bill.external_id).await.unwrap();
        assert!(!state.lock().unwrap().bills.contains_key(&bill.external_id));
        // Repeat void_bill succeeds when QBO confirms 610 Object Not Found.
        qbo.void_bill(&bill.external_id).await.unwrap();

        handle.abort();
    }

    #[tokio::test]
    async fn post_credit_adjustment_attach_file_and_void_credit_idempotency() {
        let state = Arc::new(Mutex::new(WriteFakeState::default()));
        let (origin, handle) = spawn_write_fake(state.clone()).await;
        let qbo = Qbo::sandbox_at(&origin, "934145001", "tok-1").unwrap();

        let bill = qbo
            .post_bill(&sample_bill_body(
                "payvy:bill:dddddddd-dddd-dddd-dddd-dddddddddddd",
                "400.00",
            ))
            .await
            .unwrap();

        // 1. Attach file with unclear-answer recovery, idempotent replay, and different-bytes conflict.
        state.lock().unwrap().fail_after_upload = true;
        let file_id = qbo
            .attach_file(&bill.external_id, "invoice.pdf", b"%PDF-1.7 sample")
            .await
            .unwrap();
        assert_eq!(state.lock().unwrap().upload_calls, 1);

        let replay_file_id = qbo
            .attach_file(&bill.external_id, "invoice.pdf", b"%PDF-1.7 sample")
            .await
            .unwrap();
        assert_eq!(replay_file_id, file_id);
        assert_eq!(state.lock().unwrap().upload_calls, 1);

        let file_conflict = qbo
            .attach_file(&bill.external_id, "invoice.pdf", b"%PDF-1.7 DIFFERENT")
            .await
            .unwrap_err();
        assert_eq!(file_conflict.code, Code::Conflict);
        assert_eq!(state.lock().unwrap().upload_calls, 1);

        // 2. Credit adjustment creates VendorCredit + $0 BillPayment; recovers on timeout after VC create.
        state.lock().unwrap().fail_after_vc_create = true;
        let adj = CreditAdjustment {
            external_key: "payvy:bill-credit:dddddddd-dddd-dddd-dddd-dddddddddddd:7".into(),
            bill_external_id: bill.external_id.clone(),
            paid_on: NaiveDate::from_ymd_opt(2027, 2, 10).unwrap(),
            credits: vec![crate::CreditLine {
                credit_id: uuid::Uuid::nil(),
                credit_number: "CM-100".into(),
                amount_cents: 5_000,
            }],
        };
        let posted_adj = qbo.post_credit_adjustment(&adj).await.unwrap();
        assert!(posted_adj.external_id.starts_with("vc:"));
        assert!(posted_adj.external_id.contains("|bp:"));
        assert_eq!(state.lock().unwrap().post_vc_calls, 1);
        assert_eq!(state.lock().unwrap().post_payment_calls, 1);

        // Repeat adopts both VendorCredit and $0 BillPayment without extra POSTs.
        let replay_adj = qbo.post_credit_adjustment(&adj).await.unwrap();
        assert_eq!(replay_adj.external_id, posted_adj.external_id);
        assert_eq!(state.lock().unwrap().post_vc_calls, 1);
        assert_eq!(state.lock().unwrap().post_payment_calls, 1);

        // 3. Voiding credit adjustment deletes $0 BillPayment first, then VendorCredit; repeat succeeds.
        qbo.void_credit_adjustment(&posted_adj.external_id)
            .await
            .unwrap();
        assert!(state.lock().unwrap().payments.is_empty());
        assert!(state.lock().unwrap().vendor_credits.is_empty());
        qbo.void_credit_adjustment(&posted_adj.external_id)
            .await
            .unwrap();

        handle.abort();
    }

    #[test]
    fn realm_id_and_sandbox_origin_fail_closed() {
        assert!(Qbo::new(QboEnvironment::Production, "../evil", "tok").is_err());
        assert!(Qbo::new(QboEnvironment::Production, "abc", "tok").is_err());
        assert!(Qbo::new(QboEnvironment::Production, "", "tok").is_err());
        assert!(Qbo::sandbox_at("https://evil.example", "12345", "tok").is_err());
        assert!(
            QboOAuth::sandbox_at(
                "http://10.0.0.1:8080",
                "cid",
                "sec",
                "https://app.payvy.example/settings/ledger"
            )
            .is_err()
        );
    }

    #[tokio::test]
    #[ignore = "requires PAYVY_QBO_SANDBOX_ACCESS_TOKEN and PAYVY_QBO_SANDBOX_REALM_ID"]
    async fn local_qbo_sandbox_catalog() {
        let token = std::env::var("PAYVY_QBO_SANDBOX_ACCESS_TOKEN")
            .expect("PAYVY_QBO_SANDBOX_ACCESS_TOKEN");
        let realm =
            std::env::var("PAYVY_QBO_SANDBOX_REALM_ID").expect("PAYVY_QBO_SANDBOX_REALM_ID");
        let qbo = Qbo::new(QboEnvironment::Sandbox, &realm, &token).unwrap();
        let catalog = qbo.catalog().await.unwrap();
        assert!(!catalog.accounts.is_empty());
    }
}
