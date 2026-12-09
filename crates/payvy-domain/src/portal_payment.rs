//! What a vendor may see of a payment.
//!
//! A payment is shown once the bank has sent it, a card charge has posted,
//! or the company has recorded it as paid another way. Submitting and
//! pending payments are not payments here: the invoice stays Scheduled.
//!
//! The fields are the ones a remittance states: the amount, the date, the
//! method, which invoices it covered and the amount applied to each, and
//! what a dispute or a credit left payable. The last four of the account
//! paid is included when the destination is nothing but those four digits.
//! A payment the bank later returned is marked returned.
//!
//! An approver, an internal note, a rejection, void or dispute reason, a
//! bank connection, an idempotency key, a bank transaction id, and a
//! failure reason from the bank never have a field here. Vendor-facing
//! dispute notes are #186.

use chrono::NaiveDate;
use serde::Serialize;
use uuid::Uuid;

use crate::portal_invoice::{account_mask, public_method};

/// One invoice a payment covered, before it is narrowed to public fields.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvoiceFact {
    pub id: Uuid,
    pub number: String,
    pub date: NaiveDate,
    pub invoiced_cents: i64,
    pub paid_cents: i64,
    /// Credit memo number and the amount applied. No other credit field.
    pub credits: Vec<(String, i64)>,
    /// Cents withheld by a dispute that still counts. The reason is not here.
    pub withheld_cents: Option<i64>,
}

/// A settled payment, before it is narrowed to public fields.
///
/// `kind` is `bank`, `card`, or `outside`. It chooses which of the optional
/// facts may be shown. It is not itself shown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaymentFact {
    pub id: Uuid,
    pub kind: String,
    pub method: String,
    pub amount_cents: i64,
    pub date: NaiveDate,
    pub returned: bool,
    /// The payee destination or the card's last four. Masked, or dropped.
    pub destination: Option<String>,
    /// The memo that went on the bank transaction. Bank payments only.
    pub bank_memo: Option<String>,
    /// A reference a person typed for a payment made another way, not yet
    /// redacted. Ignored unless `kind` is `outside`.
    pub reference: Option<String>,
    pub invoices: Vec<InvoiceFact>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PublicCredit {
    pub number: String,
    pub amount_cents: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PublicInvoiceLine {
    pub id: Uuid,
    pub number: String,
    pub date: NaiveDate,
    pub invoiced_cents: i64,
    pub paid_cents: i64,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub credits: Vec<PublicCredit>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub withheld_cents: Option<i64>,
}

/// The payment a vendor is allowed to read. Serialized as-is: there is no
/// other field to add by accident.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PublicPayment {
    pub id: Uuid,
    pub date: NaiveDate,
    pub amount_cents: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub method: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account_mask: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bank_memo: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reference: Option<String>,
    pub returned: bool,
    pub invoices: Vec<PublicInvoiceLine>,
}

/// The memo a bank payment shows. The stored one when the remittance
/// recorded it, otherwise the same words the remittance would have used:
/// "Invoice 100" or "Invoices 100, 200".
pub fn bank_memo(stored: Option<&str>, numbers: &[String]) -> Option<String> {
    if let Some(memo) = stored.map(str::trim).filter(|memo| !memo.is_empty()) {
        return Some(memo.to_owned());
    }
    match numbers {
        [] => None,
        [one] => Some(format!("Invoice {one}")),
        many => Some(format!("Invoices {}", many.join(", "))),
    }
}

/// What a typed payment reference may show a vendor. A short run (a check
/// number, a last four) passes; a number typed there never leaves. Numbers
/// are counted across digit groups joined by single spaces or hyphens
/// ("4111 1111 1111 1111", "0001 2345 6789"): a sequence of two or more
/// groups with eight or more digits in total is redacted whole, as is a
/// single group of five or more digits.
pub fn redact_reference(s: &str) -> String {
    let chars: Vec<char> = s.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < chars.len() {
        if !chars[i].is_ascii_digit() {
            out.push(chars[i]);
            i += 1;
            continue;
        }
        let start = i;
        let mut groups = 0usize;
        let mut digits = 0usize;
        let mut end = i;
        loop {
            let group_start = end;
            while end < chars.len() && chars[end].is_ascii_digit() {
                end += 1;
            }
            groups += 1;
            digits += end - group_start;
            if end + 1 < chars.len()
                && (chars[end] == ' ' || chars[end] == '-')
                && chars[end + 1].is_ascii_digit()
            {
                end += 1;
                continue;
            }
            break;
        }
        if (groups >= 2 && digits >= 8) || (groups == 1 && digits >= 5) {
            out.push_str("[number]");
        } else {
            out.extend(&chars[start..end]);
        }
        i = end;
    }
    out
}

pub fn publish(fact: &PaymentFact) -> PublicPayment {
    let numbers: Vec<String> = fact
        .invoices
        .iter()
        .map(|invoice| invoice.number.clone())
        .collect();
    let bank_memo = if fact.kind == "bank" {
        bank_memo(fact.bank_memo.as_deref(), &numbers)
    } else {
        None
    };
    let reference = if fact.kind == "outside" {
        fact.reference
            .as_deref()
            .map(redact_reference)
            .filter(|text| !text.is_empty())
    } else {
        None
    };
    PublicPayment {
        id: fact.id,
        date: fact.date,
        amount_cents: fact.amount_cents,
        method: public_method(&fact.method),
        // An outside payment has no account that was paid. A four-digit
        // check number or reference must not be shown as a last four.
        account_mask: if fact.kind == "bank" || fact.kind == "card" {
            fact.destination.as_deref().and_then(account_mask)
        } else {
            None
        },
        bank_memo,
        reference,
        returned: fact.returned,
        invoices: fact
            .invoices
            .iter()
            .map(|invoice| {
                let short = invoice.paid_cents < invoice.invoiced_cents;
                PublicInvoiceLine {
                    id: invoice.id,
                    number: invoice.number.clone(),
                    date: invoice.date,
                    invoiced_cents: invoice.invoiced_cents,
                    paid_cents: invoice.paid_cents,
                    credits: if short {
                        invoice
                            .credits
                            .iter()
                            .filter(|(number, _)| !number.trim().is_empty())
                            .map(|(number, amount)| PublicCredit {
                                number: number.trim().to_owned(),
                                amount_cents: *amount,
                            })
                            .collect()
                    } else {
                        Vec::new()
                    },
                    withheld_cents: if short { invoice.withheld_cents } else { None },
                }
            })
            .collect(),
    }
}

fn money(cents: i64) -> String {
    let sign = if cents < 0 { "-" } else { "" };
    let cents = cents.abs();
    format!("{sign}${}.{:02}", cents / 100, cents % 100)
}

fn day(date: NaiveDate) -> String {
    format!("{}", date.format("%B %d, %Y"))
}

/// The lines of a remittance advice. The same facts [`publish`] keeps, plus
/// the company and vendor names the caller already showed the contact.
pub fn advice_lines(company: &str, vendor: &str, payment: &PublicPayment) -> Vec<String> {
    let mut lines = vec![
        format!("Remittance from {company}"),
        format!("Paid to {vendor}"),
        format!("Amount: {}", money(payment.amount_cents)),
    ];
    if let Some(method) = payment.method {
        lines.push(format!("Method: {method}"));
    }
    lines.push(format!("Date: {}", day(payment.date)));
    if let Some(mask) = &payment.account_mask {
        let digits: String = mask.chars().filter(|c| c.is_ascii_digit()).collect();
        lines.push(format!("Account ending {digits}"));
    }
    if payment.returned {
        lines.push("This payment was returned.".to_owned());
    }
    for invoice in &payment.invoices {
        lines.push(format!(
            "Invoice {} dated {}",
            invoice.number,
            day(invoice.date)
        ));
        lines.push(format!("Amount paid: {}", money(invoice.paid_cents)));
        if invoice.paid_cents != invoice.invoiced_cents {
            lines.push(format!("Invoiced: {}", money(invoice.invoiced_cents)));
        }
        for credit in &invoice.credits {
            lines.push(format!(
                "Credit {}: {}",
                credit.number,
                money(credit.amount_cents)
            ));
        }
        if let Some(withheld) = invoice.withheld_cents {
            lines.push(format!("Withheld as disputed: {}", money(withheld)));
        }
    }
    if let Some(memo) = &payment.bank_memo {
        lines.push(format!("Bank memo: {memo}"));
    }
    if let Some(reference) = &payment.reference {
        lines.push(format!("Reference: {reference}"));
    }
    lines
}

/// A one-page PDF of those lines. Text only, in Helvetica, with no link,
/// no URI, and no annotation. Characters outside printable ASCII are
/// replaced, so a note cannot smuggle markup.
pub fn pdf(lines: &[String]) -> Vec<u8> {
    let escaped: Vec<String> = lines.iter().map(|line| pdf_text(line)).collect();
    let height = (88 + escaped.len() as i32 * 16).max(792);
    let mut stream = format!("BT\n/F1 11 Tf\n1 0 0 1 72 {} Tm\n14 TL\n", height - 72);
    for (i, line) in escaped.iter().enumerate() {
        if i > 0 {
            stream.push_str("T*\n");
        }
        stream.push('(');
        stream.push_str(line);
        stream.push_str(") Tj\n");
    }
    stream.push_str("ET\n");
    // The byte after the stream keyword's newline and before `endstream`
    // includes the newline that ends the content.
    let body = format!("{stream}\n");
    let contents = format!("<< /Length {} >>\nstream\n{body}endstream", body.len());
    let objects = [
        "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(),
        format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 {height}] /Contents 4 0 R /Resources << /Font << /F1 5 0 R >> >> >>"
        ),
        contents,
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_owned(),
    ];
    let mut out = b"%PDF-1.4\n%\xE2\xE3\xCF\xD3\n".to_vec();
    let mut offsets = Vec::with_capacity(objects.len());
    for (i, object) in objects.iter().enumerate() {
        offsets.push(out.len());
        out.extend(format!("{} 0 obj\n{object}\nendobj\n", i + 1).as_bytes());
    }
    let xref = out.len();
    out.extend(format!("xref\n0 {}\n", objects.len() + 1).as_bytes());
    out.extend(b"0000000000 65535 f \n");
    for offset in offsets {
        out.extend(format!("{offset:010} 00000 n \n").as_bytes());
    }
    out.extend(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
            objects.len() + 1
        )
        .as_bytes(),
    );
    out
}

fn pdf_text(line: &str) -> String {
    let mut out = String::new();
    for c in line.chars().take(200) {
        match c {
            '\\' | '(' | ')' => {
                out.push('\\');
                out.push(c);
            }
            ' '..='~' => out.push(c),
            _ => out.push('?'),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn date(y: i32, m: u32, d: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, d).unwrap()
    }

    fn fact(kind: &str) -> PaymentFact {
        PaymentFact {
            id: Uuid::nil(),
            kind: kind.to_owned(),
            method: "ach".to_owned(),
            amount_cents: 7_500,
            date: date(2027, 1, 20),
            returned: false,
            destination: Some("4821".to_owned()),
            bank_memo: None,
            reference: None,
            invoices: vec![InvoiceFact {
                id: Uuid::from_u128(2),
                number: "INV-1".to_owned(),
                date: date(2027, 1, 15),
                invoiced_cents: 10_000,
                paid_cents: 7_500,
                credits: vec![("CM-9".to_owned(), 500)],
                withheld_cents: Some(2_000),
            }],
        }
    }

    #[test]
    fn a_payment_keeps_only_remittance_facts() {
        let payment = publish(&fact("bank"));
        assert_eq!(payment.method, Some("ACH"));
        assert_eq!(payment.account_mask.as_deref(), Some("••4821"));
        assert_eq!(payment.bank_memo.as_deref(), Some("Invoice INV-1"));
        assert!(payment.reference.is_none());
        assert!(!payment.returned);
        assert_eq!(payment.invoices[0].paid_cents, 7_500);
        assert_eq!(payment.invoices[0].withheld_cents, Some(2_000));
        assert_eq!(payment.invoices[0].credits[0].number, "CM-9");
        let json = serde_json::to_value(&payment).unwrap();
        let text = json.to_string();
        for absent in [
            "reason",
            "failure",
            "idempotency",
            "transaction",
            "approver",
        ] {
            assert!(!text.contains(absent), "{absent} in {text}");
        }
    }

    #[test]
    fn a_full_payment_does_not_itemise_a_shortfall_it_does_not_have() {
        let mut fact = fact("bank");
        fact.amount_cents = 10_000;
        fact.invoices[0].paid_cents = 10_000;
        let payment = publish(&fact);
        assert!(payment.invoices[0].credits.is_empty());
        assert!(payment.invoices[0].withheld_cents.is_none());
    }

    #[test]
    fn masks_memos_and_references_follow_the_kind() {
        let mut bank = fact("bank");
        bank.destination = Some("123 Main Street".to_owned());
        bank.bank_memo = Some(" Invoice INV-1 ".to_owned());
        bank.reference = Some("4111 1111 1111 1111".to_owned());
        let payment = publish(&bank);
        assert!(payment.account_mask.is_none());
        assert_eq!(payment.bank_memo.as_deref(), Some("Invoice INV-1"));
        assert!(payment.reference.is_none(), "a bank reference is not shown");

        let mut outside = fact("outside");
        outside.method = "check".to_owned();
        outside.destination = Some("1042".to_owned());
        outside.reference = Some("Check 4111-1111-1111-1111".to_owned());
        outside.bank_memo = Some("internal".to_owned());
        let payment = publish(&outside);
        assert!(payment.account_mask.is_none());
        assert!(payment.bank_memo.is_none());
        assert_eq!(payment.reference.as_deref(), Some("Check [number]"));

        let mut card = fact("card");
        card.method = "card".to_owned();
        card.destination = Some("4242".to_owned());
        card.bank_memo = Some("should not show".to_owned());
        let payment = publish(&card);
        assert_eq!(payment.method, Some("Card"));
        assert_eq!(payment.account_mask.as_deref(), Some("••4242"));
        assert!(payment.bank_memo.is_none());

        let mut unknown = fact("bank");
        unknown.method = "sepa".to_owned();
        assert!(publish(&unknown).method.is_none());

        let mut fednow = fact("bank");
        fednow.method = "fednow".to_owned();
        assert_eq!(publish(&fednow).method, Some("FedNow instant payment"));
    }

    #[test]
    fn a_returned_payment_says_returned_and_nothing_about_why() {
        let mut fact = fact("bank");
        fact.returned = true;
        let payment = publish(&fact);
        assert!(payment.returned);
        let lines = advice_lines("Quarry", "Acme", &payment);
        let text = lines.join("\n");
        assert!(text.contains("This payment was returned."));
        assert!(text.contains("Withheld as disputed: $20.00"));
        assert!(!text.contains("reason"));
        assert!(!text.to_lowercase().contains("failure"));
    }

    #[test]
    fn grouped_numbers_are_redacted_and_short_ones_pass() {
        assert_eq!(redact_reference("4111 1111 1111 1111"), "[number]");
        assert_eq!(redact_reference("4111-1111-1111-1111"), "[number]");
        assert_eq!(
            redact_reference("acct 0001 2345 6789 end"),
            "acct [number] end"
        );
        assert_eq!(redact_reference("routing 123456789"), "routing [number]");
        assert_eq!(redact_reference("Check 1042"), "Check 1042");
        assert_eq!(
            redact_reference("Check 1042 on 12/02"),
            "Check 1042 on 12/02"
        );
        assert_eq!(redact_reference("Conf 88213"), "Conf [number]");
        assert_eq!(redact_reference("paid in full"), "paid in full");
    }

    #[test]
    fn a_group_without_a_stored_memo_names_every_invoice() {
        assert_eq!(
            bank_memo(None, &["A".into(), "B".into()]).as_deref(),
            Some("Invoices A, B")
        );
        assert_eq!(
            bank_memo(Some("  "), &["A".into()]).as_deref(),
            Some("Invoice A")
        );
    }

    #[test]
    fn the_pdf_is_text_with_no_link() {
        let payment = publish(&fact("bank"));
        let lines = advice_lines("Quarry (West)", "Acme & Co", &payment);
        let bytes = pdf(&lines);
        assert!(bytes.starts_with(b"%PDF-1.4\n"));
        let text = String::from_utf8_lossy(&bytes);
        assert!(text.contains("Amount: $75.00"));
        assert!(text.contains("Account ending 4821"));
        assert!(text.contains("Quarry \\(West\\)"));
        assert!(!text.contains("/URI"));
        assert!(!text.contains("href"));
        assert!(!text.contains("http"));
    }
}
