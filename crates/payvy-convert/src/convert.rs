//! Converting a Word or Excel file to PDF with LibreOffice, contained.
//! Hostile archives are refused in `payvy_domain::documents` before this
//! runs. Tests use a fake and never run LibreOffice; ignored tests run
//! the real one.
//!
//! Spreadsheets use the workbook's own saved page setup. Calc does not
//! print hidden sheets; formulas are not recalculated, so saved values
//! are what print.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use payvy_domain::documents::{Kind, OfficeKind};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// A converted file over this many pages is refused.
pub const MAX_PAGES: u32 = 200;
/// How long one conversion may run.
pub const TIMEOUT: Duration = Duration::from_secs(60);
/// How long a caller may wait for a conversion slot.
pub const ACQUIRE_TIMEOUT: Duration = Duration::from_secs(30);
/// Virtual memory and output-file limits where `prlimit` is used.
const MEMORY_BYTES: u64 = 8 << 30;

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

    fn with_isolation(program: String, concurrency: usize, isolation: Isolation) -> Self {
        Self {
            program,
            timeout: TIMEOUT,
            limiter: Arc::new(Limiter::new(concurrency, ACQUIRE_TIMEOUT)),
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
        if payvy_domain::documents::archive_is_hostile(bytes) {
            return Err(ConvertError::Failed);
        }
        let dir = TempDir::new().await?;
        let result = self
            .convert_in_dir(dir.path(), bytes, kind, max_pages)
            .await;
        // `dir` drops here and removes the tree on every path.
        result
    }

    async fn convert_in_dir(
        &self,
        dir: &Path,
        bytes: &[u8],
        kind: OfficeKind,
        max_pages: u32,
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
        let status = match tokio::time::timeout(self.timeout, child.wait()).await {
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
        let pdf_path = dir.join("input.pdf");
        let size = tokio::fs::metadata(&pdf_path)
            .await
            .map_err(|_| ConvertError::Failed)?
            .len();
        if size as usize > payvy_domain::documents::MAX_BYTES {
            return Err(ConvertError::Failed);
        }
        let pdf = tokio::fs::read(&pdf_path)
            .await
            .map_err(|_| ConvertError::Failed)?;
        check_pdf_with_limit(pdf, max_pages).await
    }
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

/// A converter the service can run: LibreOffice in production, a fake in tests.
pub trait PdfConverter: Send + Sync {
    fn convert<'a>(
        &'a self,
        bytes: &'a [u8],
        kind: OfficeKind,
        max_pages: u32,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<Vec<u8>, ConvertError>> + Send + 'a>,
    >;
    /// Whether the underlying program looks reachable, for `/health`.
    fn healthy(&self) -> bool {
        true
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

    fn healthy(&self) -> bool {
        Path::new(&self.program).exists()
    }

    fn program(&self) -> Option<&str> {
        Some(&self.program)
    }
}

type FakeRule = dyn Fn(&[u8], OfficeKind) -> Result<Vec<u8>, ConvertError> + Send + Sync;

/// A fake converter for tests: a fixed rule instead of LibreOffice.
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
