//! Office-to-PDF conversion and its containment, plus the clamd client,
//! shared by the Payvy server (local backend) and the `payvy-converter`
//! service (remote backend). Word files (`.docx`) go through `vwrite`
//! and spreadsheets (`.xlsx`) go through LibreOffice. The file being
//! converted can be hostile, so every run is contained: cleared
//! environment, one run per file, the whole process group killed on
//! timeout, error or drop, bounded concurrency, and size- and
//! page-checked output.

pub mod convert;
pub mod fetch;
pub mod scan;
pub mod service;

pub use convert::{
    ByKind, ConvertError, ConvertLimits, Isolation, LibreOffice, Limiter, MAX_PAGES,
    MAX_STDERR_BYTES, Vwrite, build_command, build_vwrite_command, check_pdf, check_pdf_with_limit,
    concurrency_from_env, decide_isolation, decide_isolation_service, security_profile_xcu,
};
pub use scan::{Scanner, Verdict};

use payvy_domain::documents::Kind;

/// Page count read from the file, or None when it can't be read as a PDF.
/// Pure and blocking (PDF parsing); callers run it off the async runtime.
pub fn count_pdf_pages(bytes: &[u8]) -> Option<u32> {
    count_pdf_inner(bytes)
}

/// More pages than any invoice has; a file claiming more is unreadable.
pub const MAX_COUNTABLE_PAGES: u32 = 2_000;

fn count_pdf_inner(bytes: &[u8]) -> Option<u32> {
    let from_metadata = lopdf::Document::load_metadata_mem(bytes)
        .ok()
        .map(|m| m.page_count);
    if let Some(n) = from_metadata.filter(|n| *n > 0) {
        return (n <= MAX_COUNTABLE_PAGES).then_some(n);
    }
    let doc = lopdf::Document::load_mem(bytes).ok()?;
    let n = doc.get_pages().len();
    u32::try_from(n)
        .ok()
        .filter(|n| (1..=MAX_COUNTABLE_PAGES).contains(n))
}

/// Async page count for a PDF (parsing runs on a blocking thread).
pub async fn count_pages(bytes: Vec<u8>, kind: Kind) -> Option<u32> {
    if kind != Kind::Pdf {
        return Some(1);
    }
    tokio::task::spawn_blocking(move || count_pdf_pages(&bytes))
        .await
        .ok()
        .flatten()
}
