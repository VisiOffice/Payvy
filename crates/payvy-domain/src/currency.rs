//! ISO 4217 currencies and integer minor units.
//!
//! Amounts are always integer minor units for their currency: cents for
//! USD and EUR (exponent 2), yen for JPY (exponent 0), fils for KWD
//! (exponent 3). No floats anywhere. Two amounts may be added or compared
//! only when they share a currency; callers must check first.

use crate::Cents;

/// One ISO 4217 currency: its code and how many decimal digits its minor
/// unit has (10^exponent minor units make one major unit).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Currency {
    pub code: &'static str,
    pub exponent: u8,
}

const fn c(code: &'static str, exponent: u8) -> Currency {
    Currency { code, exponent }
}

/// The currency table. Exponent 0 and 3 are listed; every other entry is 2.
pub const CURRENCIES: &[Currency] = &[
    c("AED", 2),
    c("AFN", 2),
    c("ALL", 2),
    c("AMD", 2),
    c("ANG", 2),
    c("AOA", 2),
    c("ARS", 2),
    c("AUD", 2),
    c("AWG", 2),
    c("AZN", 2),
    c("BAM", 2),
    c("BBD", 2),
    c("BDT", 2),
    c("BGN", 2),
    c("BHD", 3),
    c("BIF", 0),
    c("BMD", 2),
    c("BND", 2),
    c("BOB", 2),
    c("BRL", 2),
    c("BSD", 2),
    c("BTN", 2),
    c("BWP", 2),
    c("BYN", 2),
    c("BZD", 2),
    c("CAD", 2),
    c("CDF", 2),
    c("CHF", 2),
    c("CLP", 0),
    c("CNY", 2),
    c("COP", 2),
    c("CRC", 2),
    c("CUP", 2),
    c("CVE", 2),
    c("CZK", 2),
    c("DJF", 0),
    c("DKK", 2),
    c("DOP", 2),
    c("DZD", 2),
    c("EGP", 2),
    c("ERN", 2),
    c("ETB", 2),
    c("EUR", 2),
    c("FJD", 2),
    c("FKP", 2),
    c("GBP", 2),
    c("GEL", 2),
    c("GGP", 2),
    c("GHS", 2),
    c("GIP", 2),
    c("GMD", 2),
    c("GNF", 0),
    c("GTQ", 2),
    c("GYD", 2),
    c("HKD", 2),
    c("HNL", 2),
    c("HRK", 2),
    c("HTG", 2),
    c("HUF", 2),
    c("IDR", 2),
    c("ILS", 2),
    c("IMP", 2),
    c("INR", 2),
    c("IQD", 3),
    c("IRR", 2),
    c("ISK", 0),
    c("JEP", 2),
    c("JMD", 2),
    c("JOD", 3),
    c("JPY", 0),
    c("KES", 2),
    c("KGS", 2),
    c("KHR", 2),
    c("KMF", 0),
    c("KPW", 2),
    c("KRW", 0),
    c("KWD", 3),
    c("KYD", 2),
    c("KZT", 2),
    c("LAK", 2),
    c("LBP", 2),
    c("LKR", 2),
    c("LRD", 2),
    c("LSL", 2),
    c("LYD", 3),
    c("MAD", 2),
    c("MDL", 2),
    c("MGA", 2),
    c("MKD", 2),
    c("MMK", 2),
    c("MNT", 2),
    c("MOP", 2),
    c("MRU", 2),
    c("MUR", 2),
    c("MVR", 2),
    c("MWK", 2),
    c("MXN", 2),
    c("MYR", 2),
    c("MZN", 2),
    c("NAD", 2),
    c("NGN", 2),
    c("NIO", 2),
    c("NOK", 2),
    c("NPR", 2),
    c("NZD", 2),
    c("OMR", 3),
    c("PAB", 2),
    c("PEN", 2),
    c("PGK", 2),
    c("PHP", 2),
    c("PKR", 2),
    c("PLN", 2),
    c("PYG", 0),
    c("QAR", 2),
    c("RON", 2),
    c("RSD", 2),
    c("RUB", 2),
    c("RWF", 0),
    c("SAR", 2),
    c("SBD", 2),
    c("SCR", 2),
    c("SDG", 2),
    c("SEK", 2),
    c("SGD", 2),
    c("SHP", 2),
    c("SLE", 2),
    c("SOS", 2),
    c("SRD", 2),
    c("SSP", 2),
    c("STN", 2),
    c("SVC", 2),
    c("SYP", 2),
    c("SZL", 2),
    c("THB", 2),
    c("TJS", 2),
    c("TMT", 2),
    c("TND", 3),
    c("TOP", 2),
    c("TRY", 2),
    c("TTD", 2),
    c("TWD", 2),
    c("TZS", 2),
    c("UAH", 2),
    c("UGX", 0),
    c("USD", 2),
    c("UYU", 2),
    c("UZS", 2),
    c("VES", 2),
    c("VND", 0),
    c("VUV", 0),
    c("WST", 2),
    c("XAF", 0),
    c("XCD", 2),
    c("XOF", 0),
    c("XPF", 0),
    c("YER", 2),
    c("ZAR", 2),
    c("ZMW", 2),
    c("ZWL", 2),
];

pub const USD: &str = "USD";

/// Looks up a currency by code, case-insensitively.
pub fn lookup(code: &str) -> Option<Currency> {
    let code = code.trim().to_uppercase();
    CURRENCIES.iter().find(|x| x.code == code).copied()
}

/// The minor-unit exponent, or None for an unknown code.
pub fn exponent(code: &str) -> Option<u8> {
    lookup(code).map(|x| x.exponent)
}

/// Normalizes a code (trim, uppercase) when it is a known ISO 4217 code.
pub fn normalize(code: &str) -> Option<String> {
    lookup(code).map(|x| x.code.to_owned())
}

pub fn is_valid(code: &str) -> bool {
    lookup(code).is_some()
}

/// Refusal text when two currencies would be mixed.
pub fn mismatch(a: &str, b: &str) -> String {
    format!(
        "amounts in {a} and {b} can't be added or compared; convert nothing and Payvy does not guess a rate"
    )
}

/// Checks that two amounts share a currency before adding or comparing them.
pub fn require_same(a: &str, b: &str) -> Result<(), String> {
    let a = normalize(a).unwrap_or_else(|| a.trim().to_uppercase());
    let b = normalize(b).unwrap_or_else(|| b.trim().to_uppercase());
    if a == b {
        Ok(())
    } else {
        Err(mismatch(&a, &b))
    }
}

/// Formats integer minor units with their currency, e.g. `EUR 12.34`,
/// `JPY 5,000`, `KWD 1.234`. USD keeps the familiar `$` form via
/// `workflow::dollars`; this form always names the currency.
pub fn format_money(minor: Cents, code: &str) -> String {
    let exp = exponent(code).unwrap_or(2) as usize;
    let norm = normalize(code).unwrap_or_else(|| code.trim().to_uppercase());
    let sign = if minor < 0 { "-" } else { "" };
    let abs = minor.unsigned_abs();
    let scale = 10u64.pow(exp as u32);
    let whole = if exp == 0 { abs } else { abs / scale };
    let frac = if exp == 0 { 0 } else { abs % scale };
    let whole_s = group(whole);
    if exp == 0 {
        format!("{sign}{norm} {whole_s}")
    } else {
        format!("{sign}{norm} {whole_s}.{frac:0exp$}")
    }
}

fn group(mut n: u64) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, ch) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    let _ = &mut n;
    out
}

/// Smallest payable unit in words, for error messages: "1 cent payable",
/// generalized so a JPY bill must still leave 1 yen payable.
pub fn one_minor(code: &str) -> String {
    match normalize(code).as_deref() {
        Some("JPY") => "1 yen".into(),
        Some("KWD") | Some("BHD") | Some("OMR") | Some("JOD") | Some("TND") | Some("IQD")
        | Some("LYD") => "1 fils-unit (0.001)".into(),
        _ => "1 cent".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exponents_follow_iso() {
        assert_eq!(exponent("USD"), Some(2));
        assert_eq!(exponent("eur"), Some(2));
        assert_eq!(exponent("JPY"), Some(0));
        assert_eq!(exponent("KWD"), Some(3));
        assert_eq!(exponent("XXX"), None);
        assert_eq!(normalize(" eur "), Some("EUR".into()));
        assert!(!is_valid("US"));
        assert!(!is_valid("EURO"));
    }

    #[test]
    fn formats_by_exponent() {
        assert_eq!(format_money(1234, "EUR"), "EUR 12.34");
        assert_eq!(format_money(5000, "JPY"), "JPY 5,000");
        assert_eq!(format_money(1234, "KWD"), "KWD 1.234");
        assert_eq!(format_money(-500, "USD"), "-USD 5.00");
        assert_eq!(format_money(100_000, "USD"), "USD 1,000.00");
    }

    #[test]
    fn mixing_is_refused() {
        assert!(require_same("EUR", "EUR").is_ok());
        assert!(require_same("EUR", "USD").is_err());
    }
}
