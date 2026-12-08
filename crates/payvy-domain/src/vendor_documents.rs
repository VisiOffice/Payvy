//! Pure rules for vendor documents (W-9, W-8, COI, contracts, etc.),
//! document requests, expiry classification in the company's time zone, and
//! taxpayer ID (EIN / SSN) validation.

use std::fmt;

use chrono::NaiveDate;
use serde::{Deserialize, Deserializer, Serialize};

use crate::requests::DocKind;

pub const DEFAULT_EXPIRING_WITHIN_DAYS: i64 = 30;
pub const MAX_EXPIRING_WITHIN_DAYS: i64 = 365;
pub const MAX_NOTE_CHARS: usize = 500;
pub const MAX_REASON_CHARS: usize = 500;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DocumentStatus {
    Submitted,
    Accepted,
    Rejected,
    Superseded,
}

impl DocumentStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Submitted => "submitted",
            Self::Accepted => "accepted",
            Self::Rejected => "rejected",
            Self::Superseded => "superseded",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "submitted" => Some(Self::Submitted),
            "accepted" => Some(Self::Accepted),
            "rejected" => Some(Self::Rejected),
            "superseded" => Some(Self::Superseded),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RequestStatus {
    Open,
    Fulfilled,
    Cancelled,
}

impl RequestStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Fulfilled => "fulfilled",
            Self::Cancelled => "cancelled",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "open" => Some(Self::Open),
            "fulfilled" => Some(Self::Fulfilled),
            "cancelled" => Some(Self::Cancelled),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExpiryState {
    Expired,
    ExpiringSoon,
    Valid,
}

impl ExpiryState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Expired => "expired",
            Self::ExpiringSoon => "expiring_soon",
            Self::Valid => "valid",
        }
    }
}

/// Classifies a document's `expires_on` date against the company's current
/// calendar date (`Cx::today`). Returns `(state, days_until_expiry)` where
/// negative days mean the document has already expired.
pub fn classify_expiry(
    expires_on: NaiveDate,
    today: NaiveDate,
    within_days: i64,
) -> (ExpiryState, i64) {
    let days = (expires_on - today).num_days();
    let state = if days < 0 {
        ExpiryState::Expired
    } else if days <= within_days {
        ExpiryState::ExpiringSoon
    } else {
        ExpiryState::Valid
    };
    (state, days)
}

/// An open request is overdue once its due date is strictly before the
/// company's today.
pub fn is_request_overdue(
    due_on: Option<NaiveDate>,
    status: RequestStatus,
    today: NaiveDate,
) -> bool {
    status == RequestStatus::Open && due_on.is_some_and(|d| d < today)
}

/// Whether accepting a document of `doc_kind` fulfils an open document request
/// asking for `requested_kind`: exact kind match, or either tax form (W-9 / W-8)
/// for a tax-form request (mirroring `DocKind::fits` without letting an
/// unrelated `other` document close a specific paperwork request).
pub fn fulfils_request(doc_kind: DocKind, requested_kind: DocKind) -> bool {
    doc_kind == requested_kind || (requested_kind.is_tax_form() && doc_kind.is_tax_form())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TinType {
    Ein,
    Ssn,
}

impl TinType {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ein => "ein",
            Self::Ssn => "ssn",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "ein" => Some(Self::Ein),
            "ssn" => Some(Self::Ssn),
            _ => None,
        }
    }
}

/// Deserializes a raw taxpayer ID string without ever echoing the rejected
/// value in serde or Debug output.
#[derive(Clone)]
pub struct SecretTin(String);

impl SecretTin {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for SecretTin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

impl<'de> Deserialize<'de> for SecretTin {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;

        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = SecretTin;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a 9-digit taxpayer ID string")
            }

            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Ok(SecretTin(v.to_owned()))
            }

            fn visit_string<E: serde::de::Error>(self, v: String) -> Result<Self::Value, E> {
                Ok(SecretTin(v))
            }

            fn visit_i64<E: serde::de::Error>(self, _: i64) -> Result<Self::Value, E> {
                Err(E::custom("taxpayer ID must be a string"))
            }

            fn visit_u64<E: serde::de::Error>(self, _: u64) -> Result<Self::Value, E> {
                Err(E::custom("taxpayer ID must be a string"))
            }

            fn visit_f64<E: serde::de::Error>(self, _: f64) -> Result<Self::Value, E> {
                Err(E::custom("taxpayer ID must be a string"))
            }
        }

        deserializer.deserialize_any(Visitor)
    }
}

/// Static error type carrying zero input bytes so a TIN can never leak through
/// an error message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum TinError {
    #[error("taxpayer ID must be 9 digits (XX-XXXXXXX for EIN or XXX-XX-XXXX for SSN)")]
    InvalidFormat,
}

/// A validated 9-digit US taxpayer ID. Never implements `Serialize`, and its
/// `Debug` representation only shows the type and last four digits.
#[derive(Clone, PartialEq, Eq)]
pub struct ValidatedTin {
    tin_type: TinType,
    digits: String,
}

impl ValidatedTin {
    pub fn tin_type(&self) -> TinType {
        self.tin_type
    }

    /// Plain 9-digit string, for sealing under `PAYVY_SECRETS_KEY` only.
    pub fn digits(&self) -> &str {
        &self.digits
    }

    pub fn last4(&self) -> &str {
        &self.digits[5..9]
    }
}

impl fmt::Debug for ValidatedTin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ValidatedTin")
            .field("tin_type", &self.tin_type)
            .field("last4", &self.last4())
            .finish()
    }
}

/// Validates and normalizes a US taxpayer ID (EIN or SSN) to 9 ASCII digits.
///
/// Accepts:
/// - 9 contiguous ASCII digits (`123456789`)
/// - `XX-XXXXXXX` for EIN (`12-3456789`)
/// - `XXX-XX-XXXX` for SSN (`123-45-6789`)
///
/// Refuses all-zero values, wrong lengths, letters, spaces, or mismatched
/// hyphenation. The error never echoes any part of the input.
pub fn validate_tin(tin_type: TinType, raw: &str) -> Result<ValidatedTin, TinError> {
    let trimmed = raw.trim();
    let bytes = trimmed.as_bytes();
    let valid_shape = match (tin_type, bytes.len()) {
        (_, 9) => bytes.iter().all(u8::is_ascii_digit),
        (TinType::Ein, 10) => {
            bytes[2] == b'-'
                && bytes[..2].iter().all(u8::is_ascii_digit)
                && bytes[3..].iter().all(u8::is_ascii_digit)
        }
        (TinType::Ssn, 11) => {
            bytes[3] == b'-'
                && bytes[6] == b'-'
                && bytes[..3].iter().all(u8::is_ascii_digit)
                && bytes[4..6].iter().all(u8::is_ascii_digit)
                && bytes[7..].iter().all(u8::is_ascii_digit)
        }
        _ => false,
    };
    if !valid_shape {
        return Err(TinError::InvalidFormat);
    }
    let digits: String = trimmed.chars().filter(char::is_ascii_digit).collect();
    if digits.len() != 9 || digits == "000000000" {
        return Err(TinError::InvalidFormat);
    }
    Ok(ValidatedTin { tin_type, digits })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(s: &str) -> NaiveDate {
        s.parse().unwrap()
    }

    #[test]
    fn expiry_classification_respects_today_and_window() {
        let today = d("2026-06-15");
        assert_eq!(
            classify_expiry(d("2026-06-14"), today, 30),
            (ExpiryState::Expired, -1)
        );
        assert_eq!(
            classify_expiry(d("2026-06-15"), today, 30),
            (ExpiryState::ExpiringSoon, 0)
        );
        assert_eq!(
            classify_expiry(d("2026-06-15"), today, 0),
            (ExpiryState::ExpiringSoon, 0)
        );
        assert_eq!(
            classify_expiry(d("2026-07-15"), today, 30),
            (ExpiryState::ExpiringSoon, 30)
        );
        assert_eq!(
            classify_expiry(d("2026-07-16"), today, 30),
            (ExpiryState::Valid, 31)
        );
    }

    #[test]
    fn request_overdue_depends_on_open_status_and_today() {
        let today = d("2026-06-15");
        assert!(is_request_overdue(
            Some(d("2026-06-14")),
            RequestStatus::Open,
            today
        ));
        assert!(!is_request_overdue(
            Some(d("2026-06-15")),
            RequestStatus::Open,
            today
        ));
        assert!(!is_request_overdue(
            Some(d("2026-06-14")),
            RequestStatus::Fulfilled,
            today
        ));
        assert!(!is_request_overdue(
            Some(d("2026-06-14")),
            RequestStatus::Cancelled,
            today
        ));
        assert!(!is_request_overdue(None, RequestStatus::Open, today));
    }

    #[test]
    fn request_fulfilment_matches_exact_or_tax_form_pair() {
        assert!(fulfils_request(DocKind::W9, DocKind::W9));
        assert!(fulfils_request(DocKind::W8, DocKind::W9));
        assert!(fulfils_request(DocKind::W9, DocKind::W8));
        assert!(fulfils_request(DocKind::Coi, DocKind::Coi));
        assert!(!fulfils_request(DocKind::Other, DocKind::Coi));
        assert!(!fulfils_request(DocKind::Contract, DocKind::Coi));
        assert!(!fulfils_request(DocKind::Other, DocKind::W9));
        assert!(fulfils_request(DocKind::Other, DocKind::Other));
    }

    #[test]
    fn tin_validation_accepts_valid_formats_and_never_leaks_value() {
        let ein = validate_tin(TinType::Ein, "12-3456789").unwrap();
        assert_eq!(ein.tin_type(), TinType::Ein);
        assert_eq!(ein.digits(), "123456789");
        assert_eq!(ein.last4(), "6789");
        let debug = format!("{ein:?}");
        assert!(!debug.contains("123456789"));
        assert!(debug.contains("6789"));

        let ein_plain = validate_tin(TinType::Ein, " 987654321 ").unwrap();
        assert_eq!(ein_plain.digits(), "987654321");
        assert_eq!(ein_plain.last4(), "4321");

        let ssn = validate_tin(TinType::Ssn, "123-45-6789").unwrap();
        assert_eq!(ssn.digits(), "123456789");
        assert_eq!(ssn.last4(), "6789");

        for (kind, bad) in [
            (TinType::Ein, ""),
            (TinType::Ein, "12345678"),
            (TinType::Ein, "1234567890"),
            (TinType::Ein, "123-45-6789"), // SSN dashes for EIN
            (TinType::Ssn, "12-3456789"),  // EIN dash for SSN
            (TinType::Ein, "00-0000000"),
            (TinType::Ssn, "000-00-0000"),
            (TinType::Ein, "12-345678a"),
            (TinType::Ein, "12 3456789"),
        ] {
            let err = validate_tin(kind, bad).unwrap_err();
            let msg = err.to_string();
            if !bad.is_empty() {
                assert!(!msg.contains(bad), "error leaked input {bad:?}: {msg}");
            }
        }
    }

    #[test]
    fn secret_tin_redacts_debug_and_numeric_deserialization_errors() {
        let parsed: SecretTin = serde_json::from_str("\"12-3456789\"").unwrap();
        assert_eq!(format!("{parsed:?}"), "[REDACTED]");

        let err = serde_json::from_str::<SecretTin>("123456789").unwrap_err();
        assert!(
            !err.to_string().contains("123456789"),
            "serde error leaked numeric TIN: {err}"
        );
    }
}
