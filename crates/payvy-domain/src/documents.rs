//! What a document may be. A document is the original file a bill came
//! from: a PDF, a scan, a phone photo. Its type is read from its bytes, not
//! from what the sender claims, and it is stored under its content hash so
//! the same file arriving twice is caught.

use serde::{Deserialize, Serialize};

/// Large enough for a long scanned statement; small enough to keep one
/// request reasonable.
pub const MAX_BYTES: usize = 25 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Pdf,
    Png,
    Jpeg,
    Gif,
    Webp,
    Tiff,
}

impl Kind {
    /// From the file's first bytes. None for anything else. Word and Excel
    /// files are recognised separately by [`sniff_office`]; HEIC and other
    /// archives aren't accepted.
    pub fn sniff(bytes: &[u8]) -> Option<Self> {
        Some(match bytes {
            [b'%', b'P', b'D', b'F', b'-', ..] => Kind::Pdf,
            [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, ..] => Kind::Png,
            [0xFF, 0xD8, 0xFF, ..] => Kind::Jpeg,
            [b'G', b'I', b'F', b'8', b'7' | b'9', b'a', ..] => Kind::Gif,
            [
                b'R',
                b'I',
                b'F',
                b'F',
                _,
                _,
                _,
                _,
                b'W',
                b'E',
                b'B',
                b'P',
                ..,
            ] => Kind::Webp,
            [b'I', b'I', 0x2A, 0x00, ..] | [b'M', b'M', 0x00, 0x2A, ..] => Kind::Tiff,
            _ => return None,
        })
    }

    pub fn content_type(self) -> &'static str {
        match self {
            Kind::Pdf => "application/pdf",
            Kind::Png => "image/png",
            Kind::Jpeg => "image/jpeg",
            Kind::Gif => "image/gif",
            Kind::Webp => "image/webp",
            Kind::Tiff => "image/tiff",
        }
    }

    pub fn extension(self) -> &'static str {
        match self {
            Kind::Pdf => "pdf",
            Kind::Png => "png",
            Kind::Jpeg => "jpg",
            Kind::Gif => "gif",
            Kind::Webp => "webp",
            Kind::Tiff => "tif",
        }
    }
}

/// A Word or Excel file Payvy can convert to PDF. Recognised from the
/// bytes: a ZIP whose `[Content_Types].xml` declares the wordprocessing or
/// spreadsheet main part. Never from a filename or claimed content type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OfficeKind {
    Docx,
    Xlsx,
}

impl OfficeKind {
    pub fn extension(self) -> &'static str {
        match self {
            OfficeKind::Docx => "docx",
            OfficeKind::Xlsx => "xlsx",
        }
    }

    pub fn content_type(self) -> &'static str {
        match self {
            OfficeKind::Docx => {
                "application/vnd.openxmlformats-officedocument.wordprocessingml.document"
            }
            OfficeKind::Xlsx => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        }
    }

    /// "Word" or "Excel", for "Converted from Word".
    pub fn label(self) -> &'static str {
        match self {
            OfficeKind::Docx => "Word",
            OfficeKind::Xlsx => "Excel",
        }
    }

    /// The `documents.original_kind` value.
    pub fn as_str(self) -> &'static str {
        self.extension()
    }

    pub fn from_stored(value: &str) -> Option<Self> {
        match value {
            "docx" => Some(OfficeKind::Docx),
            "xlsx" => Some(OfficeKind::Xlsx),
            _ => None,
        }
    }
}

/// An Office file Payvy refuses, and why.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OfficeRefusal {
    /// `.docm`, `.xlsm` and friends: macros never run here.
    MacroEnabled,
    /// The old binary `.doc` and `.xls` (an OLE container).
    LegacyBinary,
    /// A ZIP that is too large, holds too many entries, or carries macros
    /// whatever its content types claim.
    HostileArchive,
}

impl OfficeRefusal {
    pub fn message(self) -> &'static str {
        match self {
            OfficeRefusal::MacroEnabled => {
                "macro-enabled Word and Excel files are not accepted; send a PDF instead"
            }
            OfficeRefusal::LegacyBinary => {
                "old Word and Excel files (.doc and .xls) are not accepted; send a PDF instead"
            }
            OfficeRefusal::HostileArchive => {
                "this Word or Excel file could not be accepted safely; send a PDF instead"
            }
        }
    }
}

/// What an Office-looking file is, from its bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Office {
    Convertible(OfficeKind),
    Refused(OfficeRefusal),
}

const OLE_MAGIC: &[u8] = &[0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1];
/// `[Content_Types].xml` is small; a hostile ZIP cannot make us read more.
const MAX_CONTENT_TYPES_BYTES: u64 = 1 << 20;
/// Most entries a Word or Excel file may hold.
pub const MAX_ARCHIVE_ENTRIES: usize = 1_000;
/// Most declared uncompressed bytes an archive may claim in total. A zip
/// bomb declares far more than the file itself holds.
pub const MAX_ARCHIVE_UNCOMPRESSED_BYTES: u64 = 200 * 1024 * 1024;

/// Why an archive is refused before it is converted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ArchiveCheck {
    Ok,
    Hostile,
    NotAnArchive,
}

/// Bounded, and never panics on any bytes: a panic in the zip crate is a
/// refusal, not a crash. Only entry names and declared sizes are read;
/// nothing is decompressed.
fn check_archive(bytes: &[u8]) -> ArchiveCheck {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut archive = match zip::ZipArchive::new(std::io::Cursor::new(bytes)) {
            Ok(a) => a,
            Err(_) => return ArchiveCheck::NotAnArchive,
        };
        if archive.len() > MAX_ARCHIVE_ENTRIES {
            return ArchiveCheck::Hostile;
        }
        let mut total: u64 = 0;
        for i in 0..archive.len() {
            let entry = match archive.by_index(i) {
                Ok(e) => e,
                Err(_) => return ArchiveCheck::NotAnArchive,
            };
            let name = entry.name().replace('\\', "/").to_lowercase();
            if name == "vbaproject.bin" || name.ends_with("/vbaproject.bin") {
                return ArchiveCheck::Hostile;
            }
            total = match total.checked_add(entry.size()) {
                Some(t) => t,
                None => return ArchiveCheck::Hostile,
            };
            if total > MAX_ARCHIVE_UNCOMPRESSED_BYTES {
                return ArchiveCheck::Hostile;
            }
        }
        ArchiveCheck::Ok
    }))
    .unwrap_or(ArchiveCheck::Hostile)
}

/// True when these bytes are a hostile Office archive: too many entries,
/// too much declared uncompressed data, or a `vbaProject.bin` macro part
/// whatever its content types say. Malformed archives are not hostile by
/// this check; they are simply not Office files.
pub fn archive_is_hostile(bytes: &[u8]) -> bool {
    check_archive(bytes) == ArchiveCheck::Hostile
}

/// Classifies a Word or Excel file from its bytes. None for anything else,
/// including a ZIP that is neither a Word nor an Excel file.
pub fn sniff_office(bytes: &[u8]) -> Option<Office> {
    if bytes.starts_with(OLE_MAGIC) {
        return Some(Office::Refused(OfficeRefusal::LegacyBinary));
    }
    if !bytes.starts_with(b"PK\x03\x04") {
        return None;
    }
    match check_archive(bytes) {
        ArchiveCheck::Hostile => {
            return Some(Office::Refused(OfficeRefusal::HostileArchive));
        }
        ArchiveCheck::NotAnArchive => return None,
        ArchiveCheck::Ok => {}
    }
    let content_types = read_content_types(bytes)?;
    if content_types.contains("macroEnabled") {
        return Some(Office::Refused(OfficeRefusal::MacroEnabled));
    }
    if content_types.contains("wordprocessingml.document.main") {
        return Some(Office::Convertible(OfficeKind::Docx));
    }
    if content_types.contains("spreadsheetml.sheet.main") {
        return Some(Office::Convertible(OfficeKind::Xlsx));
    }
    None
}

fn read_content_types(bytes: &[u8]) -> Option<String> {
    use std::io::Read;
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(bytes)).ok()?;
    let entry = archive.by_name("[Content_Types].xml").ok()?;
    if entry.size() > MAX_CONTENT_TYPES_BYTES {
        return None;
    }
    let mut text = String::new();
    entry
        .take(MAX_CONTENT_TYPES_BYTES)
        .read_to_string(&mut text)
        .ok()?;
    Some(text)
}

/// Where the kept original of a converted document lives. Content-addressed
/// per organization, like every document.
pub fn original_storage_key(org_id: &str, sha256_hex: &str, kind: OfficeKind) -> String {
    format!("orgs/{org_id}/documents/{sha256_hex}.{}", kind.extension())
}

/// The PDF's filename for a converted file: the original's name with a
/// `.pdf` extension.
pub fn pdf_filename(original: &str) -> String {
    let stem = original.rsplit_once('.').map_or(original, |(stem, _)| stem);
    let stem = if stem.is_empty() { "document" } else { stem };
    // Within `clean_filename`'s 200 characters, extension included.
    let stem: String = stem.chars().take(200 - ".pdf".len()).collect();
    let stem = if stem.is_empty() { "document" } else { &stem };
    format!("{stem}.pdf")
}

/// A `Content-Disposition: attachment` value for `filename`: the plain
/// `filename` drops `"` and `\`, and `filename*` carries the name
/// percent-encoded as UTF-8 for names outside ASCII.
pub fn attachment_disposition(filename: &str) -> String {
    let fallback: String = filename
        .chars()
        .filter(|c| *c != '"' && *c != '\\' && !c.is_control())
        .collect();
    let fallback = if fallback.trim().is_empty() {
        "document".to_owned()
    } else {
        fallback
    };
    let mut encoded = String::new();
    for b in filename.bytes() {
        if b.is_ascii_alphanumeric() || b"!#$&+-.^_`|~".contains(&b) {
            encoded.push(b as char);
        } else {
            encoded.push_str(&format!("%{b:02X}"));
        }
    }
    format!("attachment; filename=\"{fallback}\"; filename*=UTF-8''{encoded}")
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum DocumentError {
    #[error("the file is empty")]
    Empty,
    #[error("the file is {0} bytes; the limit is 25 MB")]
    TooLarge(usize),
    #[error("not a PDF, PNG, JPEG, GIF, WebP or TIFF file")]
    UnsupportedType,
}

pub fn check(bytes: &[u8]) -> Result<Kind, DocumentError> {
    if bytes.is_empty() {
        return Err(DocumentError::Empty);
    }
    if bytes.len() > MAX_BYTES {
        return Err(DocumentError::TooLarge(bytes.len()));
    }
    Kind::sniff(bytes).ok_or(DocumentError::UnsupportedType)
}

/// Where a document lives in the bucket. Content-addressed per organization,
/// so a retried upload writes the same object.
pub fn storage_key(org_id: &str, sha256_hex: &str, kind: Kind) -> String {
    format!("orgs/{org_id}/documents/{sha256_hex}.{}", kind.extension())
}

/// A filename safe to show and to put in a download header: no path, no
/// control characters, at most 200 characters.
pub fn clean_filename(name: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or("");
    let cleaned: String = base.chars().filter(|c| !c.is_control()).take(200).collect();
    let cleaned = cleaned.trim();
    if cleaned.is_empty() {
        "document".into()
    } else {
        cleaned.into()
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn type_comes_from_the_bytes() {
        assert_eq!(check(b"%PDF-1.7\n..."), Ok(Kind::Pdf));
        assert_eq!(check(&[0xFF, 0xD8, 0xFF, 0xE0, 0, 0]), Ok(Kind::Jpeg));
        assert_eq!(check(b"RIFF\x10\0\0\0WEBPVP8 "), Ok(Kind::Webp));
        assert_eq!(
            check(b"PK\x03\x04 a docx"),
            Err(DocumentError::UnsupportedType)
        );
        assert_eq!(check(b"<html>%PDF-"), Err(DocumentError::UnsupportedType));
        assert_eq!(check(b""), Err(DocumentError::Empty));
        assert_eq!(
            check(&vec![b'%'; MAX_BYTES + 1]),
            Err(DocumentError::TooLarge(MAX_BYTES + 1))
        );
    }

    /// A minimal stored (uncompressed) ZIP holding the given entries.
    pub(crate) fn zip_of(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut central = Vec::new();
        for (name, data) in entries {
            let offset = out.len() as u32;
            let crc = crc32(data);
            out.extend_from_slice(b"PK\x03\x04");
            out.extend_from_slice(&20u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes()); // stored
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&crc.to_le_bytes());
            out.extend_from_slice(&(data.len() as u32).to_le_bytes());
            out.extend_from_slice(&(data.len() as u32).to_le_bytes());
            out.extend_from_slice(&(name.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(name.as_bytes());
            out.extend_from_slice(data);
            central.extend_from_slice(b"PK\x01\x02");
            central.extend_from_slice(&20u16.to_le_bytes());
            central.extend_from_slice(&20u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&crc.to_le_bytes());
            central.extend_from_slice(&(data.len() as u32).to_le_bytes());
            central.extend_from_slice(&(data.len() as u32).to_le_bytes());
            central.extend_from_slice(&(name.len() as u16).to_le_bytes());
            for _ in 0..4 {
                central.extend_from_slice(&0u16.to_le_bytes());
            }
            central.extend_from_slice(&0u32.to_le_bytes());
            central.extend_from_slice(&offset.to_le_bytes());
            central.extend_from_slice(name.as_bytes());
        }
        let cd_offset = out.len() as u32;
        out.extend_from_slice(&central);
        out.extend_from_slice(b"PK\x05\x06");
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&(central.len() as u32).to_le_bytes());
        out.extend_from_slice(&cd_offset.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }

    fn crc32(data: &[u8]) -> u32 {
        let mut crc = 0xFFFF_FFFFu32;
        for b in data {
            crc ^= u32::from(*b);
            for _ in 0..8 {
                crc = if crc & 1 != 0 {
                    (crc >> 1) ^ 0xEDB8_8320
                } else {
                    crc >> 1
                };
            }
        }
        !crc
    }

    fn office_zip(main_content_type: &str) -> Vec<u8> {
        let types = format!(
            r#"<?xml version="1.0"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Override PartName="/main.xml" ContentType="{main_content_type}"/></Types>"#
        );
        zip_of(&[("[Content_Types].xml", types.as_bytes())])
    }

    #[test]
    fn office_type_comes_from_content_types() {
        assert_eq!(
            sniff_office(&office_zip(
                "application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"
            )),
            Some(Office::Convertible(OfficeKind::Docx))
        );
        assert_eq!(
            sniff_office(&office_zip(
                "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"
            )),
            Some(Office::Convertible(OfficeKind::Xlsx))
        );
        assert_eq!(
            sniff_office(&office_zip(
                "application/vnd.ms-word.document.macroEnabled.main+xml"
            )),
            Some(Office::Refused(OfficeRefusal::MacroEnabled))
        );
        assert_eq!(
            sniff_office(&office_zip(
                "application/vnd.ms-excel.sheet.macroEnabled.main+xml"
            )),
            Some(Office::Refused(OfficeRefusal::MacroEnabled))
        );
        // A ZIP that is neither, and a legacy binary file.
        assert_eq!(
            sniff_office(&office_zip("application/vnd.example.other")),
            None
        );
        assert_eq!(sniff_office(b"PK\x03\x04 not a zip at all"), None);
        assert_eq!(
            sniff_office(&[0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1, 0, 0]),
            Some(Office::Refused(OfficeRefusal::LegacyBinary))
        );
        assert_eq!(sniff_office(b"%PDF-1.7"), None);
        assert_eq!(pdf_filename("Invoice 42.docx"), "Invoice 42.pdf");
        assert_eq!(pdf_filename("noext"), "noext.pdf");
    }

    /// A ZIP whose central directory claims `declared` uncompressed bytes
    /// for one small entry: a zip bomb's shape.
    fn zip_claiming(declared: u32) -> Vec<u8> {
        let types = br#"<Types><Override PartName="/m.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/></Types>"#;
        let mut out = zip_of(&[("[Content_Types].xml", types)]);
        // Rewrite the central directory's uncompressed size (offset 24 in
        // the PK\x01\x02 record) to the claimed size.
        let pos = out
            .windows(4)
            .position(|w| w == b"PK\x01\x02")
            .expect("central directory");
        out[pos + 24..pos + 28].copy_from_slice(&declared.to_le_bytes());
        out
    }

    #[test]
    fn hostile_archives_are_refused_and_never_panic() {
        let docx_type =
            "application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml";
        // Zip bomb: a small file claiming more than the summed-size cap.
        let bomb = zip_claiming(u32::MAX);
        assert!(archive_is_hostile(&bomb));
        assert_eq!(
            sniff_office(&bomb),
            Some(Office::Refused(OfficeRefusal::HostileArchive))
        );
        // Too many entries.
        let entries: Vec<(String, Vec<u8>)> = (0..MAX_ARCHIVE_ENTRIES + 1)
            .map(|i| (format!("f{i}.xml"), b"x".to_vec()))
            .collect();
        let refs: Vec<(&str, &[u8])> = entries
            .iter()
            .map(|(n, d)| (n.as_str(), d.as_slice()))
            .collect();
        let many = zip_of(&refs);
        assert!(archive_is_hostile(&many));
        assert_eq!(
            sniff_office(&many),
            Some(Office::Refused(OfficeRefusal::HostileArchive))
        );
        // vbaProject.bin under a clean, non-macro content type.
        let types =
            format!(r#"<Types><Override PartName="/m.xml" ContentType="{docx_type}"/></Types>"#);
        let vba = zip_of(&[
            ("[Content_Types].xml", types.as_bytes()),
            ("word/vbaProject.bin", b"MZ fake macros"),
        ]);
        assert!(archive_is_hostile(&vba));
        assert_eq!(
            sniff_office(&vba),
            Some(Office::Refused(OfficeRefusal::HostileArchive))
        );
        // Malformed ZIPs: refused (not Office), and no panic on any bytes.
        for junk in [
            b"PK\x03\x04".to_vec(),
            b"PK\x03\x04garbagegarbage".to_vec(),
            vec![0xFF; 64],
            zip_claiming(10)[..20].to_vec(),
        ] {
            assert_eq!(sniff_office(&junk), None);
            assert!(!archive_is_hostile(&junk) || sniff_office(&junk).is_some());
        }
        // A clean Office file is not hostile.
        assert!(!archive_is_hostile(&office_zip(docx_type)));
    }

    #[test]
    fn pdf_filename_and_disposition_stay_bounded() {
        let long = format!("{}.docx", "a".repeat(500));
        let name = pdf_filename(&long);
        assert!(name.chars().count() <= 200, "{name}");
        assert!(name.ends_with(".pdf"));
        let d = attachment_disposition("evil\";\\name.docx");
        assert!(!d.contains("\\\""), "{d}");
        assert!(d.contains("filename*=UTF-8''"), "{d}");
        assert!(attachment_disposition("réçu.docx").contains("%C3%A9"));
    }

    #[test]
    fn filenames_lose_paths_and_control_characters() {
        assert_eq!(clean_filename("../../etc/passwd"), "passwd");
        assert_eq!(
            clean_filename("C:\\Users\\a\\Invoice 42.pdf"),
            "Invoice 42.pdf"
        );
        assert_eq!(clean_filename("bad\r\nname.pdf"), "badname.pdf");
        assert_eq!(clean_filename("   "), "document");
    }
}
