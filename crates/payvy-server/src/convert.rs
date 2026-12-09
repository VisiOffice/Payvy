//! Converting a Word or Excel file to PDF (issue #239). Optional, like the
//! malware scan: self-hosted installs set `PAYVY_OFFICE_CONVERTER` to a
//! LibreOffice program (for example `/usr/bin/soffice`); unset means Word
//! and Excel files are refused, as before.
//!
//! The real converter runs LibreOffice headless in a fresh temp directory
//! with its own profile, a wall-clock timeout that kills the process, no
//! network and a memory limit where the platform tools exist, macros
//! disabled, and removes the temp directory afterwards. Tests use a fake
//! and never run LibreOffice; one ignored test runs the real one when the
//! setting is present.
//!
//! Spreadsheets: LibreOffice prints every visible sheet in order; hidden
//! sheets are left out, and saved values are shown (formulas are not
//! recalculated and external links are not refreshed, because nothing
//! opens the file for editing). Each sheet is fitted to one page wide by
//! the `SinglePageSheets` export option.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use payvy_domain::documents::{Kind, OfficeKind};

/// A converted file over this many pages is refused.
pub const MAX_PAGES: u32 = 200;
/// How long one conversion may run.
pub const TIMEOUT: Duration = Duration::from_secs(60);
/// Virtual memory a conversion may use, where `prlimit` exists. LibreOffice
/// reserves several GiB of address space, so this bounds runaway growth
/// rather than its working set.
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

/// LibreOffice headless (`soffice --headless --convert-to pdf`).
pub struct LibreOffice {
    pub program: String,
    pub timeout: Duration,
}

impl LibreOffice {
    /// From `PAYVY_OFFICE_CONVERTER`; None when unset or empty.
    pub fn from_env() -> anyhow::Result<Option<Self>> {
        match std::env::var("PAYVY_OFFICE_CONVERTER") {
            Ok(program) if !program.trim().is_empty() => Ok(Some(Self {
                program: program.trim().to_owned(),
                timeout: TIMEOUT,
            })),
            _ => Ok(None),
        }
    }

    pub fn new(program: impl Into<String>) -> Self {
        Self {
            program: program.into(),
            timeout: TIMEOUT,
        }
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

impl LibreOffice {
    async fn convert_inner(&self, bytes: &[u8], kind: OfficeKind) -> Result<Vec<u8>, ConvertError> {
        // A spreadsheet's hidden sheets are left out: LibreOffice exports
        // every sheet in the workbook, so the copy it converts from has the
        // hidden sheets removed from its workbook list. The kept original
        // is untouched; formulas and saved values are as they arrived.
        let bytes_owned;
        let bytes = if kind == OfficeKind::Xlsx {
            bytes_owned = strip_hidden_sheets(bytes).unwrap_or_else(|_| bytes.to_vec());
            &bytes_owned
        } else {
            bytes
        };
        let dir = TempDir::new().map_err(|_| ConvertError::Failed)?;
        let input = dir.path().join(format!("input.{}", kind.extension()));
        std::fs::write(&input, bytes).map_err(|_| ConvertError::Failed)?;
        let profile = dir.path().join("profile");
        std::fs::create_dir_all(&profile).map_err(|_| ConvertError::Failed)?;

        let convert_to = match kind {
            OfficeKind::Docx => "pdf".to_owned(),
            // Every visible sheet, in order, each fitted to the page.
            OfficeKind::Xlsx => {
                "pdf:calc_pdf_Export:{\"SinglePageSheets\":{\"type\":\"boolean\",\"value\":\"true\"}}"
                    .to_owned()
            }
        };
        // Most isolated first; a platform that refuses a wrapper (a
        // container without unshare permission, say) falls back to the
        // next, so isolation is used where the platform allows it.
        let mut last = ConvertError::Failed;
        for argv in converter_attempts(&self.program) {
            let _ = std::fs::remove_file(dir.path().join("input.pdf"));
            match self
                .run_once(&argv, &convert_to, &input, &profile, dir.path())
                .await
            {
                Ok(pdf) => return check_pdf(pdf).await,
                Err(ConvertError::TimedOut) => return Err(ConvertError::TimedOut),
                Err(e) => last = e,
            }
        }
        Err(last)
    }

    async fn run_once(
        &self,
        argv: &[String],
        convert_to: &str,
        input: &Path,
        profile: &Path,
        outdir: &Path,
    ) -> Result<Vec<u8>, ConvertError> {
        let mut command = tokio::process::Command::new(&argv[0]);
        command.args(&argv[1..]);
        command
            .arg("--headless")
            .arg("--norestore")
            .arg("--nologo")
            // Macros never run: nothing opens the file for editing, and the
            // profile is fresh with the default high macro security.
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
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        // Own process group, so the timeout kills LibreOffice's children
        // with it.
        #[cfg(unix)]
        command.process_group(0);
        let mut child = command.spawn().map_err(|_| ConvertError::Failed)?;
        let pid = child.id();
        let output = match tokio::time::timeout(self.timeout, child.wait()).await {
            Ok(Ok(_)) => child
                .wait_with_output()
                .await
                .map_err(|_| ConvertError::Failed)?,
            Ok(Err(_)) => return Err(ConvertError::Failed),
            Err(_) => {
                // Kill the whole process group, not just the leader.
                #[cfg(unix)]
                if let Some(pid) = pid {
                    kill_process_group(pid);
                }
                let _ = child.kill().await;
                return Err(ConvertError::TimedOut);
            }
        };
        if !output.status.success() {
            return Err(ConvertError::Failed);
        }
        let pdf_path = outdir.join("input.pdf");
        std::fs::read(&pdf_path).map_err(|_| ConvertError::Failed)
    }
}

#[cfg(unix)]
fn kill_process_group(pid: u32) {
    // No libc dependency: `kill` is the system tool in every base install.
    // A failed kill is followed by killing the child directly in the caller.
    let _ = std::process::Command::new("/bin/kill")
        .arg("-KILL")
        .arg(format!("-{pid}"))
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
}

/// The command that runs the converter: no network (`unshare -n`) and a
/// memory limit (`prlimit`), where those tools exist. Most isolated first.
fn converter_attempts(program: &str) -> Vec<Vec<String>> {
    let base = vec![program.to_owned()];
    let with_prlimit = if Path::new("/usr/bin/prlimit").exists() {
        let mut wrapped = vec![
            "/usr/bin/prlimit".to_owned(),
            format!("--as={MEMORY_BYTES}"),
            "--".to_owned(),
        ];
        wrapped.extend(base.clone());
        wrapped
    } else {
        base.clone()
    };
    let mut attempts = Vec::new();
    if Path::new("/usr/bin/unshare").exists() {
        let mut wrapped = vec![
            "/usr/bin/unshare".to_owned(),
            "-n".to_owned(),
            "--".to_owned(),
        ];
        wrapped.extend(with_prlimit.clone());
        attempts.push(wrapped);
    }
    attempts.push(with_prlimit);
    if attempts.last().map(Vec::as_slice) != Some(base.as_slice()) {
        attempts.push(base);
    }
    attempts
}

/// A copy of a workbook with its hidden sheets taken out of the workbook's
/// sheet list, so the converter never prints them. The sheet files stay in
/// the archive, unreferenced; nothing else changes.
fn strip_hidden_sheets(bytes: &[u8]) -> anyhow::Result<Vec<u8>> {
    use std::io::{Read, Write};
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(bytes))?;
    let mut workbook = String::new();
    archive
        .by_name("xl/workbook.xml")?
        .read_to_string(&mut workbook)?;
    let stripped = without_hidden_sheets(&workbook);
    if stripped == workbook {
        return Ok(bytes.to_vec());
    }
    let mut out = Vec::new();
    {
        let mut writer = zip::ZipWriter::new(std::io::Cursor::new(&mut out));
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        for i in 0..archive.len() {
            let mut entry = archive.by_index(i)?;
            let name = entry.name().to_owned();
            writer.start_file(&name, options)?;
            if name == "xl/workbook.xml" {
                writer.write_all(stripped.as_bytes())?;
            } else {
                let mut data = Vec::new();
                entry.read_to_end(&mut data)?;
                writer.write_all(&data)?;
            }
        }
        writer.finish()?;
    }
    Ok(out)
}

/// `workbook.xml` without its `<sheet ... state="hidden" .../>` entries
/// (and `veryHidden`).
fn without_hidden_sheets(workbook: &str) -> String {
    let mut out = String::with_capacity(workbook.len());
    let mut rest = workbook;
    while let Some(start) = rest.find("<sheet ") {
        let Some(end) = rest[start..].find('>') else {
            break;
        };
        let tag = &rest[start..start + end + 1];
        out.push_str(&rest[..start]);
        if !tag.contains("state=\"hidden\"")
            && !tag.contains("state=\"veryHidden\"")
            && !tag.contains("state='hidden'")
            && !tag.contains("state='veryHidden'")
        {
            out.push_str(tag);
        }
        rest = &rest[start + end + 1..];
    }
    out.push_str(rest);
    out
}

/// Checks the result is a PDF within the page limit.
pub async fn check_pdf(pdf: Vec<u8>) -> Result<Vec<u8>, ConvertError> {
    if payvy_domain::documents::Kind::sniff(&pdf) != Some(Kind::Pdf) {
        return Err(ConvertError::Failed);
    }
    match crate::page_count::count(pdf.clone(), Kind::Pdf).await {
        Some(n) if n > MAX_PAGES => Err(ConvertError::TooManyPages(MAX_PAGES)),
        _ => Ok(pdf),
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
        Box::pin(async move { check_pdf((self.rule)(bytes, kind)?).await })
    }
}

/// A fresh temp directory, removed when dropped.
struct TempDir(PathBuf);

impl TempDir {
    fn new() -> std::io::Result<Self> {
        let dir =
            std::env::temp_dir().join(format!("payvy-convert-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir)?;
        Ok(Self(dir))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn blank_pdf(pages: usize) -> Vec<u8> {
        // Reuse the page-count test's builder shape via a minimal PDF.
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

    #[test]
    fn hidden_sheets_leave_the_workbook_list() {
        let workbook = r#"<workbook><sheets><sheet name="One" sheetId="1" r:id="rId1"/><sheet name="Two" sheetId="2" state="hidden" r:id="rId2"/><sheet name="Three" sheetId="3" state="veryHidden" r:id="rId3"/></sheets></workbook>"#;
        let out = without_hidden_sheets(workbook);
        assert!(out.contains("One"), "{out}");
        assert!(!out.contains("Two"), "{out}");
        assert!(!out.contains("Three"), "{out}");
        assert_eq!(without_hidden_sheets("<workbook/>"), "<workbook/>");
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
    }

    /// The real converter, only when `PAYVY_OFFICE_CONVERTER` is set.
    #[tokio::test]
    #[ignore = "runs LibreOffice; set PAYVY_OFFICE_CONVERTER"]
    async fn real_libreoffice_converts_a_docx() {
        let Some(converter) = LibreOffice::from_env().unwrap() else {
            return;
        };
        // A minimal docx LibreOffice can open.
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

    /// The real converter on a spreadsheet: two visible sheets and one
    /// hidden sheet become a two-page PDF with the visible sheets only.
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
        // Built with the system zip tool in the ignored test only.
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
