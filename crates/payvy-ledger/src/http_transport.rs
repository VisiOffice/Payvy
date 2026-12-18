//! Shared HTTPS transport helpers for API-key-with-origin ledger adapters
//! (`VisiBooks` and `OpenHttp`). Enforces HTTPS-only origins (with a debug-only
//! loopback allowance), sensitive bearer credentials, pinned DNS resolution,
//! disabled HTTP proxies, no redirects, bounded timeouts, bounded response
//! reads, and fixed safe error messages so raw upstream text never enters bill
//! history or events.

use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use chrono::NaiveDate;
use reqwest::{
    Client, Method, Url,
    header::{self, HeaderName, HeaderValue},
};
use serde_json::Value;

use crate::{
    CatalogAccount, CatalogPeriod, CatalogSegment, CatalogVendor, Code, LEDGER_CALL_TIMEOUT,
    LedgerError,
};

pub const MAX_WRITE_BYTES: usize = 65_536;
pub const MAX_CATALOG_PAGE_BYTES: usize = 1_048_576;
pub const CATALOG_PAGE_LIMIT: usize = 100;
pub const MAX_CATALOG_PAGES: usize = 200;
pub const MAX_CATALOG_ROWS_PER_LIST: usize = 20_000;
pub const CATALOG_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
pub const CATALOG_SYNC_TIMEOUT: Duration = Duration::from_secs(120);

/// Parse and validate a ledger origin URL.
///
/// Only `https://` origins without embedded credentials, query strings,
/// fragments, or path segments are accepted. When `local_test` is true in
/// debug/test builds, plain `http://` is permitted when either the host is a
/// literal loopback host (`127.0.0.1`, `[::1]`, or `localhost`) OR `pinned`
/// targets a loopback `SocketAddr`.
pub fn parse_origin(
    origin: &str,
    local_test: bool,
    pinned: Option<SocketAddr>,
    label: &str,
) -> Result<Url, LedgerError> {
    let base = Url::parse(origin)
        .map_err(|_| LedgerError::new(Code::MissingField, format!("Invalid {label} origin")))?;
    let allow_loopback = local_test && cfg!(any(test, debug_assertions));
    let host_is_loopback = matches!(
        base.host_str(),
        Some("127.0.0.1" | "[::1]" | "::1" | "localhost")
    );
    let pinned_is_loopback = pinned.is_some_and(|addr| addr.ip().is_loopback());
    let loopback =
        allow_loopback && base.scheme() == "http" && (host_is_loopback || pinned_is_loopback);
    if (base.scheme() != "https" && !loopback)
        || base.host_str().is_none()
        || !base.username().is_empty()
        || base.password().is_some()
        || base.query().is_some()
        || base.fragment().is_some()
        || base.path() != "/"
    {
        return Err(LedgerError::new(
            Code::MissingField,
            format!("{label} requires an HTTPS origin without credentials or a path"),
        ));
    }
    Ok(base)
}

/// Build a hardened `reqwest::Client` with a sensitive `Authorization: Bearer`
/// header, entity scoping header, proxies disabled, no redirects, bounded
/// connect/request timeouts, and optional DNS pinning to a pre-checked
/// `SocketAddr`.
pub fn build_bearer_client(
    base: &Url,
    token: &str,
    entity_header: HeaderName,
    entity: &str,
    pinned: Option<SocketAddr>,
    label: &str,
) -> Result<Client, LedgerError> {
    let mut headers = header::HeaderMap::new();
    let mut auth = HeaderValue::from_str(&format!("Bearer {token}"))
        .map_err(|_| LedgerError::new(Code::NeedsAuth, format!("Invalid {label} API key")))?;
    auth.set_sensitive(true);
    headers.insert(header::AUTHORIZATION, auth);
    headers.insert(
        entity_header,
        HeaderValue::from_str(entity)
            .map_err(|_| LedgerError::new(Code::MissingField, "Invalid entity"))?,
    );
    headers.insert(header::ACCEPT, HeaderValue::from_static("application/json"));
    let mut builder = Client::builder()
        .default_headers(headers)
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .connect_timeout(CATALOG_CONNECT_TIMEOUT)
        .timeout(LEDGER_CALL_TIMEOUT);
    if let Some(addr) = pinned
        && let Some(host) = base.host_str()
    {
        let bare = host.trim_start_matches('[').trim_end_matches(']');
        if bare.parse::<IpAddr>().is_err() {
            builder = builder.resolve(bare, addr);
        }
    }
    builder.build().map_err(|_| {
        LedgerError::new(
            Code::MissingField,
            format!("Could not configure {label} client"),
        )
    })
}

/// Send an optional JSON body and stream a bounded JSON response.
pub async fn send_json(
    client: &Client,
    base: &Url,
    method: Method,
    path: &str,
    body: Option<&Value>,
    cap: usize,
    label: &str,
) -> Result<Value, LedgerError> {
    let url = base
        .join(path)
        .map_err(|_| LedgerError::new(Code::MissingField, "Invalid ledger path"))?;
    let mut request = client.request(method, url);
    if let Some(body) = body {
        request = request.json(body);
    }
    execute_bounded_json(request, cap, label).await
}

/// Send raw bytes with `PUT`, explicit content type, and optional extra
/// headers, streaming a bounded JSON response.
#[allow(clippy::too_many_arguments)]
pub async fn put_bytes(
    client: &Client,
    base: &Url,
    path: &str,
    content_type: &'static str,
    extra_headers: &[(HeaderName, HeaderValue)],
    bytes: Vec<u8>,
    cap: usize,
    label: &str,
) -> Result<Value, LedgerError> {
    let url = base
        .join(path)
        .map_err(|_| LedgerError::new(Code::MissingField, "Invalid ledger path"))?;
    let mut request = client
        .request(Method::PUT, url)
        .header(header::CONTENT_TYPE, content_type);
    for (name, value) in extra_headers {
        request = request.header(name, value);
    }
    execute_bounded_json(request.body(bytes), cap, label).await
}

async fn execute_bounded_json(
    request: reqwest::RequestBuilder,
    cap: usize,
    label: &str,
) -> Result<Value, LedgerError> {
    let mut response = request.send().await.map_err(|_| transport_error(label))?;
    let status = response.status();
    // Never buffer arbitrary upstream pages or reflect their content into
    // Payvy's history. Oversized or unreadable answers stay retryable with the
    // same idempotency key.
    if response
        .content_length()
        .is_some_and(|len| len as usize > cap)
    {
        return Err(LedgerError::new(
            Code::Timeout,
            format!("{label} response was too large; retry the same request"),
        ));
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| transport_error(label))? {
        if bytes.len() + chunk.len() > cap {
            return Err(LedgerError::new(
                Code::Timeout,
                format!("{label} response was too large; retry the same request"),
            ));
        }
        bytes.extend_from_slice(&chunk);
    }
    if status.is_redirection() {
        return Err(LedgerError::new(
            Code::NeedsAuth,
            format!("{label} redirected the request; check its origin"),
        ));
    }
    let parsed = serde_json::from_slice::<Value>(&bytes).ok();
    if !status.is_success() {
        return Err(response_error(
            status.as_u16(),
            parsed
                .as_ref()
                .and_then(|v| v.pointer("/error/code"))
                .and_then(Value::as_str),
            label,
        ));
    }
    parsed.ok_or_else(|| {
        LedgerError::new(
            Code::Timeout,
            format!("{label} returned an unreadable response; retry the same request"),
        )
    })
}

pub fn transport_error(label: &str) -> LedgerError {
    LedgerError::new(
        Code::Timeout,
        format!("{label} could not confirm the request; retry with the same key"),
    )
}

pub fn response_error(status: u16, code: Option<&str>, label: &str) -> LedgerError {
    let (code, message) = match (status, code) {
        (401 | 403, _) | (_, Some("NEEDS_AUTH" | "UNAUTHORIZED")) => (
            Code::NeedsAuth,
            format!("Check {label} credentials, entity access, and write permission"),
        ),
        (429 | 503, _) | (_, Some("BUSY" | "CONCURRENCY" | "RATE_LIMITED")) => (
            Code::Concurrency,
            format!("{label} is busy; retry the same request"),
        ),
        (501, _) | (_, Some("NOT_SUPPORTED" | "UNSUPPORTED")) => (
            Code::Unsupported,
            format!("This operation is not supported by {label}"),
        ),
        (_, Some("PERIOD_CLOSED")) => (
            Code::PeriodClosed,
            "Choose an open accounting period".to_owned(),
        ),
        (_, Some("UNKNOWN_ACCOUNT")) => (
            Code::UnknownAccount,
            format!("Choose an active {label} account"),
        ),
        (_, Some("VENDOR_UNLINKED")) => {
            (Code::VendorUnlinked, format!("Link this vendor to {label}"))
        }
        (_, Some("CURRENCY")) => (
            Code::Currency,
            "The ledger currency is not supported".to_owned(),
        ),
        (_, Some("DUPLICATE_INVOICE")) => (
            Code::DuplicateInvoice,
            format!("This vendor invoice already exists in {label}"),
        ),
        (_, Some("MISSING_FIELD" | "VALIDATION_ERROR")) => (
            Code::MissingField,
            format!("Check required {label} fields and coding"),
        ),
        (500..=599, _) => (
            Code::Timeout,
            format!("{label} did not confirm the request; retry the same key"),
        ),
        _ => (
            Code::Conflict,
            format!("{label} refused this operation; reconcile the existing record"),
        ),
    };
    LedgerError::new(code, message)
}

/// Validate a deterministic Payvy external key before putting it in a URL path.
pub fn validate_external_key(value: &str) -> Result<(), LedgerError> {
    if value.is_empty()
        || value.len() > 200
        || !value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b":_-".contains(&b))
    {
        return Err(LedgerError::new(Code::MissingField, "Invalid external key"));
    }
    Ok(())
}

pub fn unreadable(label: &str, what: &str) -> LedgerError {
    LedgerError::new(
        Code::Timeout,
        format!("{label} returned {what}; try the sync again"),
    )
}

/// An id or code as text: supports both strings and numbers from JSON ledgers.
pub fn text(row: &Value, field: &str) -> Option<String> {
    match row.get(field)? {
        Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_owned()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

pub fn required(row: &Value, field: &str, label: &str) -> Result<String, LedgerError> {
    text(row, field).ok_or_else(|| unreadable(label, &format!("a row without {field}")))
}

pub fn flag(row: &Value, field: &str) -> bool {
    row.get(field).and_then(Value::as_bool).unwrap_or(false)
}

pub fn date(value: &Value, field: &str, label: &str) -> Result<NaiveDate, LedgerError> {
    value
        .as_str()
        .and_then(|s| NaiveDate::parse_from_str(s, "%Y-%m-%d").ok())
        .ok_or_else(|| unreadable(label, &format!("an unreadable {field}")))
}

pub fn parse_account(row: &Value, label: &str) -> Result<CatalogAccount, LedgerError> {
    Ok(CatalogAccount {
        id: required(row, "id", label)?,
        number: text(row, "number"),
        name: text(row, "name").unwrap_or_default(),
        account_type: required(row, "account_type", label)?,
        sub_type: text(row, "sub_type"),
        active: flag(row, "active"),
        required_segment_type_ids: row
            .get("required_segment_type_ids")
            .and_then(Value::as_array)
            .map(|ids| {
                ids.iter()
                    .filter_map(|v| match v {
                        Value::Number(n) => Some(n.to_string()),
                        Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_owned()),
                        _ => None,
                    })
                    .collect()
            })
            .unwrap_or_default(),
    })
}

pub fn parse_period(row: &Value, label: &str) -> Result<CatalogPeriod, LedgerError> {
    Ok(CatalogPeriod {
        id: required(row, "id", label)?,
        name: text(row, "name").unwrap_or_default(),
        start: date(
            row.get("start_date").unwrap_or(&Value::Null),
            "start_date",
            label,
        )?,
        end: date(
            row.get("end_date").unwrap_or(&Value::Null),
            "end_date",
            label,
        )?,
        status: required(row, "status", label)?,
    })
}

pub fn parse_vendor(row: &Value, label: &str) -> Result<CatalogVendor, LedgerError> {
    Ok(CatalogVendor {
        id: required(row, "id", label)?,
        name: text(row, "name").unwrap_or_default(),
        email: text(row, "email"),
        archived: flag(row, "archived"),
        ap_owner: text(row, "ap_owner"),
        default_expense_account_id: text(row, "default_expense_account_id"),
        currency: text(row, "currency"),
        external_source: text(row, "external_source"),
        // Compared exactly, as the ledger stores it: not trimmed.
        external_id: row.get("external_id").and_then(|v| match v {
            Value::String(s) if !s.is_empty() => Some(s.clone()),
            Value::Number(n) => Some(n.to_string()),
            _ => None,
        }),
    })
}

pub fn parse_segment(row: &Value, label: &str) -> Result<CatalogSegment, LedgerError> {
    let kind = row.get("segment_type").unwrap_or(&Value::Null);
    Ok(CatalogSegment {
        id: required(row, "id", label)?,
        name: text(row, "name").unwrap_or_default(),
        code: text(row, "code"),
        active: flag(row, "active"),
        accepts_postings: flag(row, "accepts_postings"),
        type_id: required(kind, "id", label)?,
        type_name: text(kind, "name").unwrap_or_default(),
    })
}

/// Percent-encode a single URL path or query component (RFC 3986 unreserved
/// characters are kept literal; everything else is `%XX`).
pub fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}
