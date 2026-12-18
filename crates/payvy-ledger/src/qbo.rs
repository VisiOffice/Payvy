//! QuickBooks Online OAuth 2.0 client and read-only catalog adapter (#276).
//!
//! Write operations (posting bills, payments, attachments, credits, and voids)
//! return `Code::Unsupported` until #277. Credentials are installed as
//! sensitive HTTP headers and neither `QboOAuth` nor `Qbo` implements `Debug`
//! or `Serialize`. Raw Intuit error prose never enters Payvy errors or history.

use std::future::Future;
use std::pin::Pin;

use base64::Engine as _;
use chrono::NaiveDate;
use reqwest::{Client, Method, Url, header};
use serde_json::{Value, json};

use crate::oauth::{DiscoveredEntity, LedgerOAuthProvider, OAuthCall, OAuthError, OAuthTokens};
use crate::{
    BillBody, Capabilities, Catalog, CatalogAccount, CatalogPeriod, CatalogSegment, CatalogVendor,
    Code, CreditAdjustment, LEDGER_CALL_TIMEOUT, Ledger, LedgerError, PaymentBody, Posted,
    Provider,
};

type Call<'a, T> = Pin<Box<dyn Future<Output = Result<T, LedgerError>> + Send + 'a>>;

const SCOPE: &str = "com.intuit.quickbooks.accounting";
const MINOR_VERSION: &str = "75";
const AUTHORIZE_URL: &str = "https://appcenter.intuit.com/connect/oauth2";
const TOKEN_URL: &str = "https://oauth.platform.intuit.com/oauth2/v1/tokens/bearer";
const REVOKE_URL: &str = "https://developer.api.intuit.com/v2/oauth2/tokens/revoke";
const PROD_API_ORIGIN: &str = "https://quickbooks.api.intuit.com";
const SANDBOX_API_ORIGIN: &str = "https://sandbox-quickbooks.api.intuit.com";

const MAX_WRITE_BYTES: usize = 65_536;
const MAX_READ_BYTES: usize = 4 * 1024 * 1024;
const DEFAULT_PAGE_SIZE: usize = 200;
const MAX_PAGES: usize = 500;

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
        let bytes = read_bounded(&mut response, MAX_WRITE_BYTES)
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
        let mut url = self
            .api_origin
            .join(path)
            .map_err(|_| LedgerError::new(Code::MissingField, "Invalid QuickBooks API path"))?;
        {
            let mut pairs = url.query_pairs_mut();
            for (k, v) in query {
                pairs.append_pair(k, v);
            }
            pairs.append_pair("minorversion", MINOR_VERSION);
        }
        let mut response = self
            .client
            .request(Method::GET, url)
            .send()
            .await
            .map_err(qbo_transport_error)?;
        let status = response.status();
        let bytes = read_bounded(&mut response, MAX_READ_BYTES)
            .await
            .map_err(|_| {
                LedgerError::new(
                    Code::Timeout,
                    "QuickBooks Online response was too large or interrupted; try again",
                )
            })?;
        if status.is_redirection() {
            return Err(LedgerError::new(
                Code::NeedsAuth,
                "QuickBooks Online redirected the request unexpectedly",
            ));
        }
        let parsed = serde_json::from_slice::<Value>(&bytes).ok();
        if !status.is_success() {
            return Err(qbo_response_error(status.as_u16(), parsed.as_ref()));
        }
        parsed.ok_or_else(|| {
            LedgerError::new(
                Code::Timeout,
                "QuickBooks Online returned an unreadable response; try again",
            )
        })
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
        let path = format!("/v3/company/{}/query", self.realm_id);
        let mut out = Vec::new();
        for page in 0..MAX_PAGES {
            let start = page * self.page_size + 1;
            let sql = format!(
                "SELECT * FROM {entity} WHERE Active IN (true, false) ORDERBY Id STARTPOSITION {start} MAXRESULTS {}",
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
            })
        })
    }

    fn post_bill<'a>(&'a self, _body: &'a BillBody) -> Call<'a, Posted> {
        Box::pin(async { Err(unsupported()) })
    }

    fn post_payment<'a>(&'a self, _body: &'a PaymentBody) -> Call<'a, Posted> {
        Box::pin(async { Err(unsupported()) })
    }

    fn post_credit_adjustment<'a>(&'a self, _body: &'a CreditAdjustment) -> Call<'a, Posted> {
        Box::pin(async { Err(unsupported()) })
    }

    fn void_credit_adjustment<'a>(&'a self, _external_id: &'a str) -> Call<'a, ()> {
        Box::pin(async { Err(unsupported()) })
    }

    fn void_bill<'a>(&'a self, _external_id: &'a str) -> Call<'a, ()> {
        Box::pin(async { Err(unsupported()) })
    }

    fn void_payment<'a>(&'a self, _external_id: &'a str) -> Call<'a, ()> {
        Box::pin(async { Err(unsupported()) })
    }

    fn set_document_link<'a>(&'a self, _bill_external_key: &'a str, _url: &'a str) -> Call<'a, ()> {
        Box::pin(async { Err(unsupported()) })
    }

    fn set_bank_reference<'a>(
        &'a self,
        _payment_external_key: &'a str,
        _reference: &'a str,
    ) -> Call<'a, ()> {
        Box::pin(async { Err(unsupported()) })
    }

    fn attach_file<'a>(
        &'a self,
        _bill_external_id: &'a str,
        _name: &'a str,
        _bytes: &'a [u8],
    ) -> Call<'a, String> {
        Box::pin(async { Err(unsupported()) })
    }
}

fn unsupported() -> LedgerError {
    LedgerError::new(
        Code::Unsupported,
        "QuickBooks Online posting is not enabled yet",
    )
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

fn qbo_response_error(status: u16, body: Option<&Value>) -> LedgerError {
    let fault_code = body
        .and_then(|v| v.pointer("/Fault/Error/0/code"))
        .and_then(|v| v.as_str());
    if status == 401 || matches!(fault_code, Some("3200" | "3100")) {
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
