//! Office conversion for this server: the `OfficeConverter` trait, the
//! local backend (from `payvy-convert`, for self-hosters who prefer one
//! box: `PAYVY_OFFICE_VWRITE` for `.docx` and `PAYVY_OFFICE_CONVERTER`
//! for `.xlsx`) and the remote backend that calls the `payvy-converter`
//! service. The containment itself lives in `payvy_convert::convert`.

use std::sync::Arc;
use std::time::Duration;

use payvy_domain::documents::{Kind, OfficeKind};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use uuid::Uuid;

pub use payvy_convert::convert::{ConvertError, MAX_PAGES, TIMEOUT};
pub use payvy_convert::{Limiter, check_pdf};

/// How long a signed converter link stays valid. The whole remote
/// exchange is bounded well under this, so two minutes is the
/// shortest signing that covers the call and a little clock skew.
const SIGN_FOR: Duration = Duration::from_secs(2 * 60);
/// Connect and total limits for one call to the converter service.
/// The total covers storing the original, the POST, reading the PDF
/// back and deleting the temporary object, and is well under two
/// minutes; the service's own deadline (75 seconds at most) is
/// shorter still, so its phases finish or are abandoned first.
const REMOTE_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const REMOTE_TIMEOUT: Duration = Duration::from_secs(90);
/// The deadline Payvy asks the service to keep, in milliseconds.
const REMOTE_DEADLINE_MS: u64 = 75_000;
/// Each temporary object's removal gives up after this long.
const CLEANUP_TIMEOUT: Duration = Duration::from_secs(10);
/// A verdict is a few short fields; anything larger is refused.
const MAX_VERDICT_BYTES: usize = 8 * 1024;

/// What a converter may need besides the file: the company (the
/// temporary output key lives under its prefix) and storage (the remote
/// backend stores the original and signs links for it).
pub struct ConvertContext<'a> {
    pub org_id: Uuid,
    pub storage: Option<&'a payvy_storage::Storage>,
}

/// Bytes and kind in, PDF bytes out.
pub trait OfficeConverter: Send + Sync {
    fn convert<'a>(
        &'a self,
        bytes: &'a [u8],
        kind: OfficeKind,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<Vec<u8>, ConvertError>> + Send + 'a>,
    >;

    /// With the calling company and storage. The remote backend needs
    /// both; the local backend and fakes ignore them.
    fn convert_with_context<'a>(
        &'a self,
        _ctx: &'a ConvertContext<'a>,
        bytes: &'a [u8],
        kind: OfficeKind,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<Vec<u8>, ConvertError>> + Send + 'a>,
    > {
        self.convert(bytes, kind)
    }
}

/// The local backend: LibreOffice on this host (`PAYVY_OFFICE_CONVERTER`).
pub struct LibreOffice {
    inner: payvy_convert::LibreOffice,
}

impl LibreOffice {
    /// From `PAYVY_OFFICE_CONVERTER`; None when unset or empty.
    pub fn from_env() -> anyhow::Result<Option<Self>> {
        match std::env::var("PAYVY_OFFICE_CONVERTER") {
            Ok(program) if !program.trim().is_empty() => {
                let program = program.trim().to_owned();
                if !std::path::Path::new(&program).exists() {
                    tracing::warn!(
                        program,
                        "the configured office converter program does not exist"
                    );
                }
                Ok(Some(Self {
                    inner: payvy_convert::LibreOffice::with_concurrency(
                        program,
                        payvy_convert::convert::concurrency_from_env(),
                    ),
                }))
            }
            _ => Ok(None),
        }
    }

    pub fn new(program: impl Into<String>) -> Self {
        Self {
            inner: payvy_convert::LibreOffice::new(program.into()),
        }
    }

    pub fn isolation(&self) -> &payvy_convert::Isolation {
        self.inner.isolation()
    }
}

impl OfficeConverter for LibreOffice {
    fn convert<'a>(
        &'a self,
        bytes: &'a [u8],
        kind: OfficeKind,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<Vec<u8>, ConvertError>> + Send + 'a>,
    > {
        Box::pin(self.inner.convert(bytes, kind))
    }
}

/// The local backend on this host: `PAYVY_OFFICE_VWRITE` for `.docx`
/// and `PAYVY_OFFICE_CONVERTER` (LibreOffice) for `.xlsx` (and `.docx`
/// when `PAYVY_OFFICE_VWRITE` is unset).
pub struct LocalConverter {
    docx: Option<Arc<dyn payvy_convert::convert::PdfConverter>>,
    xlsx: Option<Arc<dyn payvy_convert::convert::PdfConverter>>,
    limiter: Arc<Limiter>,
}

impl LocalConverter {
    /// From `PAYVY_OFFICE_VWRITE` and `PAYVY_OFFICE_CONVERTER`; None when
    /// neither is set or both are empty.
    pub fn from_env() -> anyhow::Result<Option<Self>> {
        let vwrite = std::env::var("PAYVY_OFFICE_VWRITE")
            .ok()
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty());
        let soffice = std::env::var("PAYVY_OFFICE_CONVERTER")
            .ok()
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty());
        Ok(Self::from_programs(vwrite, soffice))
    }

    pub fn from_programs(vwrite: Option<String>, soffice: Option<String>) -> Option<Self> {
        if vwrite.is_none() && soffice.is_none() {
            return None;
        }
        let isolation = payvy_convert::decide_isolation();
        let limiter = Arc::new(Limiter::new(
            payvy_convert::concurrency_from_env(),
            payvy_convert::convert::ACQUIRE_TIMEOUT,
        ));
        let vwrite_converter: Option<Arc<dyn payvy_convert::convert::PdfConverter>> =
            vwrite.map(|program| {
                if !std::path::Path::new(&program).exists() {
                    tracing::warn!(
                        program,
                        "the configured vwrite converter program does not exist"
                    );
                }
                Arc::new(payvy_convert::Vwrite::with_shared(
                    program,
                    limiter.clone(),
                    isolation.clone(),
                )) as Arc<dyn payvy_convert::convert::PdfConverter>
            });
        let soffice_converter: Option<Arc<dyn payvy_convert::convert::PdfConverter>> =
            soffice.map(|program| {
                if !std::path::Path::new(&program).exists() {
                    tracing::warn!(
                        program,
                        "the configured office converter program does not exist"
                    );
                }
                Arc::new(payvy_convert::LibreOffice::with_shared(
                    program,
                    limiter.clone(),
                    isolation.clone(),
                )) as Arc<dyn payvy_convert::convert::PdfConverter>
            });
        let docx = vwrite_converter.or_else(|| soffice_converter.clone());
        let xlsx = soffice_converter;
        Some(Self {
            docx,
            xlsx,
            limiter,
        })
    }
}

impl OfficeConverter for LocalConverter {
    fn convert<'a>(
        &'a self,
        bytes: &'a [u8],
        kind: OfficeKind,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<Vec<u8>, ConvertError>> + Send + 'a>,
    > {
        Box::pin(async move {
            let converter = match kind {
                OfficeKind::Docx => self.docx.as_ref(),
                OfficeKind::Xlsx => self.xlsx.as_ref(),
            };
            let Some(converter) = converter else {
                return Err(ConvertError::NotConfigured);
            };
            let _permit = self.limiter.acquire().await?;
            converter
                .convert_with_limits(bytes, kind, payvy_convert::ConvertLimits::default())
                .await
        })
    }
}

/// The remote backend: the `payvy-converter` service. Payvy stores the
/// original first, signs a read link for it and a write link for a
/// temporary key under the company's prefix, and calls the service. On
/// `converted` it reads the PDF back and verifies it itself — the
/// verdict alone is never trusted. The temporary object is deleted on
/// every path where it may exist. Signed links and the token are
/// secrets: they never reach a log, result, event or error (only the
/// temporary key's hash is logged, on a delete failure).
pub struct RemoteConverter {
    url: String,
    token: String,
    http: reqwest::Client,
    limiter: Limiter,
}

#[derive(serde::Serialize)]
struct ConvertCall<'a> {
    kind: OfficeKind,
    input_url: &'a str,
    output_url: &'a str,
    max_bytes: usize,
    max_pages: u32,
    deadline_ms: u64,
}

#[derive(Deserialize)]
struct Verdict {
    status: String,
    page_count: Option<u32>,
    size_bytes: Option<u64>,
    sha256: Option<String>,
}

impl RemoteConverter {
    pub fn new(url: &str, token: &str) -> anyhow::Result<Self> {
        anyhow::ensure!(
            !url.trim().is_empty(),
            "PAYVY_OFFICE_CONVERTER_URL is empty"
        );
        anyhow::ensure!(
            !token.trim().is_empty(),
            "PAYVY_OFFICE_CONVERTER_TOKEN is empty"
        );
        // The service address must be https unless it is loopback
        // (or this is a debug build, for local tests).
        let parsed = reqwest::Url::parse(url.trim())
            .map_err(|_| anyhow::anyhow!("PAYVY_OFFICE_CONVERTER_URL is not a URL"))?;
        let loopback = parsed.host_str().is_some_and(|host| {
            host.eq_ignore_ascii_case("localhost")
                || host
                    .parse::<std::net::IpAddr>()
                    .is_ok_and(|ip| ip.is_loopback())
        });
        anyhow::ensure!(
            parsed.scheme() == "https" || loopback || cfg!(debug_assertions),
            "PAYVY_OFFICE_CONVERTER_URL must be https unless the host is loopback"
        );
        let http = reqwest::Client::builder()
            .connect_timeout(REMOTE_CONNECT_TIMEOUT)
            .timeout(REMOTE_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        Ok(Self {
            url: url.trim().trim_end_matches('/').to_owned(),
            token: token.trim().to_owned(),
            http,
            // The same limiter the local backend has: at most
            // `PAYVY_OFFICE_CONVERTER_CONCURRENCY` calls at once
            // (default 2), a bounded wait, then busy.
            limiter: Limiter::new(
                payvy_convert::concurrency_from_env(),
                payvy_convert::convert::ACQUIRE_TIMEOUT,
            ),
        })
    }

    /// From `PAYVY_OFFICE_CONVERTER_URL` + `PAYVY_OFFICE_CONVERTER_TOKEN`;
    /// None when neither is set, an error when only one is.
    pub fn from_env() -> anyhow::Result<Option<Self>> {
        let url = std::env::var("PAYVY_OFFICE_CONVERTER_URL")
            .ok()
            .filter(|v| !v.trim().is_empty());
        let token = std::env::var("PAYVY_OFFICE_CONVERTER_TOKEN")
            .ok()
            .filter(|v| !v.trim().is_empty());
        match (url, token) {
            (Some(url), Some(token)) => Ok(Some(Self::new(&url, &token)?)),
            (None, None) => Ok(None),
            _ => anyhow::bail!(
                "set both PAYVY_OFFICE_CONVERTER_URL and PAYVY_OFFICE_CONVERTER_TOKEN, or neither"
            ),
        }
    }

    async fn convert_remote(
        &self,
        ctx: &ConvertContext<'_>,
        bytes: &[u8],
        kind: OfficeKind,
    ) -> Result<Vec<u8>, ConvertError> {
        let Some(storage) = ctx.storage else {
            return Err(ConvertError::NotConfigured);
        };
        if payvy_domain::documents::archive_is_hostile(bytes) {
            return Err(ConvertError::Failed);
        }
        // Bounded before anything is stored: a caller that cannot
        // get a slot in time is busy, and holds no database
        // connection-hogging call open past the wait.
        let _permit = self.limiter.acquire().await?;
        // The service reads the original through a signed link, so it
        // has to be in storage first. It goes under a temporary key,
        // never the content-addressed one: an unscanned file is then
        // never at a key a document row could reference, two uploads
        // of the same file can't delete each other's object, and
        // cleaning up is always safe. The caller files the original
        // under its own hash only after the conversion succeeded.
        // Temporary keys share one top-level prefix, apart from every
        // company's documents under `orgs/`, so a single storage
        // lifecycle rule can expire leftovers without being able to
        // touch a document. The company id stays in the key.
        let call_id = Uuid::new_v4().simple().to_string();
        let original_key = format!(
            "converter-temp/{}/{call_id}.{}",
            ctx.org_id,
            kind.extension()
        );
        let temp_key = format!("converter-temp/{}/{call_id}.pdf", ctx.org_id);
        // The whole exchange (store, POST, read back) is bounded; the
        // temporary objects are removed on every outcome, and that
        // too is bounded, because the caller's transaction is open.
        let exchanged = tokio::time::timeout(
            REMOTE_TIMEOUT,
            self.exchange(storage, bytes, kind, &original_key, &temp_key),
        )
        .await;
        let result = match exchanged {
            Ok(result) => result,
            Err(_) => Err(ConvertError::Unavailable),
        };
        for key in [&temp_key, &original_key] {
            let deleted = tokio::time::timeout(CLEANUP_TIMEOUT, storage.delete(key)).await;
            if !matches!(deleted, Ok(Ok(()))) {
                let key_hash = hex::encode(Sha256::digest(key.as_bytes()));
                tracing::warn!(key_hash, "converter temporary object not deleted");
            }
        }
        result
    }

    async fn exchange(
        &self,
        storage: &payvy_storage::Storage,
        bytes: &[u8],
        kind: OfficeKind,
        original_key: &str,
        temp_key: &str,
    ) -> Result<Vec<u8>, ConvertError> {
        storage
            .put(original_key, bytes.to_vec(), kind.content_type())
            .await
            .map_err(|_| ConvertError::Unavailable)?;
        self.call_and_verify(storage, original_key, temp_key, kind)
            .await
    }

    async fn call_and_verify(
        &self,
        storage: &payvy_storage::Storage,
        original_key: &str,
        temp_key: &str,
        kind: OfficeKind,
    ) -> Result<Vec<u8>, ConvertError> {
        let input_url = storage.presigned_get(original_key, SIGN_FOR);
        let output_url = storage.presigned_put(temp_key, SIGN_FOR);
        let call = ConvertCall {
            kind,
            input_url: &input_url,
            output_url: &output_url,
            max_bytes: payvy_domain::documents::MAX_BYTES,
            max_pages: MAX_PAGES,
            deadline_ms: REMOTE_DEADLINE_MS,
        };
        let mut response = self
            .http
            .post(format!("{}/convert", self.url))
            .bearer_auth(&self.token)
            .json(&call)
            .send()
            .await
            .map_err(|_| ConvertError::Unavailable)?;
        if response.status() == reqwest::StatusCode::UNAUTHORIZED {
            // A refused token is a configuration fault, not a bad file.
            return Err(ConvertError::Unavailable);
        }
        // The verdict body is capped: it is a few short fields, never
        // file bytes or tool output.
        if response
            .content_length()
            .is_some_and(|n| n as usize > MAX_VERDICT_BYTES)
        {
            return Err(ConvertError::Unavailable);
        }
        let mut body = Vec::new();
        loop {
            let chunk = response
                .chunk()
                .await
                .map_err(|_| ConvertError::Unavailable)?;
            let Some(chunk) = chunk else { break };
            if body.len() + chunk.len() > MAX_VERDICT_BYTES {
                return Err(ConvertError::Unavailable);
            }
            body.extend_from_slice(&chunk);
        }
        let verdict: Verdict =
            serde_json::from_slice(&body).map_err(|_| ConvertError::Unavailable)?;
        match verdict.status.as_str() {
            "converted" => {}
            "infected" => return Err(ConvertError::Infected),
            "timed_out" => return Err(ConvertError::TimedOut),
            "too_many_pages" => return Err(ConvertError::TooManyPages(MAX_PAGES)),
            "busy" => return Err(ConvertError::Busy),
            // Infrastructure faults are not a bad file.
            "unavailable" | "unauthorized" => return Err(ConvertError::Unavailable),
            _ => return Err(ConvertError::Failed),
        }
        let (Some(want_pages), Some(want_size), Some(want_sha)) =
            (verdict.page_count, verdict.size_bytes, verdict.sha256)
        else {
            return Err(ConvertError::Failed);
        };
        // Read the PDF back and verify it here: the normal document
        // check, the page count, and the size and hash from the verdict.
        let pdf = storage
            .get_capped(temp_key, payvy_domain::documents::MAX_BYTES)
            .await
            .map_err(|_| ConvertError::Unavailable)?;
        if pdf.len() as u64 != want_size {
            return Err(ConvertError::Failed);
        }
        if hex::encode(Sha256::digest(&pdf)) != want_sha {
            return Err(ConvertError::Failed);
        }
        if payvy_domain::documents::check(&pdf).is_err() {
            return Err(ConvertError::Failed);
        }
        match crate::page_count::count(pdf.clone(), Kind::Pdf).await {
            Some(n) if n == want_pages && n <= MAX_PAGES => Ok(pdf),
            Some(n) if n > MAX_PAGES => Err(ConvertError::TooManyPages(MAX_PAGES)),
            _ => Err(ConvertError::Failed),
        }
    }
}

impl OfficeConverter for RemoteConverter {
    fn convert<'a>(
        &'a self,
        _bytes: &'a [u8],
        _kind: OfficeKind,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<Vec<u8>, ConvertError>> + Send + 'a>,
    > {
        // The remote backend cannot run without a company and storage.
        Box::pin(async { Err(ConvertError::Unavailable) })
    }

    fn convert_with_context<'a>(
        &'a self,
        ctx: &'a ConvertContext<'a>,
        bytes: &'a [u8],
        kind: OfficeKind,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<Vec<u8>, ConvertError>> + Send + 'a>,
    > {
        Box::pin(self.convert_remote(ctx, bytes, kind))
    }
}

/// Start-up rule: at most one converter backend may be configured.
/// `main` refuses to start when both are, rather than picking one.
pub fn check_backend_choice(local: bool, remote: bool) -> anyhow::Result<()> {
    anyhow::ensure!(
        !(local && remote),
        "set only one converter: PAYVY_OFFICE_VWRITE / PAYVY_OFFICE_CONVERTER (local) or \
         PAYVY_OFFICE_CONVERTER_URL + PAYVY_OFFICE_CONVERTER_TOKEN (remote), not both"
    );
    Ok(())
}

type FakeRule = dyn Fn(&[u8], OfficeKind) -> Result<Vec<u8>, ConvertError> + Send + Sync;

/// A fake converter for tests: a fixed rule instead of LibreOffice.
pub struct Fake {
    rule: Arc<FakeRule>,
    limiter: Option<Arc<Limiter>>,
}

impl Fake {
    pub fn new(
        rule: impl Fn(&[u8], OfficeKind) -> Result<Vec<u8>, ConvertError> + Send + Sync + 'static,
    ) -> Self {
        Self {
            rule: Arc::new(rule),
            limiter: None,
        }
    }

    /// A fake that allows `permits` conversions at once and refuses a
    /// caller that cannot get a slot within `wait` as busy.
    pub fn limited(
        permits: usize,
        wait: Duration,
        rule: impl Fn(&[u8], OfficeKind) -> Result<Vec<u8>, ConvertError> + Send + Sync + 'static,
    ) -> Self {
        Self {
            rule: Arc::new(rule),
            limiter: Some(Arc::new(Limiter::new(permits, wait))),
        }
    }

    /// Converts everything to the given PDF bytes.
    pub fn pdf(pdf: Vec<u8>) -> Self {
        Self::new(move |_, _| Ok(pdf.clone()))
    }

    /// Refuses everything with the given error.
    pub fn failing(error: ConvertError) -> Self {
        Self::new(move |_, _| Err(error.clone()))
    }
}

impl OfficeConverter for Fake {
    fn convert<'a>(
        &'a self,
        bytes: &'a [u8],
        kind: OfficeKind,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<Vec<u8>, ConvertError>> + Send + 'a>,
    > {
        Box::pin(async move {
            let _permit = match &self.limiter {
                Some(limiter) => Some(limiter.acquire().await?),
                None => None,
            };
            check_pdf((self.rule)(bytes, kind)?).await
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn blank_pdf(pages: usize) -> Vec<u8> {
        let kids: Vec<String> = (0..pages).map(|i| format!("{} 0 R", i + 3)).collect();
        let mut objects = vec![
            "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
            format!(
                "<< /Type /Pages /Kids [{}] /Count {pages} >>",
                kids.join(" ")
            ),
        ];
        for _ in 0..pages {
            objects.push("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] >>".into());
        }
        let mut out = String::from("%PDF-1.4\n");
        let mut offsets = Vec::new();
        for (i, o) in objects.iter().enumerate() {
            offsets.push(out.len());
            out += &format!("{} 0 obj\n{o}\nendobj\n", i + 1);
        }
        let xref = out.len();
        out += &format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1);
        for o in offsets {
            out += &format!("{o:010} 00000 n \n");
        }
        out += &format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
            objects.len() + 1
        );
        out.into_bytes()
    }

    #[tokio::test]
    async fn a_fake_converts_and_the_page_limit_applies() {
        let one = Fake::pdf(blank_pdf(1));
        assert!(
            one.convert(b"x", OfficeKind::Docx)
                .await
                .unwrap()
                .starts_with(b"%PDF-")
        );
        let many = Fake::pdf(blank_pdf(MAX_PAGES as usize + 1));
        assert_eq!(
            many.convert(b"x", OfficeKind::Xlsx).await,
            Err(ConvertError::TooManyPages(MAX_PAGES))
        );
        let failing = Fake::failing(ConvertError::TimedOut);
        assert_eq!(
            failing.convert(b"x", OfficeKind::Docx).await,
            Err(ConvertError::TimedOut)
        );
        let uncountable = Fake::pdf(b"%PDF-1.4\n%%EOF\n".to_vec());
        assert_eq!(
            uncountable.convert(b"x", OfficeKind::Docx).await,
            Err(ConvertError::Failed)
        );
    }

    // --- Remote backend, against a fake S3 and a fake service. ---

    #[derive(Default)]
    struct FakeS3 {
        objects: std::sync::Mutex<std::collections::HashMap<String, Vec<u8>>>,
    }

    async fn serve(router: axum::Router) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        addr.to_string()
    }

    async fn fake_s3() -> (Arc<FakeS3>, payvy_storage::Storage) {
        use axum::extract::{Path, State};
        use axum::http::StatusCode;
        use axum::response::IntoResponse;
        use axum::routing::get;
        async fn handle(
            State(s): State<Arc<FakeS3>>,
            axum::extract::OriginalUri(uri): axum::extract::OriginalUri,
            req: axum::extract::Request,
        ) -> impl IntoResponse {
            let key = uri.path().trim_start_matches("/test-bucket/").to_owned();
            match *req.method() {
                axum::http::Method::PUT => {
                    let body = axum::body::to_bytes(req.into_body(), usize::MAX)
                        .await
                        .unwrap();
                    s.objects.lock().unwrap().insert(key, body.to_vec());
                    StatusCode::OK.into_response()
                }
                axum::http::Method::DELETE => {
                    s.objects.lock().unwrap().remove(&key);
                    StatusCode::NO_CONTENT.into_response()
                }
                _ => match s.objects.lock().unwrap().get(&key).cloned() {
                    Some(bytes) => (StatusCode::OK, bytes).into_response(),
                    None => StatusCode::NOT_FOUND.into_response(),
                },
            }
        }
        let _ = Path::<String>;
        let s3 = Arc::new(FakeS3::default());
        let app = axum::Router::new()
            .fallback(get(handle).put(handle).delete(handle))
            .with_state(s3.clone());
        let addr = serve(app).await;
        let storage = payvy_storage::Storage::new(&payvy_storage::Config {
            endpoint: format!("http://{addr}"),
            bucket: "test-bucket".into(),
            region: "us-east-1".into(),
            access_key: "test".into(),
            secret_key: "test-secret".into(),
            path_style: true,
        })
        .unwrap();
        (s3, storage)
    }

    /// A fake converter service with a fixed verdict mode.
    async fn fake_service(mode: &'static str, pdf: Vec<u8>) -> String {
        use axum::http::HeaderMap;
        use axum::response::IntoResponse;
        #[derive(Deserialize)]
        struct Call {
            input_url: String,
            output_url: String,
        }
        let app = axum::Router::new().route(
            "/convert",
            axum::routing::post(
                move |headers: HeaderMap, axum::Json(call): axum::Json<Call>| {
                    let pdf = pdf.clone();
                    async move {
                        if headers
                            .get(axum::http::header::AUTHORIZATION)
                            .and_then(|v| v.to_str().ok())
                            != Some("Bearer test-token")
                        {
                            return (
                                axum::http::StatusCode::UNAUTHORIZED,
                                axum::Json(serde_json::json!({"status":"unauthorized"})),
                            )
                                .into_response();
                        }
                        let client = reqwest::Client::new();
                        let _ = client.get(&call.input_url).send().await;
                        match mode {
                            "busy" => {
                                return axum::Json(serde_json::json!({"status":"busy"}))
                                    .into_response();
                            }
                            "infected" => {
                                return axum::Json(serde_json::json!({"status":"infected"}))
                                    .into_response();
                            }
                            "unavailable" => {
                                return (
                                    axum::http::StatusCode::SERVICE_UNAVAILABLE,
                                    axum::Json(serde_json::json!({"status":"unavailable"})),
                                )
                                    .into_response();
                            }
                            "bigverdict" => {
                                return axum::Json(serde_json::json!({
                                    "status": "converted", "page_count": 1,
                                    "size_bytes": 3, "sha256": "x".repeat(9000),
                                }))
                                .into_response();
                            }
                            "notpdf" => {
                                let bytes = b"not a pdf".to_vec();
                                let _ = client
                                    .put(&call.output_url)
                                    .body(bytes.clone())
                                    .send()
                                    .await;
                                return axum::Json(serde_json::json!({
                                    "status": "converted", "page_count": 1,
                                    "size_bytes": bytes.len(),
                                    "sha256": hex::encode(Sha256::digest(&bytes)),
                                }))
                                .into_response();
                            }
                            _ => {}
                        }
                        let _ = client
                            .put(&call.output_url)
                            .header("Content-Type", "application/pdf")
                            .body(pdf.clone())
                            .send()
                            .await;
                        let sha = if mode == "lying" {
                            hex::encode(Sha256::digest(b"other bytes"))
                        } else {
                            hex::encode(Sha256::digest(&pdf))
                        };
                        axum::Json(serde_json::json!({
                            "status": "converted",
                            "page_count": 1,
                            "size_bytes": pdf.len(),
                            "sha256": sha,
                        }))
                        .into_response()
                    }
                },
            ),
        );
        serve(app).await
    }

    async fn remote(mode: &'static str) -> (RemoteConverter, payvy_storage::Storage, Arc<FakeS3>) {
        let (s3, storage) = fake_s3().await;
        let addr = fake_service(mode, blank_pdf(1)).await;
        let converter = RemoteConverter::new(&format!("http://{addr}"), "test-token").unwrap();
        (converter, storage, s3)
    }

    #[tokio::test]
    async fn remote_converted_is_verified_and_the_temp_object_deleted() {
        let (converter, storage, s3) = remote("good").await;
        let ctx = ConvertContext {
            org_id: Uuid::new_v4(),
            storage: Some(&storage),
        };
        let pdf = converter
            .convert_with_context(&ctx, b"word bytes", OfficeKind::Docx)
            .await
            .unwrap();
        assert!(pdf.starts_with(b"%PDF-"));
        let keys: Vec<String> = s3.objects.lock().unwrap().keys().cloned().collect();
        // The unscanned original and the PDF both sat under temporary
        // keys and are gone; filing the original under its own hash
        // is the caller's step after this succeeds.
        assert!(keys.is_empty(), "temporary objects left behind: {keys:?}");
    }

    #[tokio::test]
    async fn remote_a_pdf_whose_hash_differs_from_the_verdict_is_refused() {
        let (converter, storage, s3) = remote("lying").await;
        let ctx = ConvertContext {
            org_id: Uuid::new_v4(),
            storage: Some(&storage),
        };
        assert_eq!(
            converter
                .convert_with_context(&ctx, b"word bytes", OfficeKind::Docx)
                .await,
            Err(ConvertError::Failed)
        );
        assert!(
            s3.objects
                .lock()
                .unwrap()
                .keys()
                .all(|k| !k.contains("converter-temp")),
            "temp object left behind on a refused verdict"
        );
        assert!(
            s3.objects.lock().unwrap().is_empty(),
            "stored original left behind on a refused verdict"
        );
    }

    #[tokio::test]
    async fn remote_unavailable_and_a_wrong_type_pdf_leave_nothing_stored() {
        let (converter, storage, s3) = remote("unavailable").await;
        let ctx = ConvertContext {
            org_id: Uuid::new_v4(),
            storage: Some(&storage),
        };
        assert_eq!(
            converter
                .convert_with_context(&ctx, b"word bytes", OfficeKind::Docx)
                .await,
            Err(ConvertError::Unavailable)
        );
        assert!(s3.objects.lock().unwrap().is_empty());
        // A PDF whose type differs from what the verdict claims.
        let (converter, storage, s3) = remote("notpdf").await;
        let ctx = ConvertContext {
            org_id: Uuid::new_v4(),
            storage: Some(&storage),
        };
        assert_eq!(
            converter
                .convert_with_context(&ctx, b"word bytes", OfficeKind::Docx)
                .await,
            Err(ConvertError::Failed)
        );
        assert!(s3.objects.lock().unwrap().is_empty());
        // An oversized verdict body is refused as unavailable.
        let (converter, storage, _s3) = remote("bigverdict").await;
        let ctx = ConvertContext {
            org_id: Uuid::new_v4(),
            storage: Some(&storage),
        };
        assert_eq!(
            converter
                .convert_with_context(&ctx, b"word bytes", OfficeKind::Docx)
                .await,
            Err(ConvertError::Unavailable)
        );
    }

    #[tokio::test]
    async fn capped_storage_get_refuses_an_oversize_object() {
        let (_s3, storage) = fake_s3().await;
        storage
            .put("big", vec![b'a'; 4096], "text/plain")
            .await
            .unwrap();
        assert!(storage.get_capped("big", 1024).await.is_err());
        assert_eq!(storage.get_capped("big", 8192).await.unwrap().len(), 4096);
    }

    #[tokio::test]
    async fn remote_infected_busy_and_down_refuse_with_the_right_errors() {
        let (converter, storage, s3) = remote("infected").await;
        let ctx = ConvertContext {
            org_id: Uuid::new_v4(),
            storage: Some(&storage),
        };
        assert_eq!(
            converter
                .convert_with_context(&ctx, b"word bytes", OfficeKind::Docx)
                .await,
            Err(ConvertError::Infected)
        );
        assert!(
            s3.objects.lock().unwrap().is_empty(),
            "infected left a stored object behind"
        );
        let (converter, storage, _s3) = remote("busy").await;
        let ctx = ConvertContext {
            org_id: Uuid::new_v4(),
            storage: Some(&storage),
        };
        let err = converter
            .convert_with_context(&ctx, b"word bytes", OfficeKind::Docx)
            .await
            .unwrap_err();
        assert_eq!(err, ConvertError::Busy);
        assert!(err.to_string().contains("try again"), "{err}");
        // Down: nothing listening at the address.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let dead = listener.local_addr().unwrap();
        drop(listener);
        let converter = RemoteConverter::new(&format!("http://{dead}"), "test-token").unwrap();
        let ctx = ConvertContext {
            org_id: Uuid::new_v4(),
            storage: Some(&storage),
        };
        let err = converter
            .convert_with_context(&ctx, b"word bytes", OfficeKind::Docx)
            .await
            .unwrap_err();
        assert_eq!(err, ConvertError::Unavailable);
        assert!(
            err.to_string().contains("try again in a few minutes"),
            "{err}"
        );
    }

    #[test]
    fn both_backends_configured_is_a_startup_error() {
        // The real start-up rule `main` runs: both backends is an
        // error, either one alone (or neither) is fine.
        assert!(check_backend_choice(true, true).is_err());
        assert!(check_backend_choice(true, false).is_ok());
        assert!(check_backend_choice(false, true).is_ok());
        assert!(check_backend_choice(false, false).is_ok());
        // The env pairing rule: a URL without a token (or the
        // reverse) is refused, never ignored.
        assert!(RemoteConverter::new("", "token").is_err());
        assert!(RemoteConverter::new("http://127.0.0.1:1", "").is_err());
        assert!(RemoteConverter::new("http://127.0.0.1:1", "token").is_ok());
        // A remote address must be https off loopback in release;
        // loopback http is fine in this debug test build.
        assert!(
            RemoteConverter::new("http://converter.example.com", "token").is_ok()
                == cfg!(debug_assertions)
        );
    }

    #[tokio::test]
    async fn local_converter_from_programs_routes_and_handles_missing_xlsx() {
        assert!(LocalConverter::from_programs(None, None).is_none());
        let vwrite_only = LocalConverter::from_programs(Some("/usr/local/bin/vwrite".into()), None)
            .expect("vwrite alone should construct a local converter");
        assert_eq!(
            vwrite_only.convert(b"xlsx bytes", OfficeKind::Xlsx).await,
            Err(ConvertError::NotConfigured)
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_third_caller_is_refused_as_busy() {
        let fake = Arc::new(Fake::limited(2, Duration::from_millis(200), |_, _| {
            std::thread::sleep(Duration::from_millis(600));
            Ok(blank_pdf(1))
        }));
        let a = {
            let fake = fake.clone();
            tokio::spawn(async move { fake.convert(b"x", OfficeKind::Docx).await })
        };
        let b = {
            let fake = fake.clone();
            tokio::spawn(async move { fake.convert(b"x", OfficeKind::Docx).await })
        };
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(
            fake.convert(b"x", OfficeKind::Docx).await,
            Err(ConvertError::Busy)
        );
        assert!(a.await.unwrap().is_ok());
        assert!(b.await.unwrap().is_ok());
    }
}
