//! Invoices a vendor uploads through the portal (issue #182): how the
//! signed-in vendor bears on the vendor match, what a vendor may type with a
//! file, and the public status of an upload.
//!
//! The upload is read and matched like any other inbox document. The vendor
//! the contact signs in for is a hint: it settles a reading that names no
//! vendor on file, or several including it, and agrees with a match to it.
//! When the reading points to another vendor, the document stays with the
//! signed-in vendor at medium confidence (never re-guessed to the other one)
//! and fails the `portal_vendor` check, so a person decides. The hint never
//! wins silently.

use serde::{Deserialize, Serialize};

use crate::extraction::{Candidate, Check, Confidence, VendorMatch};

/// The check a portal document's reading carries.
pub const CHECK: &str = "portal_vendor";

/// The longest PO number a vendor may type.
pub const MAX_PO_NUMBER: usize = 64;

/// The reading's match, with the signed-in vendor taken into account.
/// `vendor` is the hint's candidate when that vendor is still on file.
pub fn hinted_match<Id: Clone + PartialEq>(
    matched: VendorMatch<Id>,
    hint: &Id,
    vendor: Option<&Candidate<Id>>,
) -> (VendorMatch<Id>, Check) {
    let Some(vendor) = vendor else {
        // The vendor is gone (or not a candidate): the reading stands, and a
        // person looks.
        return (
            matched,
            Check {
                check: CHECK.into(),
                ok: false,
                detail: "uploaded through the vendor portal by a vendor no longer on file; a person picks the vendor".into(),
            },
        );
    };
    let portal = format!(
        "uploaded through the vendor portal by a contact of {}",
        vendor.name
    );
    let agreed = |mut reasons: Vec<String>| {
        reasons.push(portal.clone());
        (
            VendorMatch::Matched {
                vendor_id: vendor.id.clone(),
                name: vendor.name.clone(),
                confidence: Confidence::High,
                reasons,
            },
            Check {
                check: CHECK.into(),
                ok: true,
                detail: portal.clone(),
            },
        )
    };
    match matched {
        VendorMatch::Matched {
            vendor_id, reasons, ..
        } if vendor_id == *hint => agreed(reasons),
        VendorMatch::NoMatch { reason: None } => agreed(Vec::new()),
        VendorMatch::NoMatch { reason: Some(r) } => disagreed(vendor, &portal, &r),
        VendorMatch::Ambiguous { vendor_ids } if vendor_ids.contains(hint) => agreed(Vec::new()),
        VendorMatch::Matched { name, .. } => {
            disagreed(vendor, &portal, &format!("matches {name} on file"))
        }
        VendorMatch::Ambiguous { vendor_ids } => disagreed(
            vendor,
            &portal,
            &format!("fits {} other vendors on file", vendor_ids.len()),
        ),
    }
}

fn disagreed<Id: Clone>(
    vendor: &Candidate<Id>,
    portal: &str,
    reading: &str,
) -> (VendorMatch<Id>, Check) {
    let detail = format!("{portal}, but the invoice {reading}; a person confirms the vendor");
    (
        VendorMatch::Matched {
            vendor_id: vendor.id.clone(),
            name: vendor.name.clone(),
            confidence: Confidence::Medium,
            reasons: vec![detail.clone()],
        },
        Check {
            check: CHECK.into(),
            ok: false,
            detail,
        },
    )
}

/// The PO number a vendor typed: trimmed, empty is none, at most
/// [`MAX_PO_NUMBER`] characters, no control characters.
pub fn po_number(raw: Option<&str>) -> Result<Option<String>, String> {
    let Some(raw) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    if raw.chars().count() > MAX_PO_NUMBER || raw.chars().any(char::is_control) {
        return Err(format!(
            "a PO number is at most {MAX_PO_NUMBER} characters, without control characters"
        ));
    }
    Ok(Some(raw.to_owned()))
}

/// Whether a file fits the company's size limit.
pub fn check_size(len: usize, max_mb: i32) -> Result<(), String> {
    let max = usize::try_from(max_mb.max(1)).unwrap_or(1) * 1024 * 1024;
    if len > max {
        return Err(format!(
            "the file is {:.1} MB; this company takes files up to {max_mb} MB",
            len as f64 / (1024.0 * 1024.0)
        ));
    }
    Ok(())
}

/// What a vendor is told about an upload.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UploadStatus {
    Received,
    /// The same file arrived before, from this vendor.
    Duplicate,
    /// The malware scan refused it.
    NotAccepted,
}

impl UploadStatus {
    pub fn label(self) -> &'static str {
        match self {
            UploadStatus::Received => "Received",
            UploadStatus::Duplicate => "Duplicate",
            UploadStatus::NotAccepted => "Not accepted",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn acme() -> Candidate<u32> {
        Candidate {
            id: 1,
            name: "Acme Plumbing".into(),
            email: None,
            account_numbers: Vec::new(),
        }
    }

    fn matched(id: u32, confidence: Confidence) -> VendorMatch<u32> {
        VendorMatch::Matched {
            vendor_id: id,
            name: format!("vendor {id}"),
            confidence,
            reasons: vec!["the name matches".into()],
        }
    }

    #[test]
    fn agreeing_with_the_reading_is_high() {
        let (m, check) = hinted_match(matched(1, Confidence::Medium), &1, Some(&acme()));
        assert!(check.ok);
        match m {
            VendorMatch::Matched {
                vendor_id,
                confidence,
                reasons,
                ..
            } => {
                assert_eq!(vendor_id, 1);
                assert_eq!(confidence, Confidence::High);
                assert_eq!(reasons.len(), 2);
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn no_vendor_on_file_or_a_tie_including_it_settles_on_the_hint() {
        for reading in [
            VendorMatch::no_match(),
            VendorMatch::Ambiguous {
                vendor_ids: vec![1, 2],
            },
        ] {
            let (m, check) = hinted_match(reading, &1, Some(&acme()));
            assert!(check.ok);
            assert!(matches!(
                m,
                VendorMatch::Matched {
                    vendor_id: 1,
                    confidence: Confidence::High,
                    ..
                }
            ));
        }
    }

    #[test]
    fn another_vendor_is_flagged_never_taken() {
        for reading in [
            matched(2, Confidence::High),
            VendorMatch::Ambiguous {
                vendor_ids: vec![2, 3],
            },
        ] {
            let (m, check) = hinted_match(reading, &1, Some(&acme()));
            assert!(!check.ok, "{}", check.detail);
            assert_eq!(check.check, CHECK);
            // Still the signed-in vendor, but not at a confidence anything
            // acts on by itself.
            assert!(matches!(
                m,
                VendorMatch::Matched {
                    vendor_id: 1,
                    confidence: Confidence::Medium,
                    ..
                }
            ));
        }
    }

    #[test]
    fn a_vendor_gone_from_file_leaves_the_reading_and_flags_it() {
        let (m, check) = hinted_match(VendorMatch::no_match(), &1, None);
        assert!(!check.ok);
        assert_eq!(m, VendorMatch::no_match());
    }

    #[test]
    fn po_numbers_are_short_plain_text() {
        assert_eq!(po_number(None), Ok(None));
        assert_eq!(po_number(Some("  ")), Ok(None));
        assert_eq!(po_number(Some(" PO-42 ")), Ok(Some("PO-42".into())));
        assert!(po_number(Some(&"9".repeat(65))).is_err());
        assert!(po_number(Some("PO\n42")).is_err());
    }

    #[test]
    fn size_is_checked_against_the_company_limit() {
        assert!(check_size(20 * 1024 * 1024, 20).is_ok());
        assert!(check_size(20 * 1024 * 1024 + 1, 20).is_err());
        assert!(check_size(2 * 1024 * 1024, 1).is_err());
    }
}
