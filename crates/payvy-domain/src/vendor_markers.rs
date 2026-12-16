//! Pure rules for vendor markers: normalizing quotes into keys, validating
//! that a marker is specific enough to identify one vendor (never short,
//! numeric/date/amount-only, generic invoice boilerplate, or the company's own
//! name), and matching a marker key as a whole phrase in normalized page text.

use crate::extraction::name_key;
use crate::invoice_evidence::{self, SourcePage};

/// Maximum length of a marker quote (in characters).
pub const MAX_QUOTE_CHARS: usize = 200;

/// Minimum number of non-space characters in a marker key.
pub const MIN_KEY_NON_SPACE_CHARS: usize = 4;

/// A live vendor marker remembered by a person for matching.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Marker<Id> {
    pub vendor_id: Id,
    pub quote: String,
    pub key: String,
}

/// Normalizes a quote into its marker key using `invoice_evidence`
/// normalization (whitespace collapsed to single spaces, lowercased).
pub fn marker_key(quote: &str) -> String {
    invoice_evidence::normalized(quote)
}

/// Joins each page's normalized text with `"\n"` so whole-phrase matching
/// stays within a single page and never bridges across page breaks.
pub fn normalized_page_text(pages: &[SourcePage]) -> String {
    pages
        .iter()
        .filter_map(|p| p.text.as_deref())
        .map(invoice_evidence::normalized)
        .filter(|t| !t.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

/// True when `key` appears as a whole phrase inside `normalized_text`.
/// Both sides are assumed normalized (whitespace collapsed, lowercased).
/// Alphanumeric edges of `key` cannot touch an adjacent alphanumeric character
/// in `normalized_text`.
pub fn contains_whole_phrase(normalized_text: &str, key: &str) -> bool {
    if key.is_empty() || normalized_text.is_empty() {
        return false;
    }
    let starts_alnum = key.chars().next().is_some_and(char::is_alphanumeric);
    let ends_alnum = key.chars().next_back().is_some_and(char::is_alphanumeric);
    normalized_text.match_indices(key).any(|(i, _)| {
        let before = normalized_text[..i].chars().next_back();
        let after = normalized_text[i + key.len()..].chars().next();
        let left_ok = !starts_alnum || !before.is_some_and(char::is_alphanumeric);
        let right_ok = !ends_alnum || !after.is_some_and(char::is_alphanumeric);
        left_ok && right_ok
    })
}

const MONTHS: &[&str] = &[
    "jan",
    "january",
    "feb",
    "february",
    "mar",
    "march",
    "apr",
    "april",
    "may",
    "jun",
    "june",
    "jul",
    "july",
    "aug",
    "august",
    "sep",
    "sept",
    "september",
    "oct",
    "october",
    "nov",
    "november",
    "dec",
    "december",
];

const CURRENCY_OR_AMOUNT_WORDS: &[&str] = &[
    "usd", "eur", "gbp", "cad", "aud", "jpy", "chf", "mxn", "nzd", "sgd", "hkd", "sek", "nok",
    "dkk", "pln", "czk", "inr", "brl", "krw", "cny", "zar", "cr", "dr", "dollars", "cents",
];

const GENERIC_PHRASES: &[&str] = &[
    "invoice",
    "invoices",
    "invoice number",
    "invoice no",
    "invoice num",
    "invoice date",
    "invoice total",
    "invoice amount",
    "invoice summary",
    "invoice details",
    "tax invoice",
    "bill",
    "bill to",
    "billed to",
    "billing",
    "billing address",
    "billing date",
    "billing period",
    "ship to",
    "sold to",
    "remit to",
    "remittance",
    "pay to",
    "payable to",
    "make checks payable to",
    "send payment to",
    "total",
    "subtotal",
    "sub total",
    "grand total",
    "total due",
    "total amount",
    "total amount due",
    "amount",
    "amount due",
    "amount enclosed",
    "balance",
    "balance due",
    "previous balance",
    "current balance",
    "new balance",
    "current charges",
    "total charges",
    "net amount",
    "net total",
    "tax",
    "sales tax",
    "tax total",
    "tax rate",
    "vat",
    "gst",
    "discount",
    "credit",
    "credit memo",
    "credits",
    "payment",
    "payments",
    "payments received",
    "payment terms",
    "payment due",
    "payment stub",
    "due date",
    "date",
    "dates",
    "service date",
    "service dates",
    "service period",
    "service address",
    "service location",
    "date of service",
    "terms",
    "due on receipt",
    "due upon receipt",
    "page",
    "continued",
    "continued on next page",
    "description",
    "quantity",
    "qty",
    "unit",
    "units",
    "unit price",
    "rate",
    "price",
    "item",
    "item code",
    "line total",
    "extended",
    "notes",
    "memo",
    "comments",
    "reference",
    "ref",
    "account",
    "account number",
    "account no",
    "customer",
    "customer id",
    "customer number",
    "customer name",
    "po",
    "po number",
    "p o",
    "p o number",
    "purchase order",
    "purchase order number",
    "order number",
    "order date",
    "job",
    "job number",
    "project",
    "statement",
    "account statement",
    "receipt",
    "quote",
    "estimate",
    "summary",
    "thank you",
    "thank you for your business",
    "please pay",
    "please remit",
    "copy",
    "original",
    "duplicate",
    "paid",
    "unpaid",
    "past due",
    "overdue",
    "void",
    "confidential",
    "phone",
    "fax",
    "email",
    "website",
    "address",
    "attn",
];

fn words_alnum(s: &str) -> Vec<String> {
    s.split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_lowercase)
        .collect()
}

fn is_ordinal_day(w: &str) -> bool {
    let Some(num) = w
        .strip_suffix("st")
        .or_else(|| w.strip_suffix("nd"))
        .or_else(|| w.strip_suffix("rd"))
        .or_else(|| w.strip_suffix("th"))
    else {
        return false;
    };
    num.parse::<u32>().is_ok_and(|d| (1..=31).contains(&d))
}

fn is_date_phrase(words: &[String]) -> bool {
    let mut saw_month = false;
    for w in words {
        if MONTHS.contains(&w.as_str()) {
            saw_month = true;
        } else if w == "of" || w.chars().all(|c| c.is_ascii_digit()) || is_ordinal_day(w) {
            continue;
        } else {
            return false;
        }
    }
    saw_month
}

fn is_amount_phrase(words: &[String]) -> bool {
    let mut saw_digit = false;
    for w in words {
        if w.chars().all(|c| c.is_ascii_digit()) {
            saw_digit = true;
        } else if CURRENCY_OR_AMOUNT_WORDS.contains(&w.as_str()) {
            continue;
        } else {
            return false;
        }
    }
    saw_digit
}

fn is_generic_phrase(words: &[String]) -> bool {
    if words.is_empty() {
        return true;
    }
    let joined = words.join(" ");
    if GENERIC_PHRASES.contains(&joined.as_str()) {
        return true;
    }
    // "page 1", "page 1 of 2"
    if words[0] == "page"
        && ((words.len() == 2 && words[1].chars().all(|c| c.is_ascii_digit()))
            || (words.len() == 4
                && words[1].chars().all(|c| c.is_ascii_digit())
                && words[2] == "of"
                && words[3].chars().all(|c| c.is_ascii_digit())))
    {
        return true;
    }
    // "net 30", "net 30 days"
    if words[0] == "net"
        && ((words.len() == 2 && words[1].chars().all(|c| c.is_ascii_digit()))
            || (words.len() == 3
                && words[1].chars().all(|c| c.is_ascii_digit())
                && (words[2] == "day" || words[2] == "days")))
    {
        return true;
    }
    false
}

fn matches_company_name(quote: &str, key: &str, company_name: &str) -> bool {
    let org_key = marker_key(company_name);
    if org_key.is_empty() {
        return false;
    }
    if key == org_key {
        return true;
    }
    let org_name_key = name_key(company_name);
    if org_name_key.is_empty() {
        return false;
    }
    if name_key(quote) == org_name_key {
        return true;
    }
    // Also catch "Bill to: <company>", "Ship to: <company>", "Sold to: <company>".
    for prefix in ["bill to", "billed to", "ship to", "sold to"] {
        if let Some(rest) = key.strip_prefix(prefix) {
            let trimmed = rest.trim_start_matches(|c: char| !c.is_alphanumeric());
            if !trimmed.is_empty() && name_key(trimmed) == org_name_key {
                return true;
            }
        }
    }
    false
}

/// Validates a marker quote against the company's own name and returns the
/// normalized key when acceptable.
pub fn validate_marker(quote: &str, company_name: &str) -> Result<String, String> {
    let trimmed = quote.trim();
    if trimmed.is_empty() {
        return Err("marker quote can't be empty".into());
    }
    if trimmed.chars().count() > MAX_QUOTE_CHARS {
        return Err(format!(
            "marker quote is at most {MAX_QUOTE_CHARS} characters"
        ));
    }
    if trimmed
        .chars()
        .any(|c| c.is_control() && c != '\n' && c != '\r' && c != '\t')
    {
        return Err("marker quote can't contain control characters".into());
    }
    let key = marker_key(trimmed);
    let non_space = key.chars().filter(|c| !c.is_whitespace()).count();
    if non_space < MIN_KEY_NON_SPACE_CHARS {
        return Err(format!(
            "marker must be at least {MIN_KEY_NON_SPACE_CHARS} non-space characters"
        ));
    }
    if !key.chars().any(char::is_alphabetic) {
        return Err(
            "marker can't be only digits, dates or amounts — pick text that identifies the vendor"
                .into(),
        );
    }
    let words = words_alnum(&key);
    if is_date_phrase(&words) {
        return Err("marker can't be a date — pick text that identifies the vendor".into());
    }
    if is_amount_phrase(&words) {
        return Err("marker can't be an amount — pick text that identifies the vendor".into());
    }
    if is_generic_phrase(&words) {
        return Err(format!(
            "\"{trimmed}\" is too generic for a vendor marker — pick text specific to this vendor"
        ));
    }
    if matches_company_name(trimmed, &key, company_name) {
        return Err(format!(
            "marker matches your own company name ({company_name}) and can't identify a vendor"
        ));
    }
    Ok(key)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_and_accepts_specific_vendor_phrases() {
        assert_eq!(
            validate_marker("  NW Dumpsters   LLC ", "Harbor Builders").unwrap(),
            "nw dumpsters llc"
        );
        assert_eq!(
            validate_marker("Remit to: Northwind Waste Services", "Harbor Builders").unwrap(),
            "remit to: northwind waste services"
        );
        assert_eq!(
            validate_marker("PO Box 4412, Mesa AZ", "Harbor Builders").unwrap(),
            "po box 4412, mesa az"
        );
    }

    #[test]
    fn refuses_short_numeric_dates_amounts_generic_and_own_company() {
        for bad in [
            "",
            "   ",
            "NW",
            "a b c",
            "123456",
            "2026-11-01",
            "11/01/2026",
            "$459.00",
            "USD 459.00",
            "November 1, 2026",
            "15 Jun 2026",
            "Invoice",
            "Invoice #:",
            "TOTAL",
            "Total due",
            "Service dates",
            "Bill to:",
            "Page 1 of 2",
            "Net 30",
            "Amount due",
            "Harbor Builders",
            "Harbor Builders, LLC",
            "Bill to: Harbor Builders LLC",
        ] {
            assert!(
                validate_marker(bad, "Harbor Builders").is_err(),
                "expected {bad:?} to be refused"
            );
        }
    }

    #[test]
    fn whole_phrase_matching_respects_word_boundaries() {
        assert!(contains_whole_phrase(
            "remit to: nw dumpsters llc.",
            "nw dumpsters llc"
        ));
        assert!(!contains_whole_phrase("packing slip 1234", "king"));
        assert!(!contains_whole_phrase("northwest dumpsters", "north"));
        assert!(contains_whole_phrase(
            "page one text\nnorthwind waste",
            "northwind waste"
        ));
        assert!(!contains_whole_phrase(
            "northwind\nwaste",
            "northwind waste"
        ));
    }
}
