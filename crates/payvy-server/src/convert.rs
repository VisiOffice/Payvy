//! Converting a Word or Excel file to PDF (issue #239). Optional, like the
//! malware scan: self-hosted installs set `PAYVY_OFFICE_CONVERTER` to a
//! LibreOffice program (for example `/usr/bin/soffice`); unset means Word
//! and Excel files are refused, as before.
//!
//! The file being converted can be hostile, so the run is contained: the
//! child's environment is cleared, a fresh profile carries the strict
//! security settings, output goes nowhere, one run per file with the
//! isolation decided once at start-up, the whole process group is killed
//! on timeout, error or drop, concurrency is bounded, and the output is
//! size- and page-checked like any other document. Hostile archives are
//! refused in `payvy_domain::documents` before this runs. Tests use a
//! fake and never run LibreOffice; ignored tests run the real one.
//!
//! Spreadsheets use the workbook's own saved page setup. Calc does not
//! print hidden sheets, so they are left to LibreOffice; formulas are
//! not recalculated, so saved values are what print.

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
    #[error("busy, try again in a minute")]
    Busy,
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

    async fn acquire(&self) -> Result<OwnedSemaphorePermit, ConvertError> {
        match tokio::time::timeout(self.wait, self.sem.clone().acquire_owned()).await {
            Ok(Ok(permit)) => Ok(permit),
            _ => Err(ConvertError::Busy),
        }
    }
}

/// Conversions at once: `PAYVY_OFFICE_CONVERTER_CONCURRENCY`, default 2.
pub fn concurrency_from_env() -> usize {
    match std::env::var("PAYVY_OFFICE_CONVERTER_CONCURRENCY") {
        Ok(v) => match v.trim().parse::<usize>() {
            Ok(n) if n >= 1 => n,
            _ => {
                tracing::warn!(
                    value = v,
                    "PAYVY_OFFICE_CONVERTER_CONCURRENCY is not a positive number; using 2"
                );
                2
            }
        },
        Err(_) => 2,
    }
}

/// The isolation in force for every conversion, decided once at start-up.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Isolation {
    prefix: Vec<String>,
    pub network: bool,
    pub limits: bool,
}

/// Probes the platform tools once and picks the most isolated command
/// prefix that works. There is no per-run fallback: this prefix is used
/// for every conversion.
pub fn decide_isolation() -> Isolation {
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
    let mut candidates: Vec<(Vec<String>, bool, bool)> = Vec::new();
    if Path::new("/usr/bin/unshare").exists() && Path::new("/usr/bin/prlimit").exists() {
        let mut both = unshare.clone();
        both.extend(prlimit.clone());
        candidates.push((both, true, true));
    }
    if Path::new("/usr/bin/prlimit").exists() {
        candidates.push((prlimit, false, true));
    }
    if Path::new("/usr/bin/unshare").exists() {
        candidates.push((unshare, true, false));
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
    unreachable!("the bare program candidate always probes as itself");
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

/// LibreOffice headless (`soffice --headless --convert-to pdf`).
pub struct LibreOffice {
    pub program: String,
    pub timeout: Duration,
    limiter: Arc<Limiter>,
    isolation: Isolation,
}

impl LibreOffice {
    /// From `PAYVY_OFFICE_CONVERTER`; None when unset or empty.
    pub fn from_env() -> anyhow::Result<Option<Self>> {
        match std::env::var("PAYVY_OFFICE_CONVERTER") {
            Ok(program) if !program.trim().is_empty() => {
                let program = program.trim().to_owned();
                if !Path::new(&program).exists() {
                    tracing::warn!(
                        program,
                        "the configured office converter program does not exist"
                    );
                }
                Ok(Some(Self::with_decided_isolation(
                    program,
                    concurrency_from_env(),
                )))
            }
            _ => Ok(None),
        }
    }

    pub fn new(program: impl Into<String>) -> Self {
        Self::with_decided_isolation(program.into(), 2)
    }

    fn with_decided_isolation(program: String, concurrency: usize) -> Self {
        Self {
            program,
            timeout: TIMEOUT,
            limiter: Arc::new(Limiter::new(concurrency, ACQUIRE_TIMEOUT)),
            isolation: decide_isolation(),
        }
    }

    /// The isolation this converter runs every conversion with.
    pub fn isolation(&self) -> &Isolation {
        &self.isolation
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
        Box::pin(self.convert_inner(bytes, kind))
    }
}

/// The strict profile settings, written into every fresh profile: macro
/// security at the highest level with macro execution disabled, no
/// trusted locations (`SecureURL` empty), untrusted-link blocking on,
/// and link updates never (0) in Writer and Calc.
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

/// Builds the converter command. The environment is cleared: only the
/// temp `HOME`, a minimal `PATH` and a locale are set, and the profile
/// is the temp directory (the `-env:UserInstallation` argument).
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

/// Kills the child's whole process group when dropped: on timeout, on
/// error, and when the conversion future is dropped.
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

impl LibreOffice {
    async fn convert_inner(&self, bytes: &[u8], kind: OfficeKind) -> Result<Vec<u8>, ConvertError> {
        let _permit = self.limiter.acquire().await?;
        if payvy_domain::documents::archive_is_hostile(bytes) {
            return Err(ConvertError::Failed);
        }
        let dir = make_temp_dir().await?;
        let result = self.convert_in_dir(&dir, bytes, kind).await;
        let _ = tokio::fs::remove_dir_all(&dir).await;
        result
    }

    async fn convert_in_dir(
        &self,
        dir: &Path,
        bytes: &[u8],
        kind: OfficeKind,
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

        // The workbook's own saved page setup decides the pages. No
        // SinglePageSheets: a long sheet on one giant page cannot be read.
        let convert_to = "pdf";
        let mut command = build_command(
            &self.isolation.prefix,
            &self.program,
            dir,
            &profile,
            &input,
            convert_to,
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
        // The guard kills any children LibreOffice left in its group.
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
        check_pdf(pdf).await
    }
}

async fn make_temp_dir() -> Result<PathBuf, ConvertError> {
    let dir = std::env::temp_dir().join(format!("payvy-convert-{}", uuid::Uuid::new_v4().simple()));
    tokio::fs::create_dir_all(&dir)
        .await
        .map_err(|_| ConvertError::Failed)?;
    Ok(dir)
}

/// Checks the result through the normal document check, with the page
/// limit. Pages are counted once, here; a PDF whose page count cannot
/// be determined is refused.
pub async fn check_pdf(pdf: Vec<u8>) -> Result<Vec<u8>, ConvertError> {
    if payvy_domain::documents::check(&pdf).is_err() {
        return Err(ConvertError::Failed);
    }
    match crate::page_count::count(pdf.clone(), Kind::Pdf).await {
        Some(n) if n > MAX_PAGES => Err(ConvertError::TooManyPages(MAX_PAGES)),
        Some(_) => Ok(pdf),
        None => Err(ConvertError::Failed),
    }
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
    async fn the_command_is_built_with_a_cleared_environment() {
        // SAFETY: a marker the child must not inherit.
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
        assert!(!text.contains("PAYVY_TEST_SECRET_MARKER"), "{text}");
    }

    #[test]
    fn the_security_profile_sets_the_strict_values() {
        let xcu = security_profile_xcu();
        assert!(xcu.contains("MacroSecurityLevel"), "{xcu}");
        assert!(xcu.contains("<value>3</value>"), "{xcu}");
        assert!(xcu.contains("SecureURL"), "{xcu}");
        assert!(xcu.contains("BlockUntrustedRefererLinks"), "{xcu}");
        assert!(xcu.contains("<value>true</value>"), "{xcu}");
        // Link updates never, in Writer and in Calc.
        assert!(
            xcu.contains("/org.openoffice.Office.Writer/Content/Update"),
            "{xcu}"
        );
        assert!(
            xcu.contains("/org.openoffice.Office.Calc/Content/Update"),
            "{xcu}"
        );
        assert!(xcu.contains("<value>0</value>"), "{xcu}");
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
        let not_pdf = Fake::pdf(b"not a pdf".to_vec());
        assert_eq!(
            not_pdf.convert(b"x", OfficeKind::Docx).await,
            Err(ConvertError::Failed)
        );
        // A PDF whose page count cannot be determined is refused.
        let uncountable = Fake::pdf(b"%PDF-1.4\n%%EOF\n".to_vec());
        assert_eq!(
            uncountable.convert(b"x", OfficeKind::Docx).await,
            Err(ConvertError::Failed)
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
        // Let both take their slots.
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(
            fake.convert(b"x", OfficeKind::Docx).await,
            Err(ConvertError::Busy)
        );
        assert!(a.await.unwrap().is_ok());
        assert!(b.await.unwrap().is_ok());
    }

    /// The real converter, only when `PAYVY_OFFICE_CONVERTER` is set.
    #[tokio::test]
    #[ignore = "runs LibreOffice; set PAYVY_OFFICE_CONVERTER"]
    async fn real_libreoffice_converts_a_docx() {
        let Some(converter) = LibreOffice::from_env().unwrap() else {
            return;
        };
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

    /// Two visible sheets and one hidden give a two-page PDF without the
    /// hidden sheet: Calc does not print hidden sheets.
    #[tokio::test]
    #[ignore = "runs LibreOffice; set PAYVY_OFFICE_CONVERTER"]
    async fn real_libreoffice_converts_an_xlsx_without_hidden_sheets() {
        let Some(converter) = LibreOffice::from_env().unwrap() else {
            return;
        };
        let dir =
            std::env::temp_dir().join(format!("payvy-test-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let pdf = converter
            .convert(&minimal_xlsx(&dir), OfficeKind::Xlsx)
            .await
            .unwrap();
        assert_eq!(
            crate::page_count::count(pdf, payvy_domain::documents::Kind::Pdf).await,
            Some(2)
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    fn minimal_xlsx(dir: &Path) -> Vec<u8> {
        let src = dir.join("src");
        std::fs::create_dir_all(src.join("_rels")).unwrap();
        std::fs::create_dir_all(src.join("xl/_rels")).unwrap();
        std::fs::create_dir_all(src.join("xl/worksheets")).unwrap();
        std::fs::write(
            src.join("[Content_Types].xml"),
            r#"<?xml version="1.0"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/><Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/><Override PartName="/xl/worksheets/sheet2.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/><Override PartName="/xl/worksheets/sheet3.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/></Types>"#,
        )
        .unwrap();
        std::fs::write(
            src.join("_rels/.rels"),
            r#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/></Relationships>"#,
        )
        .unwrap();
        std::fs::write(
            src.join("xl/workbook.xml"),
            r#"<?xml version="1.0"?><workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><sheets><sheet name="One" sheetId="1" r:id="rId1"/><sheet name="Two" sheetId="2" r:id="rId2"/><sheet name="Hidden" sheetId="3" state="hidden" r:id="rId3"/></sheets></workbook>"#,
        )
        .unwrap();
        std::fs::write(
            src.join("xl/_rels/workbook.xml.rels"),
            r#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/><Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet2.xml"/><Relationship Id="rId3" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet3.xml"/></Relationships>"#,
        )
        .unwrap();
        for i in 1..=3 {
            std::fs::write(
                src.join(format!("xl/worksheets/sheet{i}.xml")),
                format!(
                    r#"<?xml version="1.0"?><worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData><row r="1"><c r="A1" t="inlineStr"><is><t>Sheet {i} invoice 100</t></is></c></row></sheetData></worksheet>"#
                ),
            )
            .unwrap();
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
        std::fs::write(
            src.join("[Content_Types].xml"),
            r#"<?xml version="1.0"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/></Types>"#,
        )
        .unwrap();
        std::fs::write(
            src.join("_rels/.rels"),
            r#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="word/document.xml"/></Relationships>"#,
        )
        .unwrap();
        std::fs::write(
            src.join("word/document.xml"),
            r#"<?xml version="1.0"?><w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body><w:p><w:r><w:t>Invoice 1</w:t></w:r></w:p></w:body></w:document>"#,
        )
        .unwrap();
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
