//! Pure NACHA ACH file generation, validation, Federal Reserve business-day
//! calculation, and derived batch status.
//!
//! No I/O and no clock: callers supply dates, times, and file ID modifiers.
//! Every generated record is strictly 94 printable ASCII bytes, padded with
//! `9`-fill lines to a multiple of 10 records (blocking factor 10).
//!
//! Validation rules:
//! - Routing numbers: exact 9 ASCII digits (never stripped) passing ABA Mod-10.
//! - Account numbers: exact 4–17 chars matching `^[A-Z0-9-]+$` (never stripped
//!   or silently altered, so lowercase is rejected rather than uppercased into
//!   the file; error messages never echo raw account numbers).
//! - Person-entered names (`beneficiary_name`, `company_name`, `bank_name`,
//!   `entry_description`): non-ASCII or control characters are rejected at entry.
//! - Auto-pulled invoice references (`invoice_ref`): non-ASCII/control characters
//!   are replaced with spaces, collapsed, uppercased, and truncated to field width
//!   so an invoice number with an em-dash or accent never blocks a payment batch.

use chrono::{Datelike, Duration, NaiveDate, NaiveTime, Weekday};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::Cents;

/// Fixed NACHA record width in bytes.
pub const RECORD_LEN: usize = 94;
/// Fixed NACHA blocking factor (records per block).
pub const BLOCKING_FACTOR: usize = 10;
/// Maximum bills/entries allowed in one exported batch.
pub const MAX_BATCH_ENTRIES: usize = 500;
/// Maximum single-entry dollar amount in cents (10 NACHA digits: $99,999,999.99).
pub const MAX_ENTRY_AMOUNT_CENTS: Cents = 9_999_999_999;
/// Maximum batch or file total in cents (12 NACHA digits: $9,999,999,999.99).
pub const MAX_TOTAL_AMOUNT_CENTS: Cents = 999_999_999_999;
/// Entry hash is truncated to its low 10 decimal digits.
pub const ENTRY_HASH_MODULUS: u128 = 10_000_000_000;
/// Default Batch Header Company Entry Description (10 uppercase ASCII chars).
pub const DEFAULT_ENTRY_DESCRIPTION: &str = "VENDOR PAY";

/// Ordered sequence of the 36 valid daily NACHA File ID Modifiers (`A`–`Z`, `0`–`9`).
const FILE_ID_MODIFIERS: [char; 36] = [
    'A', 'B', 'C', 'D', 'E', 'F', 'G', 'H', 'I', 'J', 'K', 'L', 'M', 'N', 'O', 'P', 'Q', 'R', 'S',
    'T', 'U', 'V', 'W', 'X', 'Y', 'Z', '0', '1', '2', '3', '4', '5', '6', '7', '8', '9',
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccountType {
    Checking,
    Savings,
}

impl AccountType {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Checking => "checking",
            Self::Savings => "savings",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "checking" => Some(Self::Checking),
            "savings" => Some(Self::Savings),
            _ => None,
        }
    }

    /// NACHA Transaction Code for a credit (deposit) to this account type.
    pub fn credit_tx_code(self) -> &'static str {
        match self {
            Self::Checking => "22",
            Self::Savings => "32",
        }
    }

    /// NACHA Transaction Code for a debit (offset) from this account type.
    pub fn debit_tx_code(self) -> &'static str {
        match self {
            Self::Checking => "27",
            Self::Savings => "37",
        }
    }

    /// Human-readable label used in masked destinations (e.g. `Checking ••4821`).
    pub fn label(self) -> &'static str {
        match self {
            Self::Checking => "Checking",
            Self::Savings => "Savings",
        }
    }
}

/// Supported NACHA Standard Entry Class codes for vendor bill payments.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum SecCode {
    Ccd,
    Ppd,
}

impl SecCode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ccd => "CCD",
            Self::Ppd => "PPD",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "CCD" => Some(Self::Ccd),
            "PPD" => Some(Self::Ppd),
            _ => None,
        }
    }
}

/// Line terminator used between 94-byte NACHA records.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LineEnding {
    CrLf,
    Lf,
}

impl LineEnding {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::CrLf => "crlf",
            Self::Lf => "lf",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "crlf" => Some(Self::CrLf),
            "lf" => Some(Self::Lf),
            _ => None,
        }
    }

    pub fn as_terminator(self) -> &'static str {
        match self {
            Self::CrLf => "\r\n",
            Self::Lf => "\n",
        }
    }
}

/// Derived NACHA batch status — never stored as a separate column.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BatchStatus {
    Exported,
    Paid,
    PartiallyReturned,
    AllReturned,
    Cancelled,
}

impl BatchStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Exported => "exported",
            Self::Paid => "paid",
            Self::PartiallyReturned => "partially_returned",
            Self::AllReturned => "all_returned",
            Self::Cancelled => "cancelled",
        }
    }

    /// Derives a batch's status purely from whether it was cancelled and the
    /// statuses of its payment rows (`exported`, `sent`, `returned`, `cancelled`).
    pub fn derive(cancelled: bool, payment_statuses: &[&str]) -> Self {
        if cancelled {
            return Self::Cancelled;
        }
        if payment_statuses.is_empty() || payment_statuses.contains(&"exported") {
            return Self::Exported;
        }
        let any_sent = payment_statuses.contains(&"sent");
        let any_returned = payment_statuses.contains(&"returned");
        match (any_sent, any_returned) {
            (true, false) => Self::Paid,
            (true, true) => Self::PartiallyReturned,
            (false, true) => Self::AllReturned,
            (false, false) => Self::Cancelled,
        }
    }
}

/// Validation and generation errors. Never includes raw bank account numbers.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum NachaError {
    #[error("routing number must be 9 digits passing the ABA check digit")]
    InvalidRoutingNumber,
    #[error(
        "account number must be 4 to 17 capital letters, digits, or hyphens with no spaces or other characters"
    )]
    InvalidAccountNumber,
    #[error("{field} must be 1 to {max_len} printable ASCII characters")]
    InvalidAsciiField { field: &'static str, max_len: usize },
    #[error("{field} must be a 10-character ASCII identifier or 9-digit number")]
    InvalidOriginId { field: &'static str },
    #[error("file ID modifier must be an uppercase letter A–Z or digit 0–9")]
    InvalidFileIdModifier,
    #[error("at most 36 NACHA batches can be exported on the same day")]
    TooManyBatchesToday,
    #[error("effective date {effective_date} cannot be in the past (today is {today})")]
    EffectiveDateInPast {
        effective_date: NaiveDate,
        today: NaiveDate,
    },
    #[error("effective date {effective_date} is not a Federal Reserve business day")]
    EffectiveDateNotBusinessDay { effective_date: NaiveDate },
    #[error("a NACHA batch needs at least one bill")]
    NoEntries,
    #[error("a NACHA batch can contain at most {max} bills (got {count})")]
    TooManyEntries { count: usize, max: usize },
    #[error("entry amount ({cents} cents) must be between 1 cent and $99,999,999.99")]
    InvalidAmount { cents: Cents },
    #[error("batch or file total exceeds NACHA 12-digit limit ($9,999,999,999.99)")]
    TotalAmountOverflow,
    #[error("balanced NACHA files require an offset routing number, account number, and type")]
    MissingOffsetAccount,
}

/// Validates a 9-digit ABA routing number strictly (never trims or strips).
///
/// Formula: `3*(d0+d3+d6) + 7*(d1+d4+d7) + (d2+d5+d8) ≡ 0 (mod 10)`.
/// Rejects `"000000000"`.
pub fn validate_routing(s: &str) -> Result<&str, NachaError> {
    let b = s.as_bytes();
    if b.len() != 9 || !b.iter().all(u8::is_ascii_digit) || b.iter().all(|&c| c == b'0') {
        return Err(NachaError::InvalidRoutingNumber);
    }
    let d = |i: usize| u32::from(b[i] - b'0');
    let sum = 3 * (d(0) + d(3) + d(6)) + 7 * (d(1) + d(4) + d(7)) + (d(2) + d(5) + d(8));
    if !sum.is_multiple_of(10) {
        return Err(NachaError::InvalidRoutingNumber);
    }
    Ok(s)
}

/// Validates a bank account number strictly (4–17 ASCII capital letters,
/// digits or `-`, at least one letter or digit). Rejects spaces, lowercase
/// and other characters outright: a NACHA file carries capitals only, and
/// what is stored must be exactly what the file says, so nothing is trimmed,
/// stripped or uppercased on the way.
pub fn validate_account(s: &str) -> Result<&str, NachaError> {
    let b = s.as_bytes();
    if !(4..=17).contains(&b.len())
        || !b
            .iter()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || *c == b'-')
        || !b.iter().any(u8::is_ascii_alphanumeric)
    {
        return Err(NachaError::InvalidAccountNumber);
    }
    Ok(s)
}

/// Last four characters of an ASCII account or identifier string.
pub fn last_four(s: &str) -> &str {
    let start = s.len().saturating_sub(4);
    &s[start..]
}

/// Masked display destination for a NACHA account (e.g. `Checking ••4821`).
pub fn mask_account(account: &str, account_type: AccountType) -> String {
    format!("{} ••{}", account_type.label(), last_four(account))
}

/// Validates a person-entered NACHA name/description field strictly: rejects
/// non-ASCII or control characters rather than silently altering them.
pub fn validate_ascii_name<'a>(
    s: &'a str,
    field: &'static str,
    max_len: usize,
) -> Result<&'a str, NachaError> {
    if !s.bytes().all(|b| (0x20..=0x7E).contains(&b)) {
        return Err(NachaError::InvalidAsciiField { field, max_len });
    }
    let trimmed = s.trim();
    if trimmed.is_empty() || trimmed.len() > max_len {
        return Err(NachaError::InvalidAsciiField { field, max_len });
    }
    Ok(trimmed)
}

/// Validates and formats a 10-character NACHA Immediate Origin (Record `1`).
///
/// Accepts:
/// - a 9-digit numeric identifier (formatted with a leading space, e.g. `" 021000021"`),
/// - a leading space followed by 9 non-whitespace printable ASCII characters, or
/// - an exact 10-character non-whitespace printable ASCII identifier (e.g. `"1234567890"`).
pub fn validate_immediate_origin(s: &str, field: &'static str) -> Result<String, NachaError> {
    if s.len() == 9 && s.bytes().all(|b| b.is_ascii_digit()) {
        return Ok(format!(" {s}"));
    }
    let b = s.as_bytes();
    if b.len() == 10 {
        let valid_body = |slice: &[u8]| slice.iter().all(|c| (0x21..=0x7E).contains(c));
        if (b[0] == b' ' && valid_body(&b[1..])) || valid_body(b) {
            return Ok(s.to_ascii_uppercase());
        }
    }
    Err(NachaError::InvalidOriginId { field })
}

/// Validates and formats a 10-character NACHA Company Identification (Records `5` and `8`).
///
/// Accepts:
/// - a 10-character printable ASCII identifier (e.g. `"1234567890"` or `" 123456789"`), or
/// - a 9-digit numeric identifier (formatted with a leading space, e.g. `" 123456789"`).
pub fn validate_company_id(s: &str, field: &'static str) -> Result<String, NachaError> {
    validate_immediate_origin(s, field)
}

/// Cleans an auto-pulled invoice reference for Record `6` Individual ID or
/// Record `7` addenda: replaces non-printable-ASCII characters with spaces,
/// collapses runs of whitespace, uppercases ASCII, and truncates to `max_len`.
pub fn clean_invoice_ref(s: &str, max_len: usize) -> String {
    let mut out = String::with_capacity(s.len().min(max_len));
    let mut prev_space = true;
    for ch in s.chars() {
        let mapped = if ch.is_ascii() && (0x20..=0x7E).contains(&(ch as u32)) {
            ch.to_ascii_uppercase()
        } else {
            ' '
        };
        if mapped == ' ' {
            if !prev_space && out.len() < max_len {
                out.push(' ');
                prev_space = true;
            }
        } else if out.len() < max_len {
            out.push(mapped);
            prev_space = false;
        }
    }
    while out.ends_with(' ') {
        out.pop();
    }
    out
}

/// Whether `c` is a valid NACHA File ID Modifier (`A`–`Z` or `0`–`9`).
pub fn is_valid_file_id_modifier(c: char) -> bool {
    c.is_ascii_uppercase() || c.is_ascii_digit()
}

/// Allocates the next File ID Modifier for the day (`A`–`Z`, then `0`–`9`,
/// maximum 36 per day). Returns `TooManyBatchesToday` if all 36 are used or
/// if `'9'` has already been reached.
pub fn next_file_id_modifier(used_today: &[char]) -> Result<char, NachaError> {
    if used_today.is_empty() {
        return Ok('A');
    }
    let mut max_index: Option<usize> = None;
    for &c in used_today {
        let idx = FILE_ID_MODIFIERS
            .iter()
            .position(|&m| m == c)
            .ok_or(NachaError::InvalidFileIdModifier)?;
        max_index = Some(max_index.map_or(idx, |m| m.max(idx)));
    }
    let next = max_index.unwrap() + 1;
    FILE_ID_MODIFIERS
        .get(next)
        .copied()
        .ok_or(NachaError::TooManyBatchesToday)
}

/// Standard filename for an exported NACHA batch.
pub fn batch_filename(creation_date: NaiveDate, modifier: char) -> String {
    format!(
        "payvy-ach-{}-{modifier}.ach",
        creation_date.format("%Y%m%d")
    )
}

// ── US Federal Reserve Bank business-day calendar ─────────────────────────────

/// Returns the `n`-th occurrence (1-indexed) of `weekday` in `(year, month)`.
fn nth_weekday(year: i32, month: u32, weekday: Weekday, n: u32) -> NaiveDate {
    let first = NaiveDate::from_ymd_opt(year, month, 1).expect("valid month start");
    let offset = (7 + weekday.num_days_from_monday() as i64
        - first.weekday().num_days_from_monday() as i64)
        % 7;
    first + Duration::days(offset + i64::from(n - 1) * 7)
}

/// Returns the last occurrence of `weekday` in `(year, month)`.
fn last_weekday(year: i32, month: u32, weekday: Weekday) -> NaiveDate {
    let next_month_first = if month == 12 {
        NaiveDate::from_ymd_opt(year + 1, 1, 1).expect("valid next year")
    } else {
        NaiveDate::from_ymd_opt(year, month + 1, 1).expect("valid next month")
    };
    let last = next_month_first - Duration::days(1);
    let offset = (7 + last.weekday().num_days_from_monday() as i64
        - weekday.num_days_from_monday() as i64)
        % 7;
    last - Duration::days(offset)
}

/// Observed Federal Reserve Bank closure date for a fixed-date holiday.
///
/// Per Federal Reserve Bank Services (`frbservices.org/about/holiday-schedules`):
/// - Holidays falling on Sunday are observed by closing the following Monday.
/// - Holidays falling on Saturday do **not** close Federal Reserve Banks on the
///   preceding Friday (FedACH and Fedwire remain open Friday).
fn fed_observed_fixed(year: i32, month: u32, day: u32) -> NaiveDate {
    let d = NaiveDate::from_ymd_opt(year, month, day).expect("valid fixed holiday date");
    if d.weekday() == Weekday::Sun {
        d + Duration::days(1)
    } else {
        d
    }
}

/// Whether `date` is one of the 11 US Federal Reserve Bank holidays (observed).
///
/// Matches the published Federal Reserve Bank Services holiday schedule:
/// New Year's Day (Jan 1), MLK Jr. Day (3rd Mon Jan), Washington's Birthday
/// (3rd Mon Feb), Memorial Day (last Mon May), Juneteenth (Jun 19),
/// Independence Day (Jul 4), Labor Day (1st Mon Sep), Columbus Day (2nd Mon Oct),
/// Veterans Day (Nov 11), Thanksgiving Day (4th Thu Nov), Christmas Day (Dec 25).
pub fn is_fed_holiday(date: NaiveDate) -> bool {
    let y = date.year();
    let holidays = [
        fed_observed_fixed(y, 1, 1),
        nth_weekday(y, 1, Weekday::Mon, 3),
        nth_weekday(y, 2, Weekday::Mon, 3),
        last_weekday(y, 5, Weekday::Mon),
        fed_observed_fixed(y, 6, 19),
        fed_observed_fixed(y, 7, 4),
        nth_weekday(y, 9, Weekday::Mon, 1),
        nth_weekday(y, 10, Weekday::Mon, 2),
        fed_observed_fixed(y, 11, 11),
        nth_weekday(y, 11, Weekday::Thu, 4),
        fed_observed_fixed(y, 12, 25),
    ];
    holidays.contains(&date)
}

/// Whether `date` is a Federal Reserve Bank business day (Mon–Fri and not a
/// Federal Reserve holiday).
pub fn is_fed_business_day(date: NaiveDate) -> bool {
    !matches!(date.weekday(), Weekday::Sat | Weekday::Sun) && !is_fed_holiday(date)
}

/// The next Federal Reserve Bank business day strictly after `from`.
pub fn next_fed_business_day(from: NaiveDate) -> NaiveDate {
    let mut d = from + Duration::days(1);
    while !is_fed_business_day(d) {
        d += Duration::days(1);
    }
    d
}

/// Rejects an effective date earlier than `today` (US Eastern date supplied by
/// the caller) or one the Federal Reserve Banks don't settle on (a weekend or
/// a holiday). Same-day ACH (`effective_date == today`) is permitted.
pub fn validate_effective_date(
    effective_date: NaiveDate,
    today: NaiveDate,
) -> Result<NaiveDate, NachaError> {
    if effective_date < today {
        return Err(NachaError::EffectiveDateInPast {
            effective_date,
            today,
        });
    }
    if !is_fed_business_day(effective_date) {
        return Err(NachaError::EffectiveDateNotBusinessDay { effective_date });
    }
    Ok(effective_date)
}

// ── File generation types ────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OffsetAccount {
    pub routing_number: String,
    pub account_number: String,
    pub account_type: AccountType,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Originator {
    pub bank_name: String,
    pub destination_routing: String,
    pub odfi_routing: String,
    pub immediate_origin: String,
    pub company_id: String,
    pub company_name: String,
    pub entry_description: String,
    pub line_ending: LineEnding,
    pub balanced: bool,
    pub offset: Option<OffsetAccount>,
    pub include_addenda: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub beneficiary_name: String,
    pub routing_number: String,
    pub account_number: String,
    pub account_type: AccountType,
    pub sec_code: SecCode,
    pub amount_cents: Cents,
    pub invoice_ref: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileRequest {
    pub originator: Originator,
    pub entries: Vec<Entry>,
    pub creation_date: NaiveDate,
    pub creation_time: NaiveTime,
    pub file_id_modifier: char,
    pub effective_date: NaiveDate,
    pub today: NaiveDate,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GeneratedFile {
    pub contents: String,
    pub batch_count: usize,
    pub entry_addenda_count: usize,
    pub block_count: usize,
    pub total_debit_cents: Cents,
    pub total_credit_cents: Cents,
    pub entry_hash: u64,
    pub filename: String,
}

/// Formats an uppercase ASCII field left-justified and space-padded to `width`.
fn left_pad_upper(s: &str, width: usize) -> String {
    debug_assert!(s.len() <= width, "field '{s}' exceeds width {width}");
    let upper = s.to_ascii_uppercase();
    format!("{upper:<width$}")
}

fn push_record(lines: &mut Vec<String>, rec: String) {
    debug_assert_eq!(rec.len(), RECORD_LEN, "record must be 94 bytes: {rec:?}");
    debug_assert!(
        rec.bytes().all(|b| (0x20..=0x7E).contains(&b)),
        "record must be printable ASCII: {rec:?}"
    );
    lines.push(rec);
}

fn routing_dfi8(routing: &str) -> u128 {
    routing[..8]
        .parse::<u128>()
        .expect("validated 9-digit routing number")
}

/// Generates a complete, spec-compliant 94-byte-per-record NACHA file.
///
/// Entries are grouped into separate batches by `SecCode` (`CCD` then `PPD`),
/// preserving the caller's entry order within each batch. Trace numbers ascend
/// sequentially across the entire file.
pub fn generate(req: &FileRequest) -> Result<GeneratedFile, NachaError> {
    if req.entries.is_empty() {
        return Err(NachaError::NoEntries);
    }
    if req.entries.len() > MAX_BATCH_ENTRIES {
        return Err(NachaError::TooManyEntries {
            count: req.entries.len(),
            max: MAX_BATCH_ENTRIES,
        });
    }
    if !is_valid_file_id_modifier(req.file_id_modifier) {
        return Err(NachaError::InvalidFileIdModifier);
    }
    validate_effective_date(req.effective_date, req.today)?;

    let orig = &req.originator;
    let bank_name = validate_ascii_name(&orig.bank_name, "bank_name", 23)?;
    let dest_routing = validate_routing(&orig.destination_routing)?;
    let odfi_routing = validate_routing(&orig.odfi_routing)?;
    let odfi_8 = &odfi_routing[..8];
    let imm_origin = validate_immediate_origin(&orig.immediate_origin, "immediate_origin")?;
    let company_id = validate_company_id(&orig.company_id, "company_id")?;
    let company_name = validate_ascii_name(&orig.company_name, "company_name", 16)?;
    let entry_description = validate_ascii_name(&orig.entry_description, "entry_description", 10)?;

    let offset = if orig.balanced {
        let off = orig
            .offset
            .as_ref()
            .ok_or(NachaError::MissingOffsetAccount)?;
        validate_routing(&off.routing_number)?;
        validate_account(&off.account_number)?;
        Some(off)
    } else {
        None
    };

    // Validate every entry up front before formatting anything.
    for entry in &req.entries {
        validate_ascii_name(&entry.beneficiary_name, "beneficiary_name", 22)?;
        validate_routing(&entry.routing_number)?;
        validate_account(&entry.account_number)?;
        if entry.amount_cents <= 0 || entry.amount_cents > MAX_ENTRY_AMOUNT_CENTS {
            return Err(NachaError::InvalidAmount {
                cents: entry.amount_cents,
            });
        }
    }

    let creation_yymmdd = req.creation_date.format("%y%m%d").to_string();
    let creation_hhmm = req.creation_time.format("%H%M").to_string();
    let effective_yymmdd = req.effective_date.format("%y%m%d").to_string();

    let mut lines: Vec<String> = Vec::new();

    // Record 1: File Header
    push_record(
        &mut lines,
        format!(
            "101 {dest_routing}{imm_origin}{creation_yymmdd}{creation_hhmm}{}094101{}{}{}",
            req.file_id_modifier,
            left_pad_upper(bank_name, 23),
            left_pad_upper(company_name, 23),
            " ".repeat(8),
        ),
    );

    let service_class = if orig.balanced { "200" } else { "220" };
    let mut batch_number: u32 = 0;
    let mut trace_seq: u32 = 0;
    let mut file_entry_addenda_count: usize = 0;
    let mut file_entry_hash: u128 = 0;
    let mut file_debit_cents: Cents = 0;
    let mut file_credit_cents: Cents = 0;

    for sec in [SecCode::Ccd, SecCode::Ppd] {
        let group: Vec<&Entry> = req.entries.iter().filter(|e| e.sec_code == sec).collect();
        if group.is_empty() {
            continue;
        }
        batch_number += 1;

        // Record 5: Batch Header
        push_record(
            &mut lines,
            format!(
                "5{service_class}{}{}{company_id}{}{}{creation_yymmdd}{effective_yymmdd}   1{odfi_8}{batch_number:07}",
                left_pad_upper(company_name, 16),
                " ".repeat(20),
                sec.as_str(),
                left_pad_upper(entry_description, 10),
            ),
        );

        let mut batch_entry_addenda_count: usize = 0;
        let mut batch_entry_hash: u128 = 0;
        let mut batch_debit_cents: Cents = 0;
        let mut batch_credit_cents: Cents = 0;

        for entry in group {
            trace_seq += 1;
            let individual_id = clean_invoice_ref(&entry.invoice_ref, 15);
            // An addenda record with nothing in it is refused by some banks:
            // an entry with no usable reference carries none.
            let ref_text = clean_invoice_ref(&entry.invoice_ref, 76);
            let has_addenda = orig.include_addenda && !ref_text.is_empty();
            let addenda_flag = if has_addenda { '1' } else { '0' };
            let r_dfi8 = &entry.routing_number[..8];
            let r_check = &entry.routing_number[8..9];
            let beneficiary = entry.beneficiary_name.trim();

            // Record 6: Credit Entry Detail
            push_record(
                &mut lines,
                format!(
                    "6{}{r_dfi8}{r_check}{}{:010}{}{}  {addenda_flag}{odfi_8}{trace_seq:07}",
                    entry.account_type.credit_tx_code(),
                    left_pad_upper(&entry.account_number, 17),
                    entry.amount_cents,
                    left_pad_upper(&individual_id, 15),
                    left_pad_upper(beneficiary, 22),
                ),
            );
            batch_entry_addenda_count += 1;
            batch_entry_hash =
                (batch_entry_hash + routing_dfi8(&entry.routing_number)) % ENTRY_HASH_MODULUS;
            batch_credit_cents = batch_credit_cents
                .checked_add(entry.amount_cents)
                .filter(|&t| t <= MAX_TOTAL_AMOUNT_CENTS)
                .ok_or(NachaError::TotalAmountOverflow)?;

            if has_addenda {
                let payment_info = format!("INV {ref_text}");
                // Record 7: Addenda (Type 05)
                push_record(
                    &mut lines,
                    format!("705{}0001{trace_seq:07}", left_pad_upper(&payment_info, 80),),
                );
                batch_entry_addenda_count += 1;
            }
        }

        // Balanced mode: append offsetting debit entry for the batch total.
        if let Some(off) = offset {
            if batch_credit_cents > MAX_ENTRY_AMOUNT_CENTS {
                return Err(NachaError::InvalidAmount {
                    cents: batch_credit_cents,
                });
            }
            trace_seq += 1;
            let o_dfi8 = &off.routing_number[..8];
            let o_check = &off.routing_number[8..9];
            push_record(
                &mut lines,
                format!(
                    "6{}{o_dfi8}{o_check}{}{:010}{}{}  0{odfi_8}{trace_seq:07}",
                    off.account_type.debit_tx_code(),
                    left_pad_upper(&off.account_number, 17),
                    batch_credit_cents,
                    left_pad_upper("OFFSET", 15),
                    left_pad_upper(company_name, 22),
                ),
            );
            batch_entry_addenda_count += 1;
            batch_entry_hash =
                (batch_entry_hash + routing_dfi8(&off.routing_number)) % ENTRY_HASH_MODULUS;
            batch_debit_cents = batch_credit_cents;
        }

        // Record 8: Batch Control
        push_record(
            &mut lines,
            format!(
                "8{service_class}{batch_entry_addenda_count:06}{batch_entry_hash:010}{batch_debit_cents:012}{batch_credit_cents:012}{company_id}{}{}{odfi_8}{batch_number:07}",
                " ".repeat(19),
                " ".repeat(6),
            ),
        );

        file_entry_addenda_count += batch_entry_addenda_count;
        file_entry_hash = (file_entry_hash + batch_entry_hash) % ENTRY_HASH_MODULUS;
        file_debit_cents = file_debit_cents
            .checked_add(batch_debit_cents)
            .filter(|&t| t <= MAX_TOTAL_AMOUNT_CENTS)
            .ok_or(NachaError::TotalAmountOverflow)?;
        file_credit_cents = file_credit_cents
            .checked_add(batch_credit_cents)
            .filter(|&t| t <= MAX_TOTAL_AMOUNT_CENTS)
            .ok_or(NachaError::TotalAmountOverflow)?;
    }

    // Record 9: File Control (counts itself in total_records for block count)
    let total_records_before_pad = lines.len() + 1;
    let block_count = total_records_before_pad.div_ceil(BLOCKING_FACTOR);
    let pad_lines = block_count * BLOCKING_FACTOR - total_records_before_pad;

    push_record(
        &mut lines,
        format!(
            "9{batch_number:06}{block_count:06}{file_entry_addenda_count:08}{file_entry_hash:010}{file_debit_cents:012}{file_credit_cents:012}{}",
            " ".repeat(39),
        ),
    );

    let filler = "9".repeat(RECORD_LEN);
    for _ in 0..pad_lines {
        push_record(&mut lines, filler.clone());
    }

    let term = orig.line_ending.as_terminator();
    let mut contents = String::with_capacity(lines.len() * (RECORD_LEN + term.len()));
    for line in &lines {
        contents.push_str(line);
        contents.push_str(term);
    }

    Ok(GeneratedFile {
        contents,
        batch_count: batch_number as usize,
        entry_addenda_count: file_entry_addenda_count,
        block_count,
        total_debit_cents: file_debit_cents,
        total_credit_cents: file_credit_cents,
        entry_hash: file_entry_hash as u64,
        filename: batch_filename(req.creation_date, req.file_id_modifier),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_originator() -> Originator {
        Originator {
            bank_name: "First Commercial Bank".into(),
            destination_routing: "021000021".into(),
            odfi_routing: "021000021".into(),
            immediate_origin: "1234567890".into(),
            company_id: "1234567890".into(),
            company_name: "Acme Corp".into(),
            entry_description: DEFAULT_ENTRY_DESCRIPTION.into(),
            line_ending: LineEnding::CrLf,
            balanced: false,
            offset: None,
            include_addenda: false,
        }
    }

    fn sample_entry(name: &str, routing: &str, account: &str, cents: Cents, sec: SecCode) -> Entry {
        Entry {
            beneficiary_name: name.into(),
            routing_number: routing.into(),
            account_number: account.into(),
            account_type: AccountType::Checking,
            sec_code: sec,
            amount_cents: cents,
            invoice_ref: "INV-1001".into(),
        }
    }

    fn d(y: i32, m: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, day).unwrap()
    }

    fn t(h: u32, m: u32) -> NaiveTime {
        NaiveTime::from_hms_opt(h, m, 0).unwrap()
    }

    #[test]
    fn routing_validation_enforces_exact_9_digits_and_mod10() {
        for ok in [
            "021000021",
            "121000248",
            "091000019",
            "011000015",
            "071000013",
        ] {
            assert_eq!(validate_routing(ok), Ok(ok));
        }
        // Check digit off by 1, wrong length, spaces, hyphens, letters, all zeros.
        for bad in [
            "021000022",
            " 021000021",
            "021000021 ",
            "021-000-021",
            "02100002",
            "0210000210",
            "02100002A",
            "000000000",
            "",
        ] {
            assert_eq!(
                validate_routing(bad),
                Err(NachaError::InvalidRoutingNumber),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn lowercase_accounts_weekend_dates_and_empty_addenda() {
        // Lowercase is refused, never uppercased into the file.
        assert_eq!(
            validate_account("abc-12345"),
            Err(NachaError::InvalidAccountNumber)
        );
        // 2026-12-05 is a Saturday, 2026-12-25 Christmas, 2026-12-07 a Monday.
        assert_eq!(
            validate_effective_date(d(2026, 12, 5), d(2026, 12, 4)),
            Err(NachaError::EffectiveDateNotBusinessDay {
                effective_date: d(2026, 12, 5)
            })
        );
        assert!(validate_effective_date(d(2026, 12, 25), d(2026, 12, 4)).is_err());
        assert_eq!(
            validate_effective_date(d(2026, 12, 7), d(2026, 12, 4)),
            Ok(d(2026, 12, 7))
        );
        // With addenda on, an entry whose reference cleans to nothing carries
        // no addenda record and says so in its indicator.
        let mut originator = sample_originator();
        originator.include_addenda = true;
        let mut blank = sample_entry("Vendor B", "121000248", "5678", 2_000, SecCode::Ccd);
        blank.invoice_ref = "\u{2014}".into();
        let file = generate(&FileRequest {
            originator,
            entries: vec![
                sample_entry("Vendor A", "021000021", "1234", 1_000, SecCode::Ccd),
                blank,
            ],
            creation_date: d(2026, 12, 4),
            creation_time: t(9, 30),
            file_id_modifier: 'A',
            effective_date: d(2026, 12, 7),
            today: d(2026, 12, 4),
        })
        .unwrap();
        let lines: Vec<&str> = file.contents.lines().collect();
        let entries: Vec<&&str> = lines.iter().filter(|l| l.starts_with('6')).collect();
        assert_eq!(entries[0].as_bytes()[78], b'1');
        assert_eq!(entries[1].as_bytes()[78], b'0');
        assert_eq!(lines.iter().filter(|l| l.starts_with('7')).count(), 1);
        assert_eq!(file.entry_addenda_count, 3);
    }

    #[test]
    fn account_validation_rejects_spaces_and_invalid_chars_never_strips() {
        for ok in ["1234", "000123456789", "ABC-12345", "12345678901234567"] {
            assert_eq!(validate_account(ok), Ok(ok));
        }
        for bad in [
            "123",
            "123456789012345678",
            " 12345678",
            "12345678 ",
            "1234 5678",
            "1234_5678",
            "1234.5678",
            "----",
            "1234é",
            "",
        ] {
            let err = validate_account(bad).unwrap_err();
            assert_eq!(err, NachaError::InvalidAccountNumber, "{bad:?}");
            // Error message must never echo the account number.
            assert!(!err.to_string().contains("1234"));
        }
    }

    #[test]
    fn names_reject_non_ascii_while_invoice_refs_clean_safely() {
        assert_eq!(
            validate_ascii_name("King Env LLC", "beneficiary_name", 22),
            Ok("King Env LLC")
        );
        assert!(validate_ascii_name("Café Supply", "beneficiary_name", 22).is_err());
        assert!(validate_ascii_name("Line\nBreak", "beneficiary_name", 22).is_err());
        assert!(validate_ascii_name("   ", "beneficiary_name", 22).is_err());
        assert!(validate_ascii_name("A".repeat(23).as_str(), "beneficiary_name", 22).is_err());

        // Invoice references replace non-ASCII / control characters with spaces,
        // collapse whitespace, uppercase, and truncate to width.
        assert_eq!(
            clean_invoice_ref("inv—2026 / café #42", 15),
            "INV 2026 / CAF"
        );
        assert_eq!(clean_invoice_ref("  inv\t100\n200  ", 15), "INV 100 200");
        assert_eq!(clean_invoice_ref("———", 15), "");
    }

    #[test]
    fn file_id_modifier_allocates_36_per_day_then_refuses_37th() {
        let mut used = Vec::new();
        for expected in ('A'..='Z').chain('0'..='9') {
            let got = next_file_id_modifier(&used).unwrap();
            assert_eq!(got, expected);
            used.push(got);
        }
        assert_eq!(used.len(), 36);
        assert_eq!(
            next_file_id_modifier(&used),
            Err(NachaError::TooManyBatchesToday)
        );
    }

    #[test]
    fn fed_holidays_match_published_2026_to_2028_frb_schedules() {
        // 2026: July 4 is Saturday -> Friday July 3 is OPEN for Federal Reserve Banks.
        assert!(is_fed_holiday(d(2026, 1, 1))); // Thu New Year's
        assert!(is_fed_holiday(d(2026, 1, 19))); // MLK
        assert!(is_fed_holiday(d(2026, 2, 16))); // Presidents' Day
        assert!(is_fed_holiday(d(2026, 5, 25))); // Memorial Day
        assert!(is_fed_holiday(d(2026, 6, 19))); // Fri Juneteenth
        assert!(!is_fed_holiday(d(2026, 7, 3))); // Fri before Sat Jul 4: FedACH open!
        assert!(is_fed_business_day(d(2026, 7, 3)));
        assert!(is_fed_holiday(d(2026, 9, 7))); // Labor Day
        assert!(is_fed_holiday(d(2026, 10, 12))); // Columbus Day
        assert!(is_fed_holiday(d(2026, 11, 11))); // Wed Veterans Day
        assert!(is_fed_holiday(d(2026, 11, 26))); // Thanksgiving
        assert!(is_fed_holiday(d(2026, 12, 25))); // Fri Christmas

        // 2027: July 4 is Sunday -> Monday July 5 is CLOSED; Dec 25 is Sat -> Dec 24 OPEN.
        assert!(is_fed_holiday(d(2027, 1, 1))); // Fri New Year's
        assert!(is_fed_holiday(d(2027, 1, 18))); // MLK
        assert!(is_fed_holiday(d(2027, 2, 15))); // Presidents' Day
        assert!(is_fed_holiday(d(2027, 5, 31))); // Memorial Day
        assert!(!is_fed_holiday(d(2027, 6, 18))); // Fri before Sat Juneteenth: open
        assert!(is_fed_holiday(d(2027, 7, 5))); // Mon observed Independence Day
        assert!(!is_fed_business_day(d(2027, 7, 5)));
        assert!(is_fed_holiday(d(2027, 9, 6))); // Labor Day
        assert!(is_fed_holiday(d(2027, 10, 11))); // Columbus Day
        assert!(is_fed_holiday(d(2027, 11, 11))); // Thu Veterans Day
        assert!(is_fed_holiday(d(2027, 11, 25))); // Thanksgiving
        assert!(!is_fed_holiday(d(2027, 12, 24))); // Fri before Sat Christmas: open
        assert!(!is_fed_holiday(d(2027, 12, 31))); // Fri before Sat Jan 1 2028: open

        // 2028: Jan 1 Sat (Dec 31 2027 open), Nov 11 Sat (Nov 10 open), Dec 25 Mon.
        assert!(is_fed_holiday(d(2028, 1, 17)));
        assert!(is_fed_holiday(d(2028, 2, 21)));
        assert!(is_fed_holiday(d(2028, 5, 29)));
        assert!(is_fed_holiday(d(2028, 6, 19)));
        assert!(is_fed_holiday(d(2028, 7, 4)));
        assert!(is_fed_holiday(d(2028, 9, 4)));
        assert!(is_fed_holiday(d(2028, 10, 9)));
        assert!(!is_fed_holiday(d(2028, 11, 10)));
        assert!(is_fed_holiday(d(2028, 11, 23)));
        assert!(is_fed_holiday(d(2028, 12, 25)));

        // Next business day skips weekends and Monday holidays.
        // Friday 2027-07-02 -> skips Sat 7/3, Sun 7/4, Mon 7/5 (observed Jul 4) -> Tue 2027-07-06.
        assert_eq!(next_fed_business_day(d(2027, 7, 2)), d(2027, 7, 6));
        // Wednesday 2026-11-25 -> skips Thu 11/26 Thanksgiving -> Fri 11/27.
        assert_eq!(next_fed_business_day(d(2026, 11, 25)), d(2026, 11, 27));
        // Sunday New Year's rollover: Fri 2022-12-30 -> skips Sat 12/31, Sun 1/1, Mon 1/2 -> Tue 2023-01-03.
        assert!(is_fed_holiday(d(2023, 1, 2)));
        assert_eq!(next_fed_business_day(d(2022, 12, 30)), d(2023, 1, 3));
    }

    #[test]
    fn origin_id_validation_rejects_internal_or_trailing_spaces() {
        assert_eq!(
            validate_immediate_origin("021000021", "immediate_origin"),
            Ok(" 021000021".into())
        );
        assert_eq!(
            validate_immediate_origin(" 021000021", "immediate_origin"),
            Ok(" 021000021".into())
        );
        assert_eq!(
            validate_immediate_origin("1234567890", "immediate_origin"),
            Ok("1234567890".into())
        );
        for bad in [
            "1234 56789",
            "123456789 ",
            "  12345678",
            "12345678",
            "12345678901",
            "123456789é",
        ] {
            assert!(
                validate_immediate_origin(bad, "immediate_origin").is_err(),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn effective_date_rejects_past_but_allows_same_day() {
        let today = d(2026, 12, 4);
        assert!(validate_effective_date(d(2026, 12, 3), today).is_err());
        assert_eq!(validate_effective_date(today, today), Ok(today));
        assert_eq!(
            validate_effective_date(d(2026, 12, 7), today),
            Ok(d(2026, 12, 7))
        );
    }

    #[test]
    fn derived_batch_status_covers_all_five_states() {
        assert_eq!(
            BatchStatus::derive(true, &["cancelled"]),
            BatchStatus::Cancelled
        );
        assert_eq!(
            BatchStatus::derive(true, &["exported"]),
            BatchStatus::Cancelled
        );
        assert_eq!(
            BatchStatus::derive(false, &["exported", "exported"]),
            BatchStatus::Exported
        );
        assert_eq!(
            BatchStatus::derive(false, &["exported", "returned"]),
            BatchStatus::Exported
        );
        assert_eq!(
            BatchStatus::derive(false, &["sent", "sent"]),
            BatchStatus::Paid
        );
        assert_eq!(
            BatchStatus::derive(false, &["sent", "returned"]),
            BatchStatus::PartiallyReturned
        );
        assert_eq!(
            BatchStatus::derive(false, &["returned", "returned"]),
            BatchStatus::AllReturned
        );
    }

    #[test]
    fn generates_94_byte_records_with_crlf_lf_and_10_line_blocking() {
        let req = FileRequest {
            originator: sample_originator(),
            entries: vec![sample_entry(
                "King Environmental",
                "121000248",
                "000123456789",
                45900,
                SecCode::Ccd,
            )],
            creation_date: d(2026, 12, 4),
            creation_time: t(9, 30),
            file_id_modifier: 'A',
            effective_date: d(2026, 12, 7),
            today: d(2026, 12, 4),
        };
        let out = generate(&req).unwrap();
        assert_eq!(out.batch_count, 1);
        assert_eq!(out.entry_addenda_count, 1);
        assert_eq!(out.block_count, 1);
        assert_eq!(out.total_debit_cents, 0);
        assert_eq!(out.total_credit_cents, 45900);
        assert_eq!(out.entry_hash, 12_100_024);
        assert_eq!(out.filename, "payvy-ach-20261204-A.ach");

        let lines: Vec<&str> = out.contents.split("\r\n").collect();
        assert_eq!(lines.last(), Some(&""));
        let records = &lines[..lines.len() - 1];
        assert_eq!(records.len(), 10);
        for rec in records {
            assert_eq!(rec.len(), RECORD_LEN);
        }
        assert!(records[0].starts_with("101 02100002112345678902612040930A094101"));
        assert!(records[1].starts_with("5220ACME CORP       "));
        assert!(records[2].starts_with("622121000248000123456789     0000045900"));
        assert!(records[3].starts_with("82200000010012100024000000000000000000045900"));
        assert!(records[4].starts_with("9000001000001000000010012100024000000000000000000045900"));
        for pad in &records[5..10] {
            assert_eq!(*pad, "9".repeat(94));
        }

        // LF mode produces identical records with `\n`.
        let mut lf_req = req;
        lf_req.originator.line_ending = LineEnding::Lf;
        let lf = generate(&lf_req).unwrap();
        assert!(!lf.contents.contains('\r'));
        assert_eq!(lf.contents.lines().count(), 10);
    }

    #[test]
    fn exact_multiple_of_10_records_needs_zero_padding_lines() {
        // 1 File Header + 1 Batch Header + 6 Entries + 1 Batch Control + 1 File Control = 10 records.
        let req = FileRequest {
            originator: sample_originator(),
            entries: (0..6)
                .map(|i| {
                    sample_entry(
                        &format!("Vendor {i}"),
                        "121000248",
                        "000123456789",
                        1000,
                        SecCode::Ccd,
                    )
                })
                .collect(),
            creation_date: d(2026, 12, 4),
            creation_time: t(9, 30),
            file_id_modifier: 'A',
            effective_date: d(2026, 12, 7),
            today: d(2026, 12, 4),
        };
        let out = generate(&req).unwrap();
        assert_eq!(out.block_count, 1);
        let records: Vec<&str> = out.contents.lines().collect();
        assert_eq!(records.len(), 10);
        assert!(records[9].starts_with('9'));
        assert_ne!(records[9], "9".repeat(94));
    }

    #[test]
    fn entry_hash_wraps_cleanly_at_10_digits() {
        // 200 entries with DFI8 = 80_000_000 -> sum = 16_000_000_000 -> mod 10^10 = 6_000_000_000.
        // Valid ABA routing starting with 80000000:
        // 3*(8+0+0) + 7*(0+0+0) + (0+0+d8) = 24 + d8 => d8 = 6 -> "800000006".
        assert_eq!(validate_routing("800000006"), Ok("800000006"));
        let req = FileRequest {
            originator: sample_originator(),
            entries: (0..200)
                .map(|i| sample_entry(&format!("V{i}"), "800000006", "12345678", 100, SecCode::Ccd))
                .collect(),
            creation_date: d(2026, 12, 4),
            creation_time: t(10, 0),
            file_id_modifier: 'B',
            effective_date: d(2026, 12, 7),
            today: d(2026, 12, 4),
        };
        let out = generate(&req).unwrap();
        assert_eq!(out.entry_hash, 6_000_000_000);
        let control = out.contents.lines().find(|l| l.starts_with('9')).unwrap();
        assert_eq!(&control[21..31], "6000000000");
    }

    #[test]
    fn enforces_limits_and_amount_bounds() {
        let mut req = FileRequest {
            originator: sample_originator(),
            entries: vec![],
            creation_date: d(2026, 12, 4),
            creation_time: t(9, 0),
            file_id_modifier: 'A',
            effective_date: d(2026, 12, 7),
            today: d(2026, 12, 4),
        };
        assert_eq!(generate(&req), Err(NachaError::NoEntries));

        req.entries = (0..=MAX_BATCH_ENTRIES)
            .map(|_| sample_entry("Vendor", "121000248", "123456", 100, SecCode::Ccd))
            .collect();
        assert_eq!(
            generate(&req),
            Err(NachaError::TooManyEntries {
                count: MAX_BATCH_ENTRIES + 1,
                max: MAX_BATCH_ENTRIES
            })
        );

        req.entries = vec![sample_entry(
            "Vendor",
            "121000248",
            "123456",
            MAX_ENTRY_AMOUNT_CENTS + 1,
            SecCode::Ccd,
        )];
        assert_eq!(
            generate(&req),
            Err(NachaError::InvalidAmount {
                cents: MAX_ENTRY_AMOUNT_CENTS + 1
            })
        );

        req.entries = vec![sample_entry(
            "Vendor",
            "121000248",
            "123456",
            0,
            SecCode::Ccd,
        )];
        assert_eq!(generate(&req), Err(NachaError::InvalidAmount { cents: 0 }));

        req.entries = vec![sample_entry(
            "Vendor",
            "121000248",
            "123456",
            100,
            SecCode::Ccd,
        )];
        req.originator.balanced = true;
        assert_eq!(generate(&req), Err(NachaError::MissingOffsetAccount));
    }
}
