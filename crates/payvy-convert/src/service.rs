//! The `payvy-converter` HTTP service: one authenticated endpoint,
//! `POST /convert`, and `GET /health`. It holds nothing but the caller
//! token, keeps no file after answering, and answers only a verdict —
//! never file contents, never LibreOffice's or ClamAV's output. Signed
//! links and the token never reach a log, result or error.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use payvy_domain::documents::{Kind, OfficeKind};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

use crate::convert::{ConvertError, ConvertLimits, Limiter, PdfConverter};
use crate::fetch::{self, FetchError};
use crate::scan::{Scanner, Verdict};

/// The longest one request may run, download to upload. It is
/// shorter than the caller's own limit, so the caller's deadline
/// never fires first; a caller may ask for less (clamped to this).
pub const MAX_DEADLINE: Duration = Duration::from_secs(75);
const MIN_DEADLINE: Duration = Duration::from_secs(5);
/// The request body is three short fields and two links.
const MAX_BODY_BYTES: usize = 8 * 1024;
/// How long a `/health` scanner result is reused.
const HEALTH_CACHE: Duration = Duration::from_secs(30);

/// Settings, all from the environment (see `docs/converter.md`).
#[derive(Clone)]
pub struct Settings {
    pub token: String,
    pub storage_host: String,
    pub concurrency: usize,
    pub allow_private_storage: bool,
}

pub struct Service {
    token: Arc<String>,
    storage_host: String,
    converter: Arc<dyn PdfConverter>,
    scanner: Option<Arc<Scanner>>,
    limiter: Arc<Limiter>,
    allow_private_storage: bool,
    scanner_health: Mutex<Option<(Instant, Option<bool>)>>,
}

impl Service {
    pub fn new(
        settings: Settings,
        converter: Arc<dyn PdfConverter>,
        scanner: Option<Scanner>,
    ) -> anyhow::Result<Self> {
        anyhow::ensure!(
            !settings.token.trim().is_empty(),
            "the converter token must not be empty"
        );
        anyhow::ensure!(
            !settings.storage_host.trim().is_empty(),
            "the converter storage host must not be empty"
        );
        Ok(Self {
            token: Arc::new(settings.token),
            storage_host: settings.storage_host,
            converter,
            scanner: scanner.map(Arc::new),
            limiter: Arc::new(Limiter::new(
                settings.concurrency,
                std::time::Duration::from_millis(0),
            )),
            allow_private_storage: settings.allow_private_storage,
            scanner_health: Mutex::new(None),
        })
    }

    /// Whether all converter programs look reachable, for `/health`.
    pub fn converters_healthy(&self) -> bool {
        self.converter.healthy()
    }

    /// Health of each converter program, for `/health`.
    pub fn programs_healthy(&self) -> Vec<(&'static str, bool)> {
        self.converter.program_health()
    }

    /// The scanner's reachability, cached for about 30 seconds so
    /// `/health` does not open a clamd connection on every call.
    pub async fn scanner_healthy(&self) -> Option<bool> {
        if let Some(scanner) = &self.scanner {
            let cached = {
                let guard = self.scanner_health.lock().unwrap();
                guard
                    .as_ref()
                    .filter(|(at, _)| at.elapsed() < HEALTH_CACHE)
                    .map(|(_, value)| *value)
            };
            if let Some(value) = cached {
                return value;
            }
            let value = Some(scanner.reachable().await);
            *self.scanner_health.lock().unwrap() = Some((Instant::now(), value));
            value
        } else {
            None
        }
    }
}

pub fn router(service: Arc<Service>) -> Router {
    Router::new()
        .route("/health", get(health))
        .route("/convert", post(convert))
        .with_state(service)
        // A whole-request ceiling a little above the longest
        // conversion deadline, so a stalled caller cannot hold a
        // connection open indefinitely.
        .layer(tower_http::timeout::TimeoutLayer::with_status_code(
            StatusCode::REQUEST_TIMEOUT,
            MAX_DEADLINE + Duration::from_secs(10),
        ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConvertRequest {
    pub kind: OfficeKind,
    pub input_url: String,
    pub output_url: String,
    #[serde(default)]
    pub max_bytes: Option<usize>,
    #[serde(default)]
    pub max_pages: Option<u32>,
    /// How long the caller will wait, in milliseconds. The service
    /// clamps it to at most `MAX_DEADLINE` and abandons the request
    /// when it passes.
    #[serde(default)]
    pub deadline_ms: Option<u64>,
}

/// Only a verdict. `sha256` is the PDF's hash, safe to log and compare.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ConvertVerdict {
    pub status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub page_count: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
}

impl ConvertVerdict {
    fn plain(status: &'static str) -> Self {
        Self {
            status,
            page_count: None,
            size_bytes: None,
            sha256: None,
        }
    }
}

fn token_ok(headers: &HeaderMap, expected: &str) -> bool {
    let Some(value) = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
    else {
        return false;
    };
    let Some(presented) = value.strip_prefix("Bearer ") else {
        return false;
    };
    // Hash first so the compare is constant-time at a fixed length.
    let a = Sha256::digest(presented.as_bytes());
    let b = Sha256::digest(expected.as_bytes());
    a.ct_eq(&b).into()
}

async fn health(State(service): State<Arc<Service>>) -> impl IntoResponse {
    let scanner = service.scanner_healthy().await;
    let programs = service.programs_healthy();
    let converters_ok = service.converters_healthy() && programs.iter().all(|(_, ok)| *ok);
    let ok = converters_ok && scanner.unwrap_or(true);
    let mut body = serde_json::Map::new();
    body.insert(
        "status".into(),
        serde_json::json!(if ok { "ok" } else { "degraded" }),
    );
    for (name, present) in programs {
        body.insert(name.into(), serde_json::json!(present));
    }
    body.insert("scanner".into(), serde_json::json!(scanner));
    (
        if ok {
            StatusCode::OK
        } else {
            StatusCode::SERVICE_UNAVAILABLE
        },
        Json(serde_json::Value::Object(body)),
    )
}

async fn convert(
    State(service): State<Arc<Service>>,
    headers: HeaderMap,
    request: axum::extract::Request,
) -> impl IntoResponse {
    // The token is checked before the body is read or parsed, so an
    // unauthenticated caller always gets 401, whatever the body is.
    if !token_ok(&headers, &service.token) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(ConvertVerdict::plain("unauthorized")),
        );
    }
    let body = match axum::body::to_bytes(request.into_body(), MAX_BODY_BYTES).await {
        Ok(body) => body,
        Err(_) => {
            return (
                StatusCode::PAYLOAD_TOO_LARGE,
                Json(ConvertVerdict::plain("failed")),
            );
        }
    };
    let request: ConvertRequest = match serde_json::from_slice(&body) {
        Ok(request) => request,
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(ConvertVerdict::plain("failed")),
            );
        }
    };
    // Both links are checked before any request is made. A refused
    // link is an infrastructure fault, never a bad file.
    let input = match fetch::check_link(&request.input_url, &service.storage_host) {
        Ok(u) => u,
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(ConvertVerdict::plain("unavailable")),
            );
        }
    };
    let output = match fetch::check_link(&request.output_url, &service.storage_host) {
        Ok(u) => u,
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(ConvertVerdict::plain("unavailable")),
            );
        }
    };
    let Ok(_permit) = service.limiter.try_acquire() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(ConvertVerdict::plain("busy")),
        );
    };
    let deadline = request
        .deadline_ms
        .map(Duration::from_millis)
        .unwrap_or(MAX_DEADLINE)
        .clamp(MIN_DEADLINE, MAX_DEADLINE);
    let deadline_at = Instant::now() + deadline;
    let kind = request.kind;
    let verdict = match tokio::time::timeout(
        deadline,
        run(&service, kind, &input, &output, request, deadline_at),
    )
    .await
    {
        Ok(verdict) => verdict,
        // Abandoned at the deadline the caller was promised.
        Err(_) => ConvertVerdict::plain("unavailable"),
    };
    let code = match verdict.status {
        "busy" | "unavailable" => StatusCode::SERVICE_UNAVAILABLE,
        _ => StatusCode::OK,
    };
    (code, Json(verdict))
}

async fn run(
    service: &Service,
    kind: OfficeKind,
    input: &url::Url,
    output: &url::Url,
    request: ConvertRequest,
    deadline_at: Instant,
) -> ConvertVerdict {
    let max_bytes = request
        .max_bytes
        .unwrap_or(payvy_domain::documents::MAX_BYTES)
        .min(payvy_domain::documents::MAX_BYTES);
    let max_pages = request
        .max_pages
        .unwrap_or(crate::convert::MAX_PAGES)
        .min(crate::convert::MAX_PAGES);

    let addr = match fetch::resolve_checked(input, service.allow_private_storage).await {
        Ok(a) => a,
        Err(_) => return ConvertVerdict::plain("unavailable"),
    };
    let client = match fetch::client_for(input, addr) {
        Ok(c) => c,
        Err(_) => return ConvertVerdict::plain("unavailable"),
    };
    let bytes = match fetch::download_capped(&client, input, max_bytes).await {
        Ok(b) => b,
        Err(FetchError::TooLarge) => return ConvertVerdict::plain("failed"),
        Err(_) => return ConvertVerdict::plain("unavailable"),
    };
    if payvy_domain::documents::archive_is_hostile(&bytes) {
        return ConvertVerdict::plain("failed");
    }
    if let Some(scanner) = &service.scanner {
        match scanner.scan(&bytes).await {
            Ok(Verdict::Clean) => {}
            // The signature name is tool output: it never leaves here.
            Ok(Verdict::Infected(_)) => return ConvertVerdict::plain("infected"),
            // A scanner that cannot answer says nothing about the file.
            Err(_) => return ConvertVerdict::plain("unavailable"),
        }
    }
    let remaining = deadline_at.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return ConvertVerdict::plain("unavailable");
    }
    let limits = ConvertLimits {
        max_pages,
        max_bytes,
        timeout: remaining,
    };
    let pdf = match service
        .converter
        .convert_with_limits(&bytes, kind, limits)
        .await
    {
        Ok(pdf) => pdf,
        Err(ConvertError::TimedOut) => return ConvertVerdict::plain("timed_out"),
        Err(ConvertError::TooManyPages(_)) => return ConvertVerdict::plain("too_many_pages"),
        Err(ConvertError::Busy) => return ConvertVerdict::plain("busy"),
        Err(ConvertError::Infected) => return ConvertVerdict::plain("infected"),
        Err(ConvertError::Unavailable) => return ConvertVerdict::plain("unavailable"),
        Err(_) => return ConvertVerdict::plain("failed"),
    };
    if pdf.len() > max_bytes {
        return ConvertVerdict::plain("failed");
    }
    // Verify the PDF here too; the caller verifies again independently.
    if payvy_domain::documents::check(&pdf).is_err() {
        return ConvertVerdict::plain("failed");
    }
    let Some(page_count) = crate::count_pages(pdf.clone(), Kind::Pdf).await else {
        return ConvertVerdict::plain("failed");
    };
    if page_count > max_pages {
        return ConvertVerdict::plain("too_many_pages");
    }
    let sha256 = hex::encode(Sha256::digest(&pdf));
    let size_bytes = pdf.len() as u64;

    let out_addr = match fetch::resolve_checked(output, service.allow_private_storage).await {
        Ok(a) => a,
        Err(_) => return ConvertVerdict::plain("unavailable"),
    };
    let out_client = match fetch::client_for(output, out_addr) {
        Ok(c) => c,
        Err(_) => return ConvertVerdict::plain("unavailable"),
    };
    if fetch::upload_pdf(&out_client, output, pdf).await.is_err() {
        return ConvertVerdict::plain("unavailable");
    }
    tracing::info!(
        kind = kind.as_str(),
        pages = page_count,
        sha256,
        "converted"
    );
    ConvertVerdict {
        status: "converted",
        page_count: Some(page_count),
        size_bytes: Some(size_bytes),
        sha256: Some(sha256),
    }
}

/// Settings from the environment. Refuses to start without a token or a
/// storage host. Never logs either value.
pub fn settings_from_env() -> anyhow::Result<Settings> {
    let token = std::env::var("PAYVY_CONVERTER_TOKEN")
        .ok()
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
        .ok_or_else(|| anyhow::anyhow!("PAYVY_CONVERTER_TOKEN is required"))?;
    let storage_host = std::env::var("PAYVY_CONVERTER_STORAGE_HOST")
        .ok()
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
        .ok_or_else(|| anyhow::anyhow!("PAYVY_CONVERTER_STORAGE_HOST is required"))?;
    Ok(Settings {
        token,
        storage_host,
        concurrency: crate::convert::concurrency_from_env(),
        allow_private_storage: crate::fetch::allow_private_from_env(),
    })
}

pub fn allow_network_from_env() -> bool {
    std::env::var("PAYVY_CONVERTER_ALLOW_NETWORK")
        .is_ok_and(|v| v.trim().eq_ignore_ascii_case("true"))
}

pub fn program_from_env() -> String {
    std::env::var("PAYVY_CONVERTER_SOFFICE")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .or_else(|| std::env::var("PAYVY_OFFICE_CONVERTER").ok())
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "/usr/bin/soffice".to_owned())
}

pub fn vwrite_program_from_env() -> String {
    std::env::var("PAYVY_CONVERTER_VWRITE")
        .ok()
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "/usr/local/bin/vwrite".to_owned())
}

pub fn bind_from_env() -> anyhow::Result<std::net::SocketAddr> {
    let raw = std::env::var("PAYVY_CONVERTER_BIND")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| "127.0.0.1:7432".to_owned());
    raw.trim()
        .parse()
        .map_err(|_| anyhow::anyhow!("PAYVY_CONVERTER_BIND must be host:port"))
}
