//! Converting a Word or Excel file to PDF, contained: Word (`.docx`)
//! through `vwrite` and Excel (`.xlsx`) through LibreOffice.
//! Hostile archives are refused in `payvy_domain::documents` before this
//! runs. Tests use fakes and never run the real binaries; ignored tests
//! run the real ones.
//!
//! Spreadsheets use the workbook's own saved page setup. Calc does not
//! print hidden sheets; formulas are not recalculated, so saved values
//! are what print.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use payvy_domain::documents::{Kind, OfficeKind};
use serde::Deserialize;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// A converted file over this many pages is refused.
pub const MAX_PAGES: u32 = 200;
/// How long one conversion may run.
pub const TIMEOUT: Duration = Duration::from_secs(60);
/// How long a caller may wait for a conversion slot.
pub const ACQUIRE_TIMEOUT: Duration = Duration::from_secs(30);
/// At most this much of a converter child's stderr is kept in memory.
pub const MAX_STDERR_BYTES: usize = 16 * 1024;
/// Virtual memory and output-file limits where `prlimit` is used (at
/// least 512 MiB; `vwrite` converts large documents within 512 MiB).
const MEMORY_BYTES: u64 = 8 << 30;
/// Seconds subtracted from the outer deadline when passing `--timeout`
/// to `vwrite`, so `vwrite` stops itself before Payvy kills it.
const VWRITE_TIMEOUT_HEADROOM_SECS: u64 = 5;

/// Per-request limits passed to a converter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConvertLimits {
    pub max_pages: u32,
    pub max_bytes: usize,
    pub timeout: Duration,
}

impl Default for ConvertLimits {
    fn default() -> Self {
        Self {
            max_pages: MAX_PAGES,
            max_bytes: payvy_domain::documents::MAX_BYTES,
            timeout: TIMEOUT,
        }
    }
}

/// Why a conversion did not produce a PDF.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ConvertError {
    #[error("converting the file to PDF failed; send a PDF instead")]
    Failed,
    #[error("converting the file to PDF took too long; send a PDF instead")]
    TimedOut,
    #[error("the converted file has more than {0} pages; send a PDF instead")]
    TooManyPages(u32),
    #[error("not a PDF, PNG, JPEG, GIF, WebP or TIFF file")]
    NotConfigured,
    #[error("the converter is busy; try again in a few minutes")]
    Busy,
    #[error("the converter service is unavailable; try again in a few minutes")]
    Unavailable,
    #[error("the file was refused by the malware scan")]
    Infected,
}

/// A bounded number of conversions at once. A caller that cannot get a
/// slot within the wait is refused as busy.
pub struct Limiter {
    sem: Arc<Semaphore>,
    wait: Duration,
}

impl Limiter {
    pub fn new(permits: usize, wait: Duration) -> Self {
        Self {
            sem: Arc::new(Semaphore::new(permits.max(1))),
            wait,
        }
    }

    pub async fn acquire(&self) -> Result<OwnedSemaphorePermit, ConvertError> {
        match tokio::time::timeout(self.wait, self.sem.clone().acquire_owned()).await {
            Ok(Ok(permit)) => Ok(permit),
            _ => Err(ConvertError::Busy),
        }
    }

    /// Without waiting: used by the service, which answers busy at once.
    pub fn try_acquire(&self) -> Result<OwnedSemaphorePermit, ConvertError> {
        self.sem
            .clone()
            .try_acquire_owned()
            .map_err(|_| ConvertError::Busy)
    }

    pub fn semaphore(&self) -> Arc<Semaphore> {
        self.sem.clone()
    }
}

/// Conversions at once: `PAYVY_OFFICE_CONVERTER_CONCURRENCY`, default 2.
/// The converter service reads its own variable first.
pub fn concurrency_from_env() -> usize {
    let value = std::env::var("PAYVY_CONVERTER_CONCURRENCY")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .or_else(|| std::env::var("PAYVY_OFFICE_CONVERTER_CONCURRENCY").ok());
    match value {
        Some(v) => match v.trim().parse::<usize>() {
            Ok(n) if n >= 1 => n,
            _ => {
                tracing::warn!("converter concurrency is not a positive number; using 2");
                2
            }
        },
        None => 2,
    }
}

/// The isolation in force for every conversion, decided once at start-up.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Isolation {
    prefix: Vec<String>,
    pub network: bool,
    pub limits: bool,
}

impl Isolation {
    pub fn prefix(&self) -> &[String] {
        &self.prefix
    }
}

/// Probes the platform tools once and picks the most isolated command
/// prefix that works. There is no per-run fallback. The local backend
/// keeps the order `main` has always used (plain `unshare -n` before
/// the user-namespace form); the converter service uses
/// [`decide_isolation_service`], which tries the user-namespace form
/// first because the service runs as a non-root user.
pub fn decide_isolation() -> Isolation {
    decide(false)
}

/// The service's order: a user namespace first, so the non-root
/// service user can create the network namespace, then the plain form.
pub fn decide_isolation_service() -> Isolation {
    decide(true)
}

fn decide(user_first: bool) -> Isolation {
    let prlimit = vec![
        "/usr/bin/prlimit".to_owned(),
        format!("--as={MEMORY_BYTES}"),
        format!("--fsize={}", payvy_domain::documents::MAX_BYTES),
        "--".to_owned(),
    ];
    let unshare = vec![
        "/usr/bin/unshare".to_owned(),
        "-n".to_owned(),
        "--".to_owned(),
    ];
    // With its own PID and mount namespaces and a fresh `/proc`, one
    // conversion cannot see another's processes or `/proc/<pid>/environ`.
    let unshare_pid = vec![
        "/usr/bin/unshare".to_owned(),
        "-n".to_owned(),
        "--pid".to_owned(),
        "--fork".to_owned(),
        "--mount-proc".to_owned(),
        "--".to_owned(),
    ];
    // A user namespace first: an unprivileged converter (the service
    // runs as a non-root user) can create a network namespace inside
    // one, where plain `unshare -n` needs CAP_SYS_ADMIN.
    let unshare_user = vec![
        "/usr/bin/unshare".to_owned(),
        "--user".to_owned(),
        "--map-root-user".to_owned(),
        "-n".to_owned(),
        "--".to_owned(),
    ];
    let unshare_user_pid = vec![
        "/usr/bin/unshare".to_owned(),
        "--user".to_owned(),
        "--map-root-user".to_owned(),
        "-n".to_owned(),
        "--pid".to_owned(),
        "--fork".to_owned(),
        "--mount-proc".to_owned(),
        "--".to_owned(),
    ];
    let plain = if user_first {
        vec![
            unshare_user_pid.clone(),
            unshare_user.clone(),
            unshare_pid.clone(),
            unshare.clone(),
        ]
    } else {
        vec![
            unshare_pid.clone(),
            unshare.clone(),
            unshare_user_pid.clone(),
            unshare_user.clone(),
        ]
    };
    let mut candidates: Vec<(Vec<String>, bool, bool)> = Vec::new();
    if Path::new("/usr/bin/unshare").exists() && Path::new("/usr/bin/prlimit").exists() {
        for form in &plain {
            let mut both = form.clone();
            both.extend(prlimit.clone());
            candidates.push((both, true, true));
        }
    }
    if Path::new("/usr/bin/prlimit").exists() {
        candidates.push((prlimit, false, true));
    }
    if Path::new("/usr/bin/unshare").exists() {
        for form in plain {
            candidates.push((form, true, false));
        }
    }
    candidates.push((Vec::new(), false, false));
    for (prefix, network, limits) in candidates {
        if probe(&prefix) {
            let decision = Isolation {
                prefix,
                network,
                limits,
            };
            tracing::info!(
                network = decision.network,
                limits = decision.limits,
                "office converter isolation decided"
            );
            if !decision.network {
                tracing::warn!(
                    "office converter has no network isolation: conversions can reach the network"
                );
            }
            return decision;
        }
    }
    unreachable!("the bare program candidate always probes as itself")
}

fn probe(prefix: &[String]) -> bool {
    if prefix.is_empty() {
        return true;
    }
    std::process::Command::new(&prefix[0])
        .args(&prefix[1..])
        .arg("/bin/true")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// A temporary directory removed on every path, including a dropped
/// future. Mode 0700 on Unix.
pub struct TempDir {
    path: PathBuf,
}

impl TempDir {
    pub async fn new() -> Result<Self, ConvertError> {
        let path =
            std::env::temp_dir().join(format!("payvy-convert-{}", uuid::Uuid::new_v4().simple()));
        tokio::fs::create_dir_all(&path)
            .await
            .map_err(|_| ConvertError::Failed)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            tokio::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))
                .await
                .map_err(|_| ConvertError::Failed)?;
        }
        Ok(Self { path })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// LibreOffice headless (`soffice --headless --convert-to pdf`).
pub struct LibreOffice {
    pub program: String,
    pub timeout: Duration,
    limiter: Arc<Limiter>,
    isolation: Isolation,
}

impl LibreOffice {
    pub fn new(program: impl Into<String>) -> Self {
        Self::with_decided_isolation(program.into(), 2)
    }

    pub fn with_concurrency(program: impl Into<String>, concurrency: usize) -> Self {
        Self::with_decided_isolation(program.into(), concurrency)
    }

    /// For the converter service: network isolation is required unless
    /// `allow_without_network` (its explicit opt-out) is set.
    pub fn strict(
        program: impl Into<String>,
        concurrency: usize,
        allow_without_network: bool,
    ) -> anyhow::Result<Self> {
        let this = Self::with_isolation(program.into(), concurrency, decide_isolation_service());
        anyhow::ensure!(
            this.isolation.network || allow_without_network,
            "the LibreOffice child has no network isolation on this host; \
             install util-linux (unshare) with permission to create a network namespace, \
             or set PAYVY_CONVERTER_ALLOW_NETWORK=true to run without it"
        );
        Ok(this)
    }

    fn with_decided_isolation(program: String, concurrency: usize) -> Self {
        Self::with_isolation(program, concurrency, decide_isolation())
    }

    pub fn with_isolation(program: String, concurrency: usize, isolation: Isolation) -> Self {
        Self::with_shared(
            program,
            Arc::new(Limiter::new(concurrency, ACQUIRE_TIMEOUT)),
            isolation,
        )
    }

    pub fn with_shared(program: String, limiter: Arc<Limiter>, isolation: Isolation) -> Self {
        Self {
            program,
            timeout: TIMEOUT,
            limiter,
            isolation,
        }
    }

    pub fn isolation(&self) -> &Isolation {
        &self.isolation
    }

    pub fn limiter(&self) -> Arc<Limiter> {
        self.limiter.clone()
    }

    /// Bytes and kind in, PDF bytes out (page limit `MAX_PAGES`).
    pub async fn convert(&self, bytes: &[u8], kind: OfficeKind) -> Result<Vec<u8>, ConvertError> {
        self.convert_with_limits(bytes, kind, MAX_PAGES).await
    }

    pub async fn convert_with_limits(
        &self,
        bytes: &[u8],
        kind: OfficeKind,
        max_pages: u32,
    ) -> Result<Vec<u8>, ConvertError> {
        let _permit = self.limiter.acquire().await?;
        self.convert_permitted(bytes, kind, max_pages).await
    }

    /// Conversion for a caller that already holds a limiter permit (the
    /// service bounds the whole request, download included).
    pub async fn convert_permitted(
        &self,
        bytes: &[u8],
        kind: OfficeKind,
        max_pages: u32,
    ) -> Result<Vec<u8>, ConvertError> {
        self.convert_permitted_with_limits(
            bytes,
            kind,
            ConvertLimits {
                max_pages,
                ..ConvertLimits::default()
            },
        )
        .await
    }

    pub async fn convert_permitted_with_limits(
        &self,
        bytes: &[u8],
        kind: OfficeKind,
        limits: ConvertLimits,
    ) -> Result<Vec<u8>, ConvertError> {
        if payvy_domain::documents::archive_is_hostile(bytes) {
            return Err(ConvertError::Failed);
        }
        let dir = TempDir::new().await?;
        let result = self.convert_in_dir(dir.path(), bytes, kind, limits).await;
        // `dir` drops here and removes the tree on every path.
        result
    }

    async fn convert_in_dir(
        &self,
        dir: &Path,
        bytes: &[u8],
        kind: OfficeKind,
        limits: ConvertLimits,
    ) -> Result<Vec<u8>, ConvertError> {
        let input = dir.join(format!("input.{}", kind.extension()));
        tokio::fs::write(&input, bytes)
            .await
            .map_err(|_| ConvertError::Failed)?;
        let profile = dir.join("profile");
        let user_dir = profile.join("user");
        tokio::fs::create_dir_all(&user_dir)
            .await
            .map_err(|_| ConvertError::Failed)?;
        tokio::fs::write(
            user_dir.join("registrymodifications.xcu"),
            security_profile_xcu(),
        )
        .await
        .map_err(|_| ConvertError::Failed)?;
        let mut command = build_command(
            &self.isolation.prefix,
            &self.program,
            dir,
            &profile,
            &input,
            "pdf",
            dir,
        );
        let mut child = command.spawn().map_err(|_| ConvertError::Failed)?;
        let mut guard = ProcessGroupGuard(child.id());
        let timeout = self.timeout.min(limits.timeout);
        let status = match tokio::time::timeout(timeout, child.wait()).await {
            Ok(Ok(status)) => status,
            Ok(Err(_)) => return Err(ConvertError::Failed),
            Err(_) => {
                guard.kill();
                let _ = child.wait().await;
                return Err(ConvertError::TimedOut);
            }
        };
        drop(guard);
        if !status.success() {
            return Err(ConvertError::Failed);
        }
        let max_bytes = limits.max_bytes.min(payvy_domain::documents::MAX_BYTES);
        let pdf_path = dir.join("input.pdf");
        let size = tokio::fs::metadata(&pdf_path)
            .await
            .map_err(|_| ConvertError::Failed)?
            .len();
        if size as usize > max_bytes {
            return Err(ConvertError::Failed);
        }
        let pdf = tokio::fs::read(&pdf_path)
            .await
            .map_err(|_| ConvertError::Failed)?;
        check_pdf_with_limit(pdf, limits.max_pages).await
    }
}

/// VisiWrite (`vwrite convert ... --from docx --to pdf`), static binary.
pub struct Vwrite {
    pub program: String,
    pub timeout: Duration,
    limiter: Arc<Limiter>,
    isolation: Isolation,
}

impl Vwrite {
    pub fn new(program: impl Into<String>) -> Self {
        Self::with_isolation(program.into(), 2, decide_isolation())
    }

    pub fn with_concurrency(program: impl Into<String>, concurrency: usize) -> Self {
        Self::with_isolation(program.into(), concurrency, decide_isolation())
    }

    /// For the converter service: network isolation is required unless
    /// `allow_without_network` (its explicit opt-out) is set.
    pub fn strict(
        program: impl Into<String>,
        concurrency: usize,
        allow_without_network: bool,
    ) -> anyhow::Result<Self> {
        let this = Self::with_isolation(program.into(), concurrency, decide_isolation_service());
        anyhow::ensure!(
            this.isolation.network || allow_without_network,
            "the vwrite child has no network isolation on this host; \
             install util-linux (unshare) with permission to create a network namespace, \
             or set PAYVY_CONVERTER_ALLOW_NETWORK=true to run without it"
        );
        Ok(this)
    }

    pub fn with_isolation(program: String, concurrency: usize, isolation: Isolation) -> Self {
        Self::with_shared(
            program,
            Arc::new(Limiter::new(concurrency, ACQUIRE_TIMEOUT)),
            isolation,
        )
    }

    pub fn with_shared(program: String, limiter: Arc<Limiter>, isolation: Isolation) -> Self {
        Self {
            program,
            timeout: TIMEOUT,
            limiter,
            isolation,
        }
    }

    pub fn isolation(&self) -> &Isolation {
        &self.isolation
    }

    pub fn limiter(&self) -> Arc<Limiter> {
        self.limiter.clone()
    }

    pub async fn convert(&self, bytes: &[u8], kind: OfficeKind) -> Result<Vec<u8>, ConvertError> {
        self.convert_with_limits(bytes, kind, ConvertLimits::default())
            .await
    }

    pub async fn convert_with_limits(
        &self,
        bytes: &[u8],
        kind: OfficeKind,
        limits: ConvertLimits,
    ) -> Result<Vec<u8>, ConvertError> {
        let _permit = self.limiter.acquire().await?;
        self.convert_permitted(bytes, kind, limits).await
    }

    /// Conversion for a caller that already holds a limiter permit.
    pub async fn convert_permitted(
        &self,
        bytes: &[u8],
        kind: OfficeKind,
        limits: ConvertLimits,
    ) -> Result<Vec<u8>, ConvertError> {
        if kind != OfficeKind::Docx {
            return Err(ConvertError::Failed);
        }
        if payvy_domain::documents::archive_is_hostile(bytes) {
            return Err(ConvertError::Failed);
        }
        let dir = TempDir::new().await?;
        let result = self.convert_in_dir(dir.path(), bytes, limits).await;
        // `dir` drops here and removes the tree on every path.
        result
    }

    async fn convert_in_dir(
        &self,
        dir: &Path,
        bytes: &[u8],
        limits: ConvertLimits,
    ) -> Result<Vec<u8>, ConvertError> {
        let max_bytes = limits.max_bytes.min(payvy_domain::documents::MAX_BYTES);
        let input = dir.join("input.docx");
        let output = dir.join("output.pdf");
        tokio::fs::write(&input, bytes)
            .await
            .map_err(|_| ConvertError::Failed)?;
        let outer_timeout = self.timeout.min(limits.timeout);
        let vwrite_timeout_secs = outer_timeout
            .as_secs()
            .saturating_sub(VWRITE_TIMEOUT_HEADROOM_SECS)
            .max(1);
        let mut command = build_vwrite_command(
            &self.isolation.prefix,
            &self.program,
            dir,
            &input,
            &output,
            limits.max_pages,
            max_bytes,
            vwrite_timeout_secs,
        );
        let mut child = command.spawn().map_err(|_| ConvertError::Failed)?;
        let mut guard = ProcessGroupGuard(child.id());
        let stderr = child.stderr.take();
        let (status, stderr_bytes) = {
            let wait_and_read = async {
                let stderr_fut = async {
                    match stderr {
                        Some(s) => read_stderr_capped(s).await,
                        None => Vec::new(),
                    }
                };
                tokio::join!(child.wait(), stderr_fut)
            };
            match tokio::time::timeout(outer_timeout, wait_and_read).await {
                Ok((Ok(status), stderr_bytes)) => (status, stderr_bytes),
                Ok((Err(_), _)) => return Err(ConvertError::Failed),
                Err(_) => {
                    guard.kill();
                    let _ = child.wait().await;
                    return Err(ConvertError::TimedOut);
                }
            }
        };
        drop(guard);

        if status.success() {
            if let Some(loss_entries) = count_vwrite_losses(&stderr_bytes) {
                tracing::debug!(loss_entries, "vwrite converted");
            }
            let size = tokio::fs::metadata(&output)
                .await
                .map_err(|_| ConvertError::Failed)?
                .len();
            if size as usize > max_bytes {
                return Err(ConvertError::Failed);
            }
            let pdf = tokio::fs::read(&output)
                .await
                .map_err(|_| ConvertError::Failed)?;
            return check_pdf_with_limit(pdf, limits.max_pages).await;
        }

        Err(classify_vwrite_failure(
            status.code(),
            &stderr_bytes,
            limits.max_pages,
        ))
    }
}

/// Reads at most `MAX_STDERR_BYTES` from stderr into memory, then drains any
/// remaining bytes into a sink so a noisy child never deadlocks on a full pipe.
async fn read_stderr_capped(mut stderr: tokio::process::ChildStderr) -> Vec<u8> {
    use tokio::io::AsyncReadExt;
    let mut buf = Vec::new();
    let mut limited = (&mut stderr).take(MAX_STDERR_BYTES as u64);
    let _ = limited.read_to_end(&mut buf).await;
    let _ = tokio::io::copy(&mut stderr, &mut tokio::io::sink()).await;
    buf
}

#[derive(Deserialize)]
struct VwriteErrorLine {
    ok: Option<bool>,
    error: Option<String>,
    limit: Option<String>,
}

fn parse_vwrite_error(stderr: &[u8]) -> Option<VwriteErrorLine> {
    let last_line = stderr
        .rsplit(|&b| b == b'\n')
        .map(|line| line.strip_suffix(b"\r").unwrap_or(line))
        .find(|line| line.iter().any(|b| !b.is_ascii_whitespace()))?;
    let parsed: VwriteErrorLine = serde_json::from_slice(last_line).ok()?;
    (parsed.ok == Some(false)).then_some(parsed)
}

fn count_vwrite_losses(stderr: &[u8]) -> Option<usize> {
    if stderr.iter().all(|b| b.is_ascii_whitespace()) {
        return Some(0);
    }
    serde_json::from_slice::<Vec<serde_json::Value>>(stderr)
        .ok()
        .map(|entries| entries.len())
}

/// Maps `vwrite` error codes to a closed set of static strings so raw
/// converter output can never reach a log line.
fn known_vwrite_error(code: &str) -> &'static str {
    match code {
        "usage" => "usage",
        "not_this_format" => "not_this_format",
        "damaged" => "damaged",
        "encrypted" => "encrypted",
        "unsupported_format" => "unsupported_format",
        "legacy_doc_unsupported" => "legacy_doc_unsupported",
        "limit_exceeded" => "limit_exceeded",
        "internal" => "internal",
        _ => "other",
    }
}

/// Maps `vwrite` limit names to a closed set of static strings so raw
/// converter output can never reach a log line.
fn known_vwrite_limit(limit: &str) -> &'static str {
    match limit {
        "max_pages" => "max_pages",
        "timeout" => "timeout",
        "max_input_bytes" => "max_input_bytes",
        "max_expanded_bytes" => "max_expanded_bytes",
        "max_total_image_bytes" => "max_total_image_bytes",
        "max_images" => "max_images",
        "max_total_glyphs" => "max_total_glyphs",
        "max_total_runs" => "max_total_runs",
        "max_output_bytes" => "max_output_bytes",
        "too_complex" => "too_complex",
        _ => "other",
    }
}

fn classify_vwrite_failure(exit_code: Option<i32>, stderr: &[u8], max_pages: u32) -> ConvertError {
    let parsed = parse_vwrite_error(stderr);
    let err_code = parsed
        .as_ref()
        .and_then(|p| p.error.as_deref())
        .map(known_vwrite_error);
    let limit = parsed
        .as_ref()
        .and_then(|p| p.limit.as_deref())
        .map(known_vwrite_limit);
    tracing::debug!(exit_code, error = err_code, limit, "vwrite failed");
    if exit_code == Some(4) {
        match limit {
            Some("max_pages") => return ConvertError::TooManyPages(max_pages),
            Some("timeout") => return ConvertError::TimedOut,
            _ => return ConvertError::Failed,
        }
    }
    ConvertError::Failed
}

/// The strict profile settings, written into every fresh profile.
pub fn security_profile_xcu() -> &'static str {
    r#"<?xml version="1.0" encoding="UTF-8"?>
<oor:items xmlns:oor="http://openoffice.org/2001/registry" xmlns:xs="http://www.w3.org/2001/XMLSchema" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance">
 <item oor:path="/org.openoffice.Office.Common/Security/Scripting"><prop oor:name="MacroSecurityLevel" oor:op="fuse"><value>3</value></prop></item>
 <item oor:path="/org.openoffice.Office.Common/Security/Scripting"><prop oor:name="DisableMacrosExecution" oor:op="fuse"><value>true</value></prop></item>
 <item oor:path="/org.openoffice.Office.Common/Security/Scripting"><prop oor:name="SecureURL" oor:op="fuse"><value/></prop></item>
 <item oor:path="/org.openoffice.Office.Common/Security/Scripting"><prop oor:name="BlockUntrustedRefererLinks" oor:op="fuse"><value>true</value></prop></item>
 <item oor:path="/org.openoffice.Office.Writer/Content/Update"><prop oor:name="Link" oor:op="fuse"><value>0</value></prop></item>
 <item oor:path="/org.openoffice.Office.Calc/Content/Update"><prop oor:name="Link" oor:op="fuse"><value>0</value></prop></item>
</oor:items>
"#
}

/// Builds the converter command. The environment is cleared.
pub fn build_command(
    prefix: &[String],
    program: &str,
    dir: &Path,
    profile: &Path,
    input: &Path,
    convert_to: &str,
    outdir: &Path,
) -> tokio::process::Command {
    let mut command = if prefix.is_empty() {
        tokio::process::Command::new(program)
    } else {
        let mut c = tokio::process::Command::new(&prefix[0]);
        c.args(&prefix[1..]).arg(program);
        c
    };
    command
        .env_clear()
        .env("HOME", dir)
        .env("PATH", "/usr/bin:/bin")
        .env("LANG", "C.UTF-8")
        .env("LC_ALL", "C.UTF-8")
        .arg("--headless")
        .arg("--norestore")
        .arg("--nologo")
        .arg("--convert-to")
        .arg(convert_to)
        .arg("--outdir")
        .arg(outdir)
        .arg(format!(
            "-env:UserInstallation=file://{}",
            profile.display()
        ))
        .arg(input)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    #[cfg(unix)]
    command.process_group(0);
    command
}

/// Builds the `vwrite` converter command. The environment is cleared,
/// `HOME` is set to the temporary directory, and stdin is closed.
#[allow(clippy::too_many_arguments)]
pub fn build_vwrite_command(
    prefix: &[String],
    program: &str,
    dir: &Path,
    input: &Path,
    output: &Path,
    max_pages: u32,
    max_input_bytes: usize,
    timeout_secs: u64,
) -> tokio::process::Command {
    let mut command = if prefix.is_empty() {
        tokio::process::Command::new(program)
    } else {
        let mut c = tokio::process::Command::new(&prefix[0]);
        c.args(&prefix[1..]).arg(program);
        c
    };
    command
        .env_clear()
        .env("HOME", dir)
        .arg("convert")
        .arg(input)
        .arg("--from")
        .arg("docx")
        .arg("--to")
        .arg("pdf")
        .arg("-o")
        .arg(output)
        .arg("--report")
        .arg("-")
        .arg("--max-pages")
        .arg(max_pages.to_string())
        .arg("--max-input-bytes")
        .arg(max_input_bytes.to_string())
        .arg("--timeout")
        .arg(timeout_secs.max(1).to_string())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    command.process_group(0);
    command
}

/// Kills the child's whole process group when dropped.
struct ProcessGroupGuard(Option<u32>);

impl ProcessGroupGuard {
    fn kill(&mut self) {
        if let Some(pid) = self.0.take() {
            // SAFETY: signalling our own child's process group.
            unsafe {
                libc::killpg(pid as libc::pid_t, libc::SIGKILL);
            }
        }
    }
}

impl Drop for ProcessGroupGuard {
    fn drop(&mut self) {
        self.kill();
    }
}

/// Checks the result through the normal document check, with the page limit.
pub async fn check_pdf(pdf: Vec<u8>) -> Result<Vec<u8>, ConvertError> {
    check_pdf_with_limit(pdf, MAX_PAGES).await
}

pub async fn check_pdf_with_limit(pdf: Vec<u8>, max_pages: u32) -> Result<Vec<u8>, ConvertError> {
    if payvy_domain::documents::check(&pdf).is_err() {
        return Err(ConvertError::Failed);
    }
    match crate::count_pages(pdf.clone(), Kind::Pdf).await {
        Some(n) if n > max_pages => Err(ConvertError::TooManyPages(max_pages)),
        Some(_) => Ok(pdf),
        None => Err(ConvertError::Failed),
    }
}

/// A converter the service can run: `vwrite` + LibreOffice in
/// production, a fake in tests.
pub trait PdfConverter: Send + Sync {
    fn convert<'a>(
        &'a self,
        bytes: &'a [u8],
        kind: OfficeKind,
        max_pages: u32,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<Vec<u8>, ConvertError>> + Send + 'a>,
    >;

    fn convert_with_limits<'a>(
        &'a self,
        bytes: &'a [u8],
        kind: OfficeKind,
        limits: ConvertLimits,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<Vec<u8>, ConvertError>> + Send + 'a>,
    > {
        self.convert(bytes, kind, limits.max_pages)
    }

    /// Whether the underlying program(s) look reachable, for `/health`.
    fn healthy(&self) -> bool {
        true
    }

    /// Per-program health entries reported by `/health`.
    fn program_health(&self) -> Vec<(&'static str, bool)> {
        vec![("libreoffice", self.healthy())]
    }

    fn program(&self) -> Option<&str> {
        None
    }
}

impl PdfConverter for LibreOffice {
    fn convert<'a>(
        &'a self,
        bytes: &'a [u8],
        kind: OfficeKind,
        max_pages: u32,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<Vec<u8>, ConvertError>> + Send + 'a>,
    > {
        Box::pin(self.convert_permitted(bytes, kind, max_pages))
    }

    fn convert_with_limits<'a>(
        &'a self,
        bytes: &'a [u8],
        kind: OfficeKind,
        limits: ConvertLimits,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<Vec<u8>, ConvertError>> + Send + 'a>,
    > {
        Box::pin(self.convert_permitted_with_limits(bytes, kind, limits))
    }

    fn healthy(&self) -> bool {
        Path::new(&self.program).exists()
    }

    fn program_health(&self) -> Vec<(&'static str, bool)> {
        vec![("libreoffice", self.healthy())]
    }

    fn program(&self) -> Option<&str> {
        Some(&self.program)
    }
}

impl PdfConverter for Vwrite {
    fn convert<'a>(
        &'a self,
        bytes: &'a [u8],
        kind: OfficeKind,
        max_pages: u32,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<Vec<u8>, ConvertError>> + Send + 'a>,
    > {
        Box::pin(self.convert_permitted(
            bytes,
            kind,
            ConvertLimits {
                max_pages,
                ..ConvertLimits::default()
            },
        ))
    }

    fn convert_with_limits<'a>(
        &'a self,
        bytes: &'a [u8],
        kind: OfficeKind,
        limits: ConvertLimits,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<Vec<u8>, ConvertError>> + Send + 'a>,
    > {
        Box::pin(self.convert_permitted(bytes, kind, limits))
    }

    fn healthy(&self) -> bool {
        Path::new(&self.program).exists()
    }

    fn program_health(&self) -> Vec<(&'static str, bool)> {
        vec![("vwrite", self.healthy())]
    }

    fn program(&self) -> Option<&str> {
        Some(&self.program)
    }
}

/// Routes each office document kind to its converter (`.docx` to
/// `vwrite`, `.xlsx` to LibreOffice).
pub struct ByKind {
    docx: Arc<dyn PdfConverter>,
    xlsx: Arc<dyn PdfConverter>,
}

impl ByKind {
    pub fn new(docx: Arc<dyn PdfConverter>, xlsx: Arc<dyn PdfConverter>) -> Self {
        Self { docx, xlsx }
    }

    fn for_kind(&self, kind: OfficeKind) -> &Arc<dyn PdfConverter> {
        match kind {
            OfficeKind::Docx => &self.docx,
            OfficeKind::Xlsx => &self.xlsx,
        }
    }
}

impl PdfConverter for ByKind {
    fn convert<'a>(
        &'a self,
        bytes: &'a [u8],
        kind: OfficeKind,
        max_pages: u32,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<Vec<u8>, ConvertError>> + Send + 'a>,
    > {
        self.for_kind(kind).convert(bytes, kind, max_pages)
    }

    fn convert_with_limits<'a>(
        &'a self,
        bytes: &'a [u8],
        kind: OfficeKind,
        limits: ConvertLimits,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<Vec<u8>, ConvertError>> + Send + 'a>,
    > {
        self.for_kind(kind).convert_with_limits(bytes, kind, limits)
    }

    fn healthy(&self) -> bool {
        self.docx.healthy() && self.xlsx.healthy()
    }

    fn program_health(&self) -> Vec<(&'static str, bool)> {
        let mut out = self.docx.program_health();
        for (name, ok) in self.xlsx.program_health() {
            if let Some(entry) = out.iter_mut().find(|(n, _)| *n == name) {
                entry.1 = entry.1 && ok;
            } else {
                out.push((name, ok));
            }
        }
        out
    }
}

type FakeRule = dyn Fn(&[u8], OfficeKind) -> Result<Vec<u8>, ConvertError> + Send + Sync;

/// A fake converter for tests: a fixed rule instead of a real binary.
pub struct Fake {
    rule: Arc<FakeRule>,
}

impl Fake {
    pub fn new(
        rule: impl Fn(&[u8], OfficeKind) -> Result<Vec<u8>, ConvertError> + Send + Sync + 'static,
    ) -> Self {
        Self {
            rule: Arc::new(rule),
        }
    }

    pub fn pdf(pdf: Vec<u8>) -> Self {
        Self::new(move |_, _| Ok(pdf.clone()))
    }

    pub fn failing(error: ConvertError) -> Self {
        Self::new(move |_, _| Err(error.clone()))
    }
}

impl PdfConverter for Fake {
    fn convert<'a>(
        &'a self,
        bytes: &'a [u8],
        kind: OfficeKind,
        max_pages: u32,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<Vec<u8>, ConvertError>> + Send + 'a>,
    > {
        let rule = self.rule.clone();
        Box::pin(async move { check_pdf_with_limit((rule)(bytes, kind)?, max_pages).await })
    }

    fn program_health(&self) -> Vec<(&'static str, bool)> {
        vec![("vwrite", true), ("libreoffice", true)]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(crate) fn blank_pdf(pages: usize) -> Vec<u8> {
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
    async fn the_command_is_built_with_a_cleared_environment() {
        unsafe { std::env::set_var("PAYVY_TEST_SECRET_MARKER", "must-not-leak") };
        let dir = Path::new("/tmp/payvy-test-convert");
        let command = build_command(
            &[],
            "/usr/bin/soffice",
            dir,
            &dir.join("profile"),
            &dir.join("input.docx"),
            "pdf",
            dir,
        );
        let text = format!("{:?}", command.as_std());
        unsafe { std::env::remove_var("PAYVY_TEST_SECRET_MARKER") };
        for key in ["HOME=", "PATH=", "LANG=", "LC_ALL="] {
            assert!(text.contains(key), "{key} missing from {text}");
        }
        assert!(!text.contains("must-not-leak"), "{text}");
    }

    #[test]
    fn the_security_profile_sets_the_strict_values() {
        let xcu = security_profile_xcu();
        assert!(xcu.contains("MacroSecurityLevel"));
        assert!(xcu.contains("<value>3</value>"));
        assert!(xcu.contains("SecureURL"));
        assert!(xcu.contains("BlockUntrustedRefererLinks"));
        assert!(xcu.contains("/org.openoffice.Office.Writer/Content/Update"));
        assert!(xcu.contains("/org.openoffice.Office.Calc/Content/Update"));
        assert!(xcu.contains("<value>0</value>"));
    }

    #[tokio::test]
    async fn a_fake_converts_and_the_page_limit_applies() {
        let one = Fake::pdf(blank_pdf(1));
        assert!(
            PdfConverter::convert(&one, b"x", OfficeKind::Docx, MAX_PAGES)
                .await
                .unwrap()
                .starts_with(b"%PDF-")
        );
        let many = Fake::pdf(blank_pdf(MAX_PAGES as usize + 1));
        assert_eq!(
            PdfConverter::convert(&many, b"x", OfficeKind::Xlsx, MAX_PAGES).await,
            Err(ConvertError::TooManyPages(MAX_PAGES))
        );
        let failing = Fake::failing(ConvertError::TimedOut);
        assert_eq!(
            PdfConverter::convert(&failing, b"x", OfficeKind::Docx, MAX_PAGES).await,
            Err(ConvertError::TimedOut)
        );
        let uncountable = Fake::pdf(b"%PDF-1.4\n%%EOF\n".to_vec());
        assert_eq!(
            PdfConverter::convert(&uncountable, b"x", OfficeKind::Docx, MAX_PAGES).await,
            Err(ConvertError::Failed)
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn temp_dirs_are_0700_and_removed() {
        use std::os::unix::fs::PermissionsExt;
        let dir = TempDir::new().await.unwrap();
        let path = dir.path().to_owned();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
        drop(dir);
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn vwrite_command_clears_env_and_passes_limits() {
        unsafe { std::env::set_var("PAYVY_TEST_SECRET_MARKER", "must-not-leak") };
        let dir = Path::new("/tmp/payvy-test-vwrite");
        let command = build_vwrite_command(
            &[],
            "/usr/local/bin/vwrite",
            dir,
            &dir.join("input.docx"),
            &dir.join("output.pdf"),
            150,
            10_000_000,
            55,
        );
        let text = format!("{:?}", command.as_std());
        unsafe { std::env::remove_var("PAYVY_TEST_SECRET_MARKER") };
        assert!(text.contains("HOME="), "HOME missing from {text}");
        assert!(!text.contains("must-not-leak"), "{text}");
        for arg in [
            "convert",
            "--from",
            "docx",
            "--to",
            "pdf",
            "-o",
            "--report",
            "--max-pages",
            "150",
            "--max-input-bytes",
            "10000000",
            "--timeout",
            "55",
        ] {
            assert!(text.contains(arg), "{arg} missing from {text}");
        }
    }

    #[cfg(unix)]
    fn write_fake_vwrite(dir: &Path, name: &str, body: &str) -> String {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path.to_string_lossy().into_owned()
    }

    #[cfg(unix)]
    fn fake_vwrite(program: String) -> Vwrite {
        Vwrite::with_isolation(
            program,
            2,
            Isolation {
                prefix: Vec::new(),
                network: false,
                limits: false,
            },
        )
    }

    #[derive(Clone, Default)]
    struct LogBuffer(Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for LogBuffer {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for LogBuffer {
        type Writer = Self;
        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn fake_vwrite_maps_every_outcome_without_leaking_stderr() {
        let dir = TempDir::new().await.unwrap();
        let pdf_src = dir.path().join("sample.pdf");
        std::fs::write(&pdf_src, blank_pdf(2)).unwrap();
        let pdf_src_str = pdf_src.display().to_string();

        let logs = LogBuffer::default();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_ansi(false)
            .with_writer(logs.clone())
            .finish();
        let _guard = tracing::subscriber::set_default(subscriber);

        // 1. Exit 0 with valid PDF and a loss report containing a secret detail.
        let ok_script = write_fake_vwrite(
            dir.path(),
            "ok.sh",
            &format!(
                "out=\"\"\n\
                 while [ $# -gt 0 ]; do\n\
                   if [ \"$1\" = \"-o\" ]; then out=\"$2\"; shift 2; else shift; fi\n\
                 done\n\
                 /bin/cp \"{pdf_src_str}\" \"$out\"\n\
                 printf '[{{\"code\":\"font_substituted\",\"detail\":\"SECRET-OK-LEAK\"}}]\\n' >&2\n\
                 exit 0"
            ),
        );
        let pdf = fake_vwrite(ok_script)
            .convert(b"docx bytes", OfficeKind::Docx)
            .await
            .unwrap();
        assert_eq!(crate::count_pages(pdf, Kind::Pdf).await, Some(2));

        // 2. Exit 3 (damaged / unreadable).
        let exit3 = write_fake_vwrite(
            dir.path(),
            "exit3.sh",
            "printf '{\"ok\":false,\"error\":\"damaged\",\"detail\":\"SECRET-EXIT3-LEAK\"}\\n' >&2\nexit 3",
        );
        let err = fake_vwrite(exit3)
            .convert(b"docx bytes", OfficeKind::Docx)
            .await
            .unwrap_err();
        assert_eq!(err, ConvertError::Failed);
        assert!(!err.to_string().contains("SECRET-EXIT3-LEAK"));

        // 3. Exit 4 with limit=max_pages.
        let max_pages = write_fake_vwrite(
            dir.path(),
            "max_pages.sh",
            "printf '{\"ok\":false,\"error\":\"limit_exceeded\",\"limit\":\"max_pages\",\"detail\":\"SECRET-PAGES-LEAK\"}\\n' >&2\nexit 4",
        );
        let err = fake_vwrite(max_pages)
            .convert_with_limits(
                b"docx bytes",
                OfficeKind::Docx,
                ConvertLimits {
                    max_pages: 50,
                    ..ConvertLimits::default()
                },
            )
            .await
            .unwrap_err();
        assert_eq!(err, ConvertError::TooManyPages(50));
        assert!(!err.to_string().contains("SECRET-PAGES-LEAK"));

        // 4. Exit 4 with another limit (max_expanded_bytes).
        let other_limit = write_fake_vwrite(
            dir.path(),
            "other_limit.sh",
            "printf '{\"ok\":false,\"error\":\"limit_exceeded\",\"limit\":\"max_expanded_bytes\",\"detail\":\"SECRET-EXPAND-LEAK\"}\\n' >&2\nexit 4",
        );
        let err = fake_vwrite(other_limit)
            .convert(b"docx bytes", OfficeKind::Docx)
            .await
            .unwrap_err();
        assert_eq!(err, ConvertError::Failed);
        assert!(!err.to_string().contains("SECRET-EXPAND-LEAK"));

        // 5. Exit 4 with vwrite's own timeout code (limit=timeout).
        let vwrite_timeout = write_fake_vwrite(
            dir.path(),
            "vwrite_timeout.sh",
            "printf '{\"ok\":false,\"error\":\"limit_exceeded\",\"limit\":\"timeout\",\"detail\":\"SECRET-VTIMEOUT-LEAK\"}\\n' >&2\nexit 4",
        );
        let err = fake_vwrite(vwrite_timeout)
            .convert(b"docx bytes", OfficeKind::Docx)
            .await
            .unwrap_err();
        assert_eq!(err, ConvertError::TimedOut);
        assert!(!err.to_string().contains("SECRET-VTIMEOUT-LEAK"));

        // 6. Exit 4 with arbitrary unknown error/limit values (must never leak via logs).
        let unknown_fields = write_fake_vwrite(
            dir.path(),
            "unknown_fields.sh",
            "printf '{\"ok\":false,\"error\":\"SECRET-ERRFIELD-LEAK\",\"limit\":\"SECRET-LIMFIELD-LEAK\",\"detail\":\"SECRET-DETAIL-LEAK\"}\\n' >&2\nexit 4",
        );
        let err = fake_vwrite(unknown_fields)
            .convert(b"docx bytes", OfficeKind::Docx)
            .await
            .unwrap_err();
        assert_eq!(err, ConvertError::Failed);

        // 7. Sleeps past our own timeout.
        let sleeper = write_fake_vwrite(dir.path(), "sleep.sh", "/bin/sleep 10");
        let mut slow = fake_vwrite(sleeper);
        slow.timeout = Duration::from_millis(200);
        let err = slow
            .convert(b"docx bytes", OfficeKind::Docx)
            .await
            .unwrap_err();
        assert_eq!(err, ConvertError::TimedOut);

        // 8. Floods stderr (>128 KiB) and exits 0 with a PDF (must not deadlock or leak).
        let flood_ok = write_fake_vwrite(
            dir.path(),
            "flood_ok.sh",
            &format!(
                "out=\"\"\n\
                 while [ $# -gt 0 ]; do\n\
                   if [ \"$1\" = \"-o\" ]; then out=\"$2\"; shift 2; else shift; fi\n\
                 done\n\
                 i=0\n\
                 while [ $i -lt 3000 ]; do\n\
                   echo 'SECRET-FLOOD-OK-012345678901234567890123456789' >&2\n\
                   i=$((i + 1))\n\
                 done\n\
                 /bin/cp \"{pdf_src_str}\" \"$out\"\n\
                 exit 0"
            ),
        );
        let pdf = fake_vwrite(flood_ok)
            .convert(b"docx bytes", OfficeKind::Docx)
            .await
            .unwrap();
        assert!(pdf.starts_with(b"%PDF-"));

        // 9. Floods stderr (>128 KiB) and exits 3.
        let flood_fail = write_fake_vwrite(
            dir.path(),
            "flood_fail.sh",
            "i=0\n\
             while [ $i -lt 3000 ]; do\n\
               echo 'SECRET-FLOOD-FAIL-012345678901234567890123456789' >&2\n\
               i=$((i + 1))\n\
             done\n\
             exit 3",
        );
        let err = fake_vwrite(flood_fail)
            .convert(b"docx bytes", OfficeKind::Docx)
            .await
            .unwrap_err();
        assert_eq!(err, ConvertError::Failed);

        // 10. Exits 0 without writing any output file.
        let no_output = write_fake_vwrite(
            dir.path(),
            "no_output.sh",
            "echo 'SECRET-NO-OUTPUT-LEAK' >&2\nexit 0",
        );
        let err = fake_vwrite(no_output)
            .convert(b"docx bytes", OfficeKind::Docx)
            .await
            .unwrap_err();
        assert_eq!(err, ConvertError::Failed);

        let captured = String::from_utf8_lossy(&logs.0.lock().unwrap()).into_owned();
        assert!(
            captured.contains("vwrite failed") && captured.contains("vwrite converted"),
            "expected structured vwrite log events, got: {captured}"
        );
        assert!(
            !captured.contains("SECRET-"),
            "converter stderr leaked into logs: {captured}"
        );
    }

    #[tokio::test]
    async fn by_kind_routes_docx_to_vwrite_and_xlsx_to_libreoffice() {
        let docx_pdf = blank_pdf(1);
        let xlsx_pdf = blank_pdf(3);
        let router = ByKind::new(
            Arc::new(Fake::pdf(docx_pdf.clone())),
            Arc::new(Fake::pdf(xlsx_pdf.clone())),
        );
        let got_docx = router
            .convert(b"docx", OfficeKind::Docx, MAX_PAGES)
            .await
            .unwrap();
        let got_xlsx = router
            .convert(b"xlsx", OfficeKind::Xlsx, MAX_PAGES)
            .await
            .unwrap();
        assert_eq!(crate::count_pages(got_docx, Kind::Pdf).await, Some(1));
        assert_eq!(crate::count_pages(got_xlsx, Kind::Pdf).await, Some(3));

        // Program health reflects each underlying binary independently.
        let existing = Vwrite::with_isolation(
            "/bin/sh".into(),
            1,
            Isolation {
                prefix: Vec::new(),
                network: false,
                limits: false,
            },
        );
        let missing = LibreOffice::with_isolation(
            "/nonexistent/payvy-soffice".into(),
            1,
            Isolation {
                prefix: Vec::new(),
                network: false,
                limits: false,
            },
        );
        let routed = ByKind::new(Arc::new(existing), Arc::new(missing));
        assert!(!routed.healthy());
        assert_eq!(
            routed.program_health(),
            vec![("vwrite", true), ("libreoffice", false)]
        );
    }

    /// Real `vwrite` integration test over three `.docx` fixtures:
    /// a plain invoice, an invoice with a logo and table, and an Arabic document.
    #[tokio::test]
    #[ignore = "runs vwrite; set PAYVY_CONVERTER_VWRITE or PAYVY_OFFICE_VWRITE"]
    async fn real_vwrite_converts_docx_fixtures() {
        let program = std::env::var("PAYVY_CONVERTER_VWRITE")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .or_else(|| {
                std::env::var("PAYVY_OFFICE_VWRITE")
                    .ok()
                    .filter(|v| !v.trim().is_empty())
            })
            .unwrap_or_else(|| "/usr/local/bin/vwrite".into());
        assert!(
            Path::new(&program).exists(),
            "vwrite binary not found at {program}"
        );
        let isolation = decide_isolation_service();
        let converter = Vwrite::with_isolation(program, 2, isolation);

        let cases: &[(&str, &[u8], u32)] = &[
            (
                "plain-invoice.docx",
                include_bytes!("../tests/fixtures/plain-invoice.docx"),
                1,
            ),
            (
                "16-invoice-table.docx",
                include_bytes!("../tests/fixtures/16-invoice-table.docx"),
                3,
            ),
            (
                "21-arabic-diacritics.docx",
                include_bytes!("../tests/fixtures/21-arabic-diacritics.docx"),
                1,
            ),
            // A truncated PNG: vwrite 0.2.1 leaves the picture out and
            // converts the rest; 0.2.0 refused the whole file as damaged.
            (
                "broken-picture.docx",
                include_bytes!("../tests/fixtures/broken-picture.docx"),
                1,
            ),
            // A made-up invoice whose header and line items are floating
            // tables pinned on the page (vwrite 0.2.2 places them where Word
            // does; vwrite's own tests check the placement). Smoke test only:
            // the page count is the same on 0.2.1.
            (
                "floating-tables-invoice.docx",
                include_bytes!("../tests/fixtures/floating-tables-invoice.docx"),
                1,
            ),
        ];

        for (name, bytes, expected_pages) in cases {
            let pdf = converter
                .convert(bytes, OfficeKind::Docx)
                .await
                .unwrap_or_else(|e| panic!("failed to convert {name}: {e}"));
            assert!(pdf.starts_with(b"%PDF-"), "{name} did not produce a PDF");
            assert_eq!(
                crate::count_pages(pdf, Kind::Pdf).await,
                Some(*expected_pages),
                "unexpected page count for {name}"
            );
        }

        // Verify `--max-pages` enforcement against the real binary.
        let invoice_with_logo = include_bytes!("../tests/fixtures/16-invoice-table.docx");
        assert_eq!(
            converter
                .convert_with_limits(
                    invoice_with_logo,
                    OfficeKind::Docx,
                    ConvertLimits {
                        max_pages: 1,
                        ..ConvertLimits::default()
                    },
                )
                .await,
            Err(ConvertError::TooManyPages(1))
        );
    }

    /// The real converter, only when `PAYVY_OFFICE_CONVERTER` is set.
    #[tokio::test]
    #[ignore = "runs LibreOffice; set PAYVY_OFFICE_CONVERTER"]
    async fn real_libreoffice_converts_a_docx() {
        let program =
            std::env::var("PAYVY_OFFICE_CONVERTER").unwrap_or_else(|_| "/usr/sbin/soffice".into());
        if !Path::new(&program).exists() {
            return;
        }
        let converter = LibreOffice::new(program);
        let dir =
            std::env::temp_dir().join(format!("payvy-test-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let pdf = converter
            .convert(&minimal_docx(&dir), OfficeKind::Docx)
            .await
            .unwrap();
        assert!(pdf.starts_with(b"%PDF-"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    #[ignore = "runs LibreOffice; set PAYVY_OFFICE_CONVERTER"]
    async fn real_libreoffice_converts_an_xlsx_without_hidden_sheets() {
        let program =
            std::env::var("PAYVY_OFFICE_CONVERTER").unwrap_or_else(|_| "/usr/sbin/soffice".into());
        if !Path::new(&program).exists() {
            return;
        }
        let converter = LibreOffice::new(program);
        let dir =
            std::env::temp_dir().join(format!("payvy-test-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let pdf = converter
            .convert(&minimal_xlsx(&dir), OfficeKind::Xlsx)
            .await
            .unwrap();
        assert_eq!(crate::count_pdf_pages(&pdf), Some(2));
        let _ = std::fs::remove_dir_all(dir);
    }

    fn minimal_xlsx(dir: &Path) -> Vec<u8> {
        let src = dir.join("src");
        std::fs::create_dir_all(src.join("_rels")).unwrap();
        std::fs::create_dir_all(src.join("xl/_rels")).unwrap();
        std::fs::create_dir_all(src.join("xl/worksheets")).unwrap();
        std::fs::write(src.join("[Content_Types].xml"), r#"<?xml version="1.0"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/><Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/><Override PartName="/xl/worksheets/sheet2.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/><Override PartName="/xl/worksheets/sheet3.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/></Types>"#).unwrap();
        std::fs::write(src.join("_rels/.rels"), r#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/></Relationships>"#).unwrap();
        std::fs::write(src.join("xl/workbook.xml"), r#"<?xml version="1.0"?><workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><sheets><sheet name="One" sheetId="1" r:id="rId1"/><sheet name="Two" sheetId="2" r:id="rId2"/><sheet name="Hidden" sheetId="3" state="hidden" r:id="rId3"/></sheets></workbook>"#).unwrap();
        std::fs::write(src.join("xl/_rels/workbook.xml.rels"), r#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/><Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet2.xml"/><Relationship Id="rId3" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet3.xml"/></Relationships>"#).unwrap();
        for i in 1..=3 {
            std::fs::write(src.join(format!("xl/worksheets/sheet{i}.xml")), format!(r#"<?xml version="1.0"?><worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData><row r="1"><c r="A1" t="inlineStr"><is><t>Sheet {i} invoice 100</t></is></c></row></sheetData></worksheet>"#)).unwrap();
        }
        let out = dir.join("a.xlsx");
        std::process::Command::new("/usr/bin/zip")
            .arg("-qr")
            .arg(&out)
            .arg("[Content_Types].xml")
            .arg("_rels")
            .arg("xl")
            .current_dir(&src)
            .status()
            .unwrap();
        std::fs::read(out).unwrap()
    }

    fn minimal_docx(dir: &Path) -> Vec<u8> {
        let src = dir.join("src");
        std::fs::create_dir_all(src.join("word")).unwrap();
        std::fs::create_dir_all(src.join("_rels")).unwrap();
        std::fs::write(src.join("[Content_Types].xml"), r#"<?xml version="1.0"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/></Types>"#).unwrap();
        std::fs::write(src.join("_rels/.rels"), r#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="word/document.xml"/></Relationships>"#).unwrap();
        std::fs::write(src.join("word/document.xml"), r#"<?xml version="1.0"?><w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body><w:p><w:r><w:t>Invoice 1</w:t></w:r></w:p></w:body></w:document>"#).unwrap();
        let out = dir.join("a.docx");
        std::process::Command::new("/usr/bin/zip")
            .arg("-qr")
            .arg(&out)
            .arg("[Content_Types].xml")
            .arg("_rels")
            .arg("word")
            .current_dir(&src)
            .status()
            .unwrap();
        std::fs::read(out).unwrap()
    }
}
