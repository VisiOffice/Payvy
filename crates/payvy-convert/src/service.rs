//! The `payvy-converter` HTTP service: one authenticated endpoint,
//! `POST /convert`, and `GET /health`. It holds nothing but the caller
//! token, keeps no file after answering, and answers only a verdict —
//! never file contents, never LibreOffice's or ClamAV's output. Signed
//! links and the token never reach a log, result or error.

use std::sync::Arc;

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use payvy_domain::documents::{Kind, OfficeKind};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

use crate::convert::{ConvertError, Limiter, PdfConverter};
use crate::fetch::{self, FetchError};
use crate::scan::{Scanner, Verdict};

/// Settings, all from the environment (see `docs/converter.md`).
#[derive(Clone)]
pub struct Settings {
    pub token: String,
    pub storage_host: String,
    pub concurrency: usize,
}

pub struct Service {
    token: Arc<String>,
    storage_host: String,
    converter: Arc<dyn PdfConverter>,
    scanner: Option<Arc<Scanner>>,
    limiter: Arc<Limiter>,
}

impl Service {
    pub fn new(
        settings: Settings,
        converter: Arc<dyn PdfConverter>,
        scanner: Option<Scanner>,
    ) -> Self {
        Self {
            token: Arc::new(settings.token),
            storage_host: settings.storage_host,
            converter,
            scanner: scanner.map(Arc::new),
            limiter: Arc::new(Limiter::new(
                settings.concurrency,
                std::time::Duration::from_millis(0),
            )),
        }
    }

    /// Whether LibreOffice looks reachable, for `/health`.
    pub fn libreoffice_healthy(&self) -> bool {
        self.converter.healthy()
    }

    pub async fn scanner_healthy(&self) -> Option<bool> {
        match &self.scanner {
            Some(scanner) => Some(scanner.reachable().await),
            None => None,
        }
    }
}

pub fn router(service: Arc<Service>) -> Router {
    Router::new()
        .route("/health", get(health))
        .route("/convert", post(convert))
        .with_state(service)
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
    let libreoffice = service.libreoffice_healthy();
    let ok = libreoffice && scanner.unwrap_or(true);
    (
        if ok {
            StatusCode::OK
        } else {
            StatusCode::SERVICE_UNAVAILABLE
        },
        Json(serde_json::json!({
            "status": if ok { "ok" } else { "degraded" },
            "libreoffice": libreoffice,
            "scanner": scanner,
        })),
    )
}

async fn convert(
    State(service): State<Arc<Service>>,
    headers: HeaderMap,
    Json(request): Json<ConvertRequest>,
) -> impl IntoResponse {
    if !token_ok(&headers, &service.token) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(ConvertVerdict::plain("unauthorized")),
        );
    }
    // Both links are checked before any request is made.
    let input = match fetch::check_link(&request.input_url, &service.storage_host) {
        Ok(u) => u,
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(ConvertVerdict::plain("failed")),
            );
        }
    };
    let output = match fetch::check_link(&request.output_url, &service.storage_host) {
        Ok(u) => u,
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(ConvertVerdict::plain("failed")),
            );
        }
    };
    let Ok(_permit) = service.limiter.try_acquire() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(ConvertVerdict::plain("busy")),
        );
    };
    let verdict = run(&service, request.kind, &input, &output, request).await;
    let code = if verdict.status == "busy" {
        StatusCode::SERVICE_UNAVAILABLE
    } else {
        StatusCode::OK
    };
    (code, Json(verdict))
}

async fn run(
    service: &Service,
    kind: OfficeKind,
    input: &url::Url,
    output: &url::Url,
    request: ConvertRequest,
) -> ConvertVerdict {
    let max_bytes = request
        .max_bytes
        .unwrap_or(payvy_domain::documents::MAX_BYTES)
        .min(payvy_domain::documents::MAX_BYTES);
    let max_pages = request
        .max_pages
        .unwrap_or(crate::convert::MAX_PAGES)
        .min(crate::convert::MAX_PAGES);

    let addr = match fetch::resolve_checked(input).await {
        Ok(a) => a,
        Err(FetchError::Refused) => return ConvertVerdict::plain("failed"),
        Err(_) => return ConvertVerdict::plain("failed"),
    };
    let client = match fetch::client_for(input, addr) {
        Ok(c) => c,
        Err(_) => return ConvertVerdict::plain("failed"),
    };
    let bytes = match fetch::download_capped(&client, input, max_bytes).await {
        Ok(b) => b,
        Err(FetchError::TooLarge) => return ConvertVerdict::plain("failed"),
        Err(_) => return ConvertVerdict::plain("failed"),
    };
    if payvy_domain::documents::archive_is_hostile(&bytes) {
        return ConvertVerdict::plain("failed");
    }
    if let Some(scanner) = &service.scanner {
        match scanner.scan(&bytes).await {
            Ok(Verdict::Clean) => {}
            // The signature name is tool output: it never leaves here.
            Ok(Verdict::Infected(_)) => return ConvertVerdict::plain("infected"),
            Err(_) => return ConvertVerdict::plain("failed"),
        }
    }
    let pdf = match service.converter.convert(&bytes, kind, max_pages).await {
        Ok(pdf) => pdf,
        Err(ConvertError::TimedOut) => return ConvertVerdict::plain("timed_out"),
        Err(ConvertError::TooManyPages(_)) => return ConvertVerdict::plain("too_many_pages"),
        Err(ConvertError::Busy) => return ConvertVerdict::plain("busy"),
        Err(ConvertError::Infected) => return ConvertVerdict::plain("infected"),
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

    let out_addr = match fetch::resolve_checked(output).await {
        Ok(a) => a,
        Err(_) => return ConvertVerdict::plain("failed"),
    };
    let out_client = match fetch::client_for(output, out_addr) {
        Ok(c) => c,
        Err(_) => return ConvertVerdict::plain("failed"),
    };
    if fetch::upload_pdf(&out_client, output, pdf).await.is_err() {
        return ConvertVerdict::plain("failed");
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

pub fn bind_from_env() -> anyhow::Result<std::net::SocketAddr> {
    let raw = std::env::var("PAYVY_CONVERTER_BIND")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| "127.0.0.1:7432".to_owned());
    raw.trim()
        .parse()
        .map_err(|_| anyhow::anyhow!("PAYVY_CONVERTER_BIND must be host:port"))
}
