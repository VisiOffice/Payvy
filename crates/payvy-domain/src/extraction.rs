//! Reading a bill from its document. A model (Claude, or anything with an
//! OpenAI-compatible API) fills in [`Read`], which is the document as
//! printed: amounts are the strings on the page, not numbers the model
//! converted. Everything after that is here and deterministic: turning the
//! strings into cents, checking that the numbers agree, matching a vendor.
//! A weak model then produces a draft that fails its checks, never a wrong
//! bill.

use chrono::NaiveDate;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::Cents;
use crate::bills::{Line, invoice_key};

pub const PROMPT_VERSION: &str = "invoice-v1-2026-12-16";

/// What the model is told. The schema carries the field-by-field detail.
pub const INSTRUCTIONS: &str = "\
You are reading one document that a business received, for its accounts payable. \
Fill in the JSON schema from what is printed on the document. \
Copy amounts exactly as printed, including the decimal point (\"1,234.56\"); don't add currency \
symbols, do arithmetic or round. Write dates as YYYY-MM-DD. Use null for anything the document \
doesn't show; never guess. \
`vendor_name` is the business issuing the invoice, read only from what is printed on the \
document: when the invoice prints no separate sender block, a business name printed in the \
title or header area (including a subtitle line such as \"NAME • Service dates …\") is the \
vendor, as long as it isn't the bill-to or ship-to party. Never take a name from a filename, \
email or the customer; placeholders like \"[Customer / Company]\" are not names. \
List the line items as printed. Put tax in `tax`, not in the lines. Shipping, fees and \
discounts that are printed as their own lines are lines (a discount's amount is negative). \
`total` is the charges of this invoice alone (tax included, excluding any previous or past-due \
balance and before payments received); put any carried balance in `previous_balance`, payments \
or credits since the last invoice in `payments_received`, and the final balance asked to be paid \
in `amount_due`. Previous balances and payments received are not line items. \
`kind` is what the document is: an invoice asks to be paid; a statement lists invoices or a \
balance; a credit memo reduces what is owed; a receipt shows something already paid. \
If anything would make a careful bookkeeper hesitate (a past-due notice, a changed bank \
account, handwriting, two invoices in one file, a total that doesn't match the lines), say so \
in `notes`. \
If the file holds more than one invoice, fill in the fields from the first one and list every \
invoice in `invoices`: the page numbers of the file it is printed on (the first page is 1), and \
its invoice number and total as printed. For a single invoice, leave `invoices` empty. Only \
`invoice` pages belong in `invoices`; never list a `credit_memo`, `statement`, `remittance`, \
`terms` or `cover` page there. \
If the file holds any credit memo (standalone, or alongside a statement or invoices), list every \
credit memo in `credit_memos`: the page numbers of the file it is printed on (the first page is \
1), its credit number, date (YYYY-MM-DD), total exactly as printed (sign, parentheses or CR \
included), and the invoice number it names when printed. Leave `credit_memos` empty when the \
file holds no credit memos. \
For each page you read, add an entry to `page_kinds` with its page number in the file (first page \
is 1) and `kind`: an `invoice` page carries this invoice's charges (an invoice with a tear-off \
payment stub at the bottom is `invoice`); a `credit_memo` page reduces what is owed or credits a \
previous charge or invoice; a `statement` page lists several invoices or an account \
balance, including its continuation pages (e.g. \"Page 2 of 2\" with only totals or an aging \
strip, even with a payment stub at the top, is `statement`, not `remittance`); a `remittance` \
page is only a payment slip that belongs to no statement; `terms` are printed conditions; `cover` \
is a cover letter or fax sheet; anything unsure is `other`.";

/// The model's answer, as printed on the document.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Read {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coverage: Option<crate::invoice_evidence::Coverage>,
    pub kind: Kind,
    pub vendor_name: Option<String>,
    pub vendor_email: Option<String>,
    pub vendor_address: Option<String>,
    /// The customer account number the vendor uses for you.
    pub account_number: Option<String>,
    pub invoice_number: Option<String>,
    pub invoice_date: Option<String>,
    pub due_date: Option<String>,
    /// As printed, e.g. "Net 30".
    pub terms: Option<String>,
    /// ISO 4217, e.g. USD.
    pub currency: Option<String>,
    pub po_number: Option<String>,
    /// The vendor’s printed identifier for this service location.
    #[serde(default)]
    pub vendor_reference: Option<String>,
    /// Where the work was done or goods delivered, one line, if printed.
    /// Older answers don't have it.
    #[serde(default)]
    pub service_address: Option<String>,
    pub subtotal: Option<String>,
    pub tax: Option<String>,
    /// The charges of this invoice alone, tax included, excluding any previous
    /// or past-due balance and before payments received.
    pub total: Option<String>,
    /// A balance carried from earlier invoices, as printed. Older answers don't have it.
    #[serde(default)]
    pub previous_balance: Option<String>,
    /// Payments and credits since the last invoice, as printed, sign included.
    /// Older answers don't have it.
    #[serde(default)]
    pub payments_received: Option<String>,
    /// The balance the document asks to be paid, as printed. Older answers don't have it.
    #[serde(default)]
    pub amount_due: Option<String>,
    #[serde(default)]
    pub lines: Vec<ReadLine>,
    pub notes: Option<String>,
    /// When the file holds several invoices: where each one is. Absent or
    /// empty for one invoice (older answers don't have it).
    #[serde(default)]
    pub invoices: Option<Vec<ReadInvoice>>,
    /// Credit memos found in the file (standalone, or alongside a statement or
    /// invoices). Absent or empty when the file holds none (older answers don't
    /// have it).
    #[serde(default)]
    pub credit_memos: Option<Vec<ReadCreditMemo>>,
    /// What kind each page of the file is, as the reader saw it. Absent or
    /// empty in older answers and fakes.
    #[serde(default)]
    pub page_kinds: Option<Vec<ReadPageKind>>,
}

/// What kind one page of a document is, as the reader classified it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PageKind {
    Invoice,
    CreditMemo,
    Statement,
    Remittance,
    Terms,
    Cover,
    Other,
}

impl PageKind {
    pub fn as_str(self) -> &'static str {
        match self {
            PageKind::Invoice => "invoice",
            PageKind::CreditMemo => "credit_memo",
            PageKind::Statement => "statement",
            PageKind::Remittance => "remittance",
            PageKind::Terms => "terms",
            PageKind::Cover => "cover",
            PageKind::Other => "other",
        }
    }

    /// Kinds a vendor page rule is allowed to hide. Never `invoice`,
    /// `credit_memo` or `other`.
    pub fn is_rule_kind(self) -> bool {
        matches!(
            self,
            PageKind::Statement | PageKind::Remittance | PageKind::Terms | PageKind::Cover
        )
    }

    /// Parses a vendor page rule kind. Refuses `invoice`, `credit_memo`,
    /// `other` and anything unknown.
    pub fn parse_rule_kind(s: &str) -> Result<Self, String> {
        match s.trim() {
            "statement" => Ok(PageKind::Statement),
            "remittance" => Ok(PageKind::Remittance),
            "terms" => Ok(PageKind::Terms),
            "cover" => Ok(PageKind::Cover),
            "invoice" | "credit_memo" | "other" => Err(format!(
                "page rules can't hide {s} pages; allowed kinds are statement, remittance, terms or cover"
            )),
            other => Err(format!(
                "unknown page_kind {other:?}; allowed kinds are statement, remittance, terms or cover"
            )),
        }
    }
}

/// One page's kind as the reader reported it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadPageKind {
    /// Page number of the file, from 1. Signed so an out-of-range answer is
    /// rejected by validation rather than failing the whole reading.
    pub page: i64,
    pub kind: PageKind,
}

/// One page's accepted kind after checking against the document's pages.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PageClassification {
    /// Page number in the original file, from 1.
    pub page: u32,
    pub kind: PageKind,
}

/// Accepts the reader's `page_kinds` only when every entry names one of the
/// document's current pages (`pages`) and no page is listed twice. Pages the
/// reader didn't list simply have no kind. Returns entries in the document's
/// page order; invalid lists are rejected with the reason.
pub fn page_kinds(read: &Read, pages: &[u32]) -> Result<Vec<PageClassification>, String> {
    let entries = read.page_kinds.as_deref().unwrap_or_default();
    if entries.is_empty() {
        return Ok(Vec::new());
    }
    let mut seen: Vec<u32> = Vec::with_capacity(entries.len());
    let mut out: Vec<PageClassification> = Vec::with_capacity(entries.len());
    for entry in entries {
        let page = u32::try_from(entry.page)
            .ok()
            .filter(|p| pages.contains(p))
            .ok_or_else(|| format!("page {} isn't one of this document's pages", entry.page))?;
        if seen.contains(&page) {
            return Err(format!(
                "page {page} is listed more than once in page_kinds"
            ));
        }
        seen.push(page);
        out.push(PageClassification {
            page,
            kind: entry.kind,
        });
    }
    out.sort_by_key(|c| pages.iter().position(|q| *q == c.page));
    Ok(out)
}

/// Which pages a vendor's active page rules should hide on a document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PageRuleDecision {
    /// Page numbers of the original to hide, in the arrangement's order.
    pub pages: Vec<u32>,
    /// Each page to hide paired with the kind whose rule matched it.
    pub by_page: Vec<PageClassification>,
}

/// Pure decision for applying a vendor's active page rules after a reading.
///
/// Hides visible pages whose accepted kind is named by an active rule, minus
/// any page a person previously restored on this document, provided that:
/// - at least one page would be hidden,
/// - none of the pages to hide is in a suggested invoice group, and
/// - hiding them leaves at least one visible page of kind `invoice`.
///
/// Never hides `invoice`, `credit_memo` or `other` pages even if passed in `rules`.
pub fn pages_to_hide_by_rules(
    arrangement: &[crate::pages::PageRef],
    kinds: &[PageClassification],
    rules: &[PageKind],
    invoice_groups: &[Suggested],
    restored_by_person: &[u32],
) -> Option<PageRuleDecision> {
    let active_rules: Vec<PageKind> = rules.iter().copied().filter(|k| k.is_rule_kind()).collect();
    if active_rules.is_empty() || kinds.is_empty() {
        return None;
    }
    let kind_of = |page: u32| kinds.iter().find(|c| c.page == page).map(|c| c.kind);

    let mut by_page = Vec::new();
    for p in arrangement {
        if p.hidden || restored_by_person.contains(&p.page) {
            continue;
        }
        if let Some(kind) = kind_of(p.page)
            && active_rules.contains(&kind)
        {
            by_page.push(PageClassification { page: p.page, kind });
        }
    }
    if by_page.is_empty() {
        return None;
    }

    let hide_pages: Vec<u32> = by_page.iter().map(|c| c.page).collect();
    if hide_pages
        .iter()
        .any(|p| invoice_groups.iter().any(|g| g.pages.contains(p)))
    {
        return None;
    }

    let leaves_invoice = arrangement.iter().any(|p| {
        !p.hidden && !hide_pages.contains(&p.page) && kind_of(p.page) == Some(PageKind::Invoice)
    });
    if !leaves_invoice {
        return None;
    }

    Some(PageRuleDecision {
        pages: hide_pages,
        by_page,
    })
}

/// One invoice of several in a file, as the model saw it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadInvoice {
    /// Page numbers of the file, from 1. Signed so a wild answer is
    /// refused by the check rather than failing the whole reading.
    pub pages: Vec<i64>,
    pub invoice_number: Option<String>,
    pub total: Option<String>,
}

/// An invoice boundary Payvy accepted from a reading: distinct pages that
/// exist in the document, ready to split on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Suggested {
    /// Page numbers of the original, in the document's order.
    pub pages: Vec<u32>,
    pub invoice_number: Option<String>,
    /// As printed.
    pub total: Option<String>,
    pub total_cents: Option<Cents>,
}

/// One credit memo found in a file, as the model saw it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadCreditMemo {
    /// Page numbers of the file, from 1. Signed so a wild answer is
    /// refused by validation rather than failing the whole reading.
    pub pages: Vec<i64>,
    pub credit_number: Option<String>,
    /// YYYY-MM-DD as printed.
    pub credit_date: Option<String>,
    /// As printed, e.g. "-20.00", "(20.00)", "($20.00)" or "20.00 CR".
    pub total: Option<String>,
    /// Invoice number this credit memo names or applies to, when printed.
    pub names_invoice_number: Option<String>,
}

/// A credit memo boundary Payvy accepted from a reading: distinct pages that
/// exist in the document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SuggestedCredit {
    /// Page numbers of the original, in the document's order.
    pub pages: Vec<u32>,
    pub credit_number: Option<String>,
    /// YYYY-MM-DD as printed.
    pub credit_date: Option<String>,
    /// As printed.
    pub total: Option<String>,
    /// Positive credit magnitude in cents when `total` parses and is non-zero.
    pub amount_cents: Option<Cents>,
    /// Invoice number this credit memo names, when printed.
    pub names_invoice_number: Option<String>,
}

/// The credit memos a reading says the file holds, checked against the
/// document's pages (`pages`: the original's page numbers, in the order the
/// document shows them). Returns one entry per credit memo (including a single
/// credit memo bundled with a statement or standalone). Refused, with the
/// reason, unless every group is non-empty, names only the document's pages,
/// and no page is in two groups.
///
/// Keep only positively classified credit memo pages, dropping emptied groups.
pub fn credit_memos(read: &Read, pages: &[u32]) -> Result<Vec<SuggestedCredit>, String> {
    validated_credit_groups(read, pages, &credit_pages(read, pages))
}

fn validated_credit_groups(
    read: &Read,
    pages: &[u32],
    credit_pages: &[u32],
) -> Result<Vec<SuggestedCredit>, String> {
    let groups = read.credit_memos.as_deref().unwrap_or_default();
    let mut seen: Vec<u32> = Vec::new();
    let mut out = Vec::with_capacity(groups.len());
    for (i, g) in groups.iter().enumerate() {
        if g.pages.is_empty() {
            return Err(format!("credit memo {} has no pages", i + 1));
        }
        let mut mine: Vec<u32> = Vec::with_capacity(g.pages.len());
        for &p in &g.pages {
            let page = u32::try_from(p)
                .ok()
                .filter(|p| pages.contains(p))
                .ok_or_else(|| format!("page {p} isn't one of this document's pages"))?;
            if seen.contains(&page) {
                return Err(format!("page {page} is in more than one credit memo"));
            }
            seen.push(page);
            if credit_pages.contains(&page) {
                mine.push(page);
            }
        }
        if mine.is_empty() {
            continue;
        }
        mine.sort_by_key(|p| pages.iter().position(|q| q == p));
        let total = clean(&g.total);
        let cur = clean(&read.currency)
            .and_then(|v| crate::currency::normalize(&v))
            .unwrap_or_else(|| crate::currency::USD.to_owned());
        let amount_cents = total
            .as_deref()
            .and_then(|t| parse_credit_amount_for(&cur, t).ok())
            .filter(|&v| v > 0);
        out.push(SuggestedCredit {
            pages: mine,
            credit_number: clean(&g.credit_number),
            credit_date: clean(&g.credit_date),
            total,
            amount_cents,
            names_invoice_number: clean(&g.names_invoice_number),
        });
    }
    Ok(out)
}

/// The invoices a reading says the file holds, checked against the
/// document's pages (`pages`: the original's page numbers, in the order the
/// document shows them). Empty for one invoice or none. Refused, with the
/// reason, unless every group is non-empty, names only the document's
/// pages, and no page is in two groups.
///
/// Pages classified as `credit_memo` never enter an invoice group, and any
/// group made solely of pages whose accepted `page_kinds` classification is
/// not `invoice` (for example a statement or credit memo listed alongside an
/// invoice) is dropped before deciding whether more than one invoice is
/// present.
pub fn invoices(read: &Read, pages: &[u32]) -> Result<Vec<Suggested>, String> {
    let groups = read.invoices.as_deref().unwrap_or_default();
    if groups.len() < 2 {
        return Ok(Vec::new());
    }
    let accepted_kinds = page_kinds(read, pages).unwrap_or_default();
    let kind_of = |page: u32| {
        accepted_kinds
            .iter()
            .find(|c| c.page == page)
            .map(|c| c.kind)
    };
    let mut seen: Vec<u32> = Vec::new();
    let mut out = Vec::with_capacity(groups.len());
    for (i, g) in groups.iter().enumerate() {
        if g.pages.is_empty() {
            return Err(format!("invoice {} has no pages", i + 1));
        }
        let mut mine: Vec<u32> = Vec::with_capacity(g.pages.len());
        for &p in &g.pages {
            let page = u32::try_from(p)
                .ok()
                .filter(|p| pages.contains(p))
                .ok_or_else(|| format!("page {p} isn't one of this document's pages"))?;
            if seen.contains(&page) {
                return Err(format!("page {page} is in more than one invoice"));
            }
            seen.push(page);
            mine.push(page);
        }
        // Credit memo pages never enter an invoice group.
        mine.retain(|&p| kind_of(p) != Some(PageKind::CreditMemo));
        // Drop empty groups or groups made solely of pages classified as
        // non-invoice so a statement, remittance or credit memo page is never
        // split off as a fake invoice.
        if mine.is_empty()
            || mine
                .iter()
                .all(|&p| kind_of(p).is_some_and(|k| k != PageKind::Invoice))
        {
            continue;
        }
        // In the document's order, whatever order the model listed them.
        mine.sort_by_key(|p| pages.iter().position(|q| q == p));
        out.push(Suggested {
            pages: mine,
            invoice_number: clean(&g.invoice_number),
            total: clean(&g.total),
            total_cents: clean(&g.total).and_then(|t| parse_money(&t).ok()),
        });
    }
    if out.len() < 2 {
        return Ok(Vec::new());
    }
    Ok(out)
}

/// The check a reading of several invoices gets: it can't become one bill
/// as it stands. None for a single invoice.
pub fn invoices_check(found: &Result<Vec<Suggested>, String>) -> Option<Check> {
    match found {
        Ok(list) if list.is_empty() => None,
        Ok(list) => {
            let each: Vec<String> = list
                .iter()
                .map(|s| {
                    let number = s
                        .invoice_number
                        .as_deref()
                        .map_or_else(|| "an invoice".to_owned(), |n| format!("invoice {n}"));
                    format!("{number} on {}", crate::pages::describe_pages(&s.pages))
                })
                .collect();
            Some(Check {
                check: "one_invoice".into(),
                ok: false,
                detail: format!(
                    "this file holds {} invoices: {}",
                    list.len(),
                    each.join("; ")
                ),
            })
        }
        Err(e) => Some(Check {
            check: "one_invoice".into(),
            ok: false,
            detail: format!(
                "the reader saw more than one invoice, but its pages don't add up ({e})"
            ),
        }),
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadLine {
    #[serde(default, deserialize_with = "nullable_text")]
    pub description: String,
    #[serde(default, deserialize_with = "nullable_text")]
    pub amount: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<crate::invoice_evidence::LineDetails>,
}

fn nullable_text<'de, D: serde::Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    Ok(Option::<String>::deserialize(d)?.unwrap_or_default())
}

pub fn schema_v2() -> Value {
    let mut s = schema();
    let line = &mut s["properties"]["lines"]["items"];
    line["properties"]["description"] = json!({"type":["string","null"]});
    line["properties"]["amount"] = json!({"type":["string","null"]});
    line["properties"]["details"] = crate::invoice_evidence::schema();
    line["required"]
        .as_array_mut()
        .unwrap()
        .push(json!("details"));
    s["properties"]["coverage"] = json!({"type":"object","properties":{
        "pages_read":{"type":"array","items":{"type":"integer"}},"complete":{"type":"boolean"},"reason":{"type":["string","null"]}
    },"required":["pages_read","complete","reason"],"additionalProperties":false});
    s["required"]
        .as_array_mut()
        .unwrap()
        .push(json!("coverage"));
    s
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Invoice,
    Statement,
    CreditMemo,
    Receipt,
    Quote,
    #[default]
    Other,
}

/// The JSON Schema [`Read`] is filled in against. It follows the subset both
/// Claude's structured outputs and OpenAI's strict mode accept: every field
/// required (null when absent), no additional properties, no numeric or
/// length constraints.
pub fn schema() -> Value {
    fn text(description: &str) -> Value {
        json!({ "anyOf": [{ "type": "string" }, { "type": "null" }], "description": description })
    }
    let fields = [
        (
            "vendor_name",
            "The business issuing the invoice, read only from what is printed on the document. When there is no separate sender block, a business name printed in the title or header area (including a subtitle line such as \"NAME • Service dates …\") is the vendor, as long as it isn't the bill-to or ship-to party. Never take a name from a filename, email or the customer; placeholders like \"[Customer / Company]\" are not names",
        ),
        ("vendor_email", "The vendor's email address, if printed"),
        ("vendor_address", "The vendor's address, one line"),
        (
            "account_number",
            "Your customer or account number with this vendor",
        ),
        ("invoice_number", "The invoice or document number"),
        ("invoice_date", "YYYY-MM-DD"),
        ("due_date", "YYYY-MM-DD, if printed"),
        ("terms", "Payment terms as printed, e.g. Net 30"),
        ("currency", "ISO 4217 code, e.g. USD"),
        ("po_number", "Purchase order number, if printed"),
        (
            "vendor_reference",
            "The vendor’s own identifier explicitly printed for the service location or unit. Copy the identifier verbatim. Return null for a PO number, a general billing account, or an unclear reference.",
        ),
        (
            "service_address",
            "Where the work was done or the goods delivered (job site, service or delivery address), one line, if printed; not the vendor's or the bill-to address",
        ),
        ("subtotal", "Amount before tax, exactly as printed"),
        ("tax", "Total tax, exactly as printed"),
        (
            "total",
            "The charges of this invoice alone, tax included, exactly as printed; excluding any previous or past-due balance and before payments received. Often printed as Current Charges, New Charges, or Invoice Total; when the document prints only one amount, that amount",
        ),
        (
            "previous_balance",
            "A balance carried from earlier invoices, exactly as printed (e.g. Previous Balance, Balance Forward, Past Due), or null when not printed",
        ),
        (
            "payments_received",
            "Payments and credits since the last invoice, exactly as printed, sign included, or null when not printed",
        ),
        (
            "amount_due",
            "The balance the document asks to be paid, exactly as printed (e.g. Total Due, Amount Due, Pay This Amount), or null when not printed",
        ),
        (
            "notes",
            "Anything a careful bookkeeper should know before paying, or null",
        ),
    ];
    let mut properties = serde_json::Map::new();
    properties.insert(
        "kind".into(),
        json!({ "type": "string", "enum": ["invoice", "statement", "credit_memo", "receipt", "quote", "other"] }),
    );
    for (name, description) in fields {
        properties.insert(name.into(), text(description));
    }
    properties.insert(
        "lines".into(),
        json!({
            "type": "array",
            "description": "Line items as printed, without tax",
            "items": {
                "type": "object",
                "properties": {
                    "description": { "type": "string" },
                    "amount": { "type": "string", "description": "The line's total, exactly as printed; negative for a discount" }
                },
                "required": ["description", "amount"],
                "additionalProperties": false
            }
        }),
    );
    properties.insert(
        "invoices".into(),
        json!({
            "type": "array",
            "description": "Only when the file holds more than one invoice: each one, with its pages (invoice pages only; never credit_memo, statement, remittance, terms or cover pages). Empty otherwise",
            "items": {
                "type": "object",
                "properties": {
                    "pages": { "type": "array", "items": { "type": "integer" }, "description": "Page numbers of the file, the first page is 1" },
                    "invoice_number": { "anyOf": [{ "type": "string" }, { "type": "null" }] },
                    "total": { "anyOf": [{ "type": "string" }, { "type": "null" }], "description": "Exactly as printed" }
                },
                "required": ["pages", "invoice_number", "total"],
                "additionalProperties": false
            }
        }),
    );
    properties.insert(
        "credit_memos".into(),
        json!({
            "type": "array",
            "description": "Every credit memo found in the file (standalone or bundled with a statement or invoices): its pages (credit_memo pages only), credit number, date, total as printed, and the invoice number it names when printed. Empty when the file holds no credit memos",
            "items": {
                "type": "object",
                "properties": {
                    "pages": { "type": "array", "items": { "type": "integer" }, "description": "Page numbers of the file, the first page is 1" },
                    "credit_number": { "anyOf": [{ "type": "string" }, { "type": "null" }], "description": "The credit memo number, as printed" },
                    "credit_date": { "anyOf": [{ "type": "string" }, { "type": "null" }], "description": "YYYY-MM-DD, if printed" },
                    "total": { "anyOf": [{ "type": "string" }, { "type": "null" }], "description": "Credit total, exactly as printed (sign, parentheses or CR included)" },
                    "names_invoice_number": { "anyOf": [{ "type": "string" }, { "type": "null" }], "description": "The invoice number this credit memo names or applies to, as printed, or null when not printed" }
                },
                "required": ["pages", "credit_number", "credit_date", "total", "names_invoice_number"],
                "additionalProperties": false
            }
        }),
    );
    properties.insert(
        "page_kinds".into(),
        json!({
            "type": "array",
            "description": "One entry per page read: the page number in the file (first page is 1) and what kind of page it is",
            "items": {
                "type": "object",
                "properties": {
                    "page": { "type": "integer", "description": "Page number of the file, the first page is 1" },
                    "kind": { "type": "string", "enum": ["invoice", "credit_memo", "statement", "remittance", "terms", "cover", "other"] }
                },
                "required": ["page", "kind"],
                "additionalProperties": false
            }
        }),
    );
    let required: Vec<&String> = properties.keys().collect();
    json!({
        "type": "object",
        "properties": properties,
        "required": required,
        "additionalProperties": false
    })
}

fn strip_cr_suffix(s: &str) -> Option<&str> {
    let bytes = s.as_bytes();
    if bytes.len() >= 2 && bytes[bytes.len() - 2..].eq_ignore_ascii_case(b"cr") {
        Some(s[..s.len() - 2].trim())
    } else {
        None
    }
}

/// Parses a printed amount into integer minor units for `currency`.
/// USD form: see `parse_money`. The fraction may have at most the
/// currency's exponent digits (JPY 0, KWD 3); no floats are involved.
pub fn parse_money_for(currency: &str, s: &str) -> Result<Cents, String> {
    let exp = crate::currency::exponent(currency)
        .ok_or_else(|| format!("unknown currency {currency:?}"))?;
    parse_money_exp(s, exp)
}

/// "1,234.56", "$1,234.56", "-12.00", "12.00-", "(12.00)", "($12.00)",
/// "12.00 CR" or "12" to cents (USD, exponent 2). Refuses more than two
/// decimals and anything that isn't plainly a number, rather than guessing.
pub fn parse_money(s: &str) -> Result<Cents, String> {
    parse_money_exp(s, 2)
}

fn parse_money_exp(s: &str, exp: u8) -> Result<Cents, String> {
    let original = s;
    let bad = || format!("\"{original}\" isn't an amount Payvy can read");
    let s = s.trim();
    // Consume USD once. CR can be printed on either side of it.
    let (s, outer_usd) = match s.strip_suffix("USD") {
        Some(rest) => (rest.trim(), true),
        None => (s, false),
    };
    let cr_amount = strip_cr_suffix(s).or_else(|| {
        s.get(..2)
            .filter(|prefix| prefix.eq_ignore_ascii_case("CR"))
            .map(|_| s[2..].trim())
    });
    let mut negative = cr_amount.is_some();
    let mut s = cr_amount.unwrap_or(s);
    // Currency can precede an accounting sign, as in $(20.00) or $-20.00.
    let outer_currency = s
        .strip_prefix(['$', '€', '£', '¥'])
        .map(str::trim)
        .filter(|rest| rest.starts_with(['(', '-']));
    if let Some(rest) = outer_currency {
        s = rest;
    }
    if let Some(inner) = s.strip_prefix('(').and_then(|r| r.strip_suffix(')')) {
        if negative {
            return Err(bad());
        }
        negative = true;
        s = inner.trim();
    }
    if let Some(rest) = s.strip_prefix('-') {
        if negative {
            return Err(bad());
        }
        negative = true;
        s = rest.trim();
    }
    if outer_currency.is_none() {
        s = s.trim_start_matches(['$', '€', '£', '¥']).trim();
    }
    if !outer_usd {
        s = s.strip_suffix("USD").unwrap_or(s).trim();
    }
    if !negative && let Some(rest) = s.strip_suffix('-') {
        negative = true;
        s = rest.trim();
    }
    if s.is_empty() {
        return Err(bad());
    }
    let (whole, frac) = match s.split_once('.') {
        Some((w, f)) => (w, f),
        None => (s, ""),
    };
    if frac.len() > exp as usize || !frac.chars().all(|c| c.is_ascii_digit()) {
        return Err(bad());
    }
    // Exponent 0: a fraction of zeros ("5000.00") reads as the whole amount;
    // any non-zero fraction can't be represented and is refused.
    if exp == 0 && frac.chars().any(|ch| ch != '0') {
        return Err(bad());
    }
    // Thousands separators only between groups of three.
    let groups: Vec<&str> = whole.split(',').collect();
    let well_grouped = groups.len() == 1
        || (!groups[0].is_empty()
            && groups[0].len() <= 3
            && groups[1..].iter().all(|g| g.len() == 3));
    let digits: String = groups.concat();
    if !well_grouped || digits.is_empty() || !digits.chars().all(|c| c.is_ascii_digit()) {
        return Err(bad());
    }
    let whole: i64 = digits.parse().map_err(|_| bad())?;
    let scale: i64 = 10i64.pow(exp as u32);
    let frac_val: i64 = if exp == 0 || frac.is_empty() {
        0
    } else {
        let mut padded = frac.to_owned();
        while padded.len() < exp as usize {
            padded.push('0');
        }
        padded.parse().map_err(|_| bad())?
    };
    let cents = whole
        .checked_mul(scale)
        .and_then(|w| w.checked_add(frac_val))
        .ok_or_else(bad)?;
    Ok(if negative { -cents } else { cents })
}

/// Parses a credit memo amount as printed (`-20.00`, `(20.00)`, `($20.00)`,
/// `20.00-`, `20.00 CR`, or an unsigned `20.00` on a credit memo) into its
/// non-negative magnitude in cents. Returns `Ok(0)` for a zero total so checks
/// can distinguish zero from unreadable text.
pub fn parse_credit_amount(s: &str) -> Result<Cents, String> {
    parse_money(s).and_then(|c| {
        c.checked_abs()
            .ok_or_else(|| format!("\"{s}\" isn't an amount Payvy can read"))
    })
}

/// Credit magnitude in the given currency's minor units.
pub fn parse_credit_amount_for(currency: &str, s: &str) -> Result<Cents, String> {
    parse_money_for(currency, s).and_then(|v| {
        v.checked_abs()
            .ok_or_else(|| format!("\"{s}\" isn't an amount Payvy can read"))
    })
}

/// Unmatched credit draft stored on [`Draft`] when a reading contains credit
/// memo pages (standalone or bundled with a statement or invoices). Pair with
/// vendor matching (`with_vendor`, or [`credit_drafts`]) to build a
/// [`CreditDraft`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DraftCredit {
    pub credit_number: Option<String>,
    pub credit_date: Option<NaiveDate>,
    /// Positive credit magnitude in cents.
    pub amount_cents: Option<Cents>,
    /// Invoice number the credit memo names, when printed.
    pub names_invoice_number: Option<String>,
    /// Page numbers of the original file.
    #[serde(default)]
    pub pages: Vec<u32>,
}

impl DraftCredit {
    pub fn with_vendor<Id>(self, vendor: VendorMatch<Id>) -> CreditDraft<Id> {
        CreditDraft {
            vendor,
            credit_number: self.credit_number,
            credit_date: self.credit_date,
            amount_cents: self.amount_cents,
            names_invoice_number: self.names_invoice_number,
            pages: self.pages,
        }
    }
}

/// A suggested vendor credit built from a credit memo reading or one credit
/// group in a multi-page file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreditDraft<Id> {
    pub vendor: VendorMatch<Id>,
    pub credit_number: Option<String>,
    pub credit_date: Option<NaiveDate>,
    /// Positive credit magnitude in cents.
    pub amount_cents: Option<Cents>,
    /// Invoice number the credit memo names, when printed.
    pub names_invoice_number: Option<String>,
    /// Page numbers of the original file, in the document's order.
    #[serde(default)]
    pub pages: Vec<u32>,
}

/// Payvy's reading of [`Read`]: amounts in cents, dates parsed.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Draft {
    pub kind: Kind,
    pub vendor_name: Option<String>,
    pub vendor_email: Option<String>,
    pub account_number: Option<String>,
    pub invoice_number: Option<String>,
    pub invoice_date: Option<NaiveDate>,
    pub due_date: Option<NaiveDate>,
    pub currency: Option<String>,
    pub po_number: Option<String>,
    /// The vendor’s printed identifier for this service location.
    #[serde(default)]
    pub vendor_reference: Option<String>,
    #[serde(default)]
    pub service_address: Option<String>,
    pub subtotal_cents: Option<Cents>,
    pub tax_cents: Option<Cents>,
    pub total_cents: Option<Cents>,
    #[serde(default)]
    pub previous_balance_cents: Option<Cents>,
    #[serde(default)]
    pub payments_received_cents: Option<Cents>,
    #[serde(default)]
    pub amount_due_cents: Option<Cents>,
    pub lines: Vec<Line>,
    pub notes: Option<String>,
    /// Credit memos drafted from this reading (a standalone credit memo or
    /// credit memo pages bundled with a statement or invoices). Empty for
    /// plain invoices and statement-only files; older stored drafts don't have
    /// it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub credit_drafts: Vec<DraftCredit>,
}

/// One thing checked about a draft. A draft with every check passing can
/// become a bill as it stands; otherwise someone looks at the failures.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Check {
    pub check: String,
    pub ok: bool,
    pub detail: String,
}

fn check(out: &mut Vec<Check>, name: &str, ok: bool, detail: impl Into<String>) {
    out.push(Check {
        check: name.into(),
        ok,
        detail: detail.into(),
    });
}

fn clean(s: &Option<String>) -> Option<String> {
    s.as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn date(s: &Option<String>) -> Result<Option<NaiveDate>, String> {
    match clean(s) {
        None => Ok(None),
        Some(d) => NaiveDate::parse_from_str(&d, "%Y-%m-%d")
            .map(Some)
            .map_err(|_| format!("\"{d}\" isn't a YYYY-MM-DD date")),
    }
}

fn dollars(c: Cents) -> String {
    let sign = if c < 0 { "-" } else { "" };
    format!("{sign}${}.{:02}", c.abs() / 100, c.abs() % 100)
}

/// A classified page decides for itself. For unclassified pages, fall back to
/// the reading's invoice groups or its document kind (older, single-invoice readings).
pub fn has_visible_invoice(read: &Read, visible: &[u32], kinds: &[PageClassification]) -> bool {
    if visible.is_empty() {
        return read.kind == Kind::Invoice;
    }
    visible.iter().any(|page| {
        if let Some(classification) = kinds.iter().find(|c| c.page == *page) {
            return classification.kind == PageKind::Invoice;
        }
        read.kind == Kind::Invoice
            || read
                .invoices
                .iter()
                .flatten()
                .any(|g| g.pages.contains(&i64::from(*page)))
    })
}

/// Turns the model's answer into a draft and checks it against the visible arrangement.
pub fn interpret(read: &Read, pages: &[u32]) -> (Draft, Vec<Check>) {
    let (mut draft, mut checks) = interpret_invoice(read);
    let credit_pages = credit_pages(read, pages);
    draft.credit_drafts = credit_groups_for_drafts(read, pages, &credit_pages)
        .into_iter()
        .map(|group| DraftCredit {
            credit_number: group.credit_number,
            credit_date: date(&group.credit_date).ok().flatten(),
            amount_cents: group.amount_cents,
            names_invoice_number: group.names_invoice_number,
            pages: group.pages,
        })
        .collect();
    let kinds = page_kinds(read, pages).unwrap_or_default();
    let invoice_note = if has_visible_invoice(read, pages, &kinds) {
        ", not as part of this invoice"
    } else {
        ""
    };
    let details: Vec<_> = credit_pages
        .into_iter()
        .map(|page| {
            let credit = draft.credit_drafts.iter().find(|g| g.pages.contains(&page));
            let number = credit
                .and_then(|g| g.credit_number.as_ref())
                .map(|n| format!(" {n}"))
                .unwrap_or_default();
            let amount = credit
                .and_then(|g| g.amount_cents)
                .map(|c| format!(" for {}", dollars(c)))
                .unwrap_or_default();
            format!(
                "Page {page} is credit memo{number}{amount}: record it as a credit{invoice_note}."
            )
        })
        .collect();
    if !details.is_empty() {
        check(&mut checks, "credit_memo_pages", false, details.join(" "));
    }
    (draft, checks)
}

fn interpret_invoice(read: &Read) -> (Draft, Vec<Check>) {
    let mut checks = Vec::new();
    // The invoice's own currency drives how every printed amount is read.
    // Absent means USD, as before; an unknown code fails its check and the
    // amounts are still read as USD only so other checks can run.
    let raw_currency = clean(&read.currency).map(|v| v.to_uppercase());
    let currency = raw_currency
        .as_deref()
        .and_then(crate::currency::normalize)
        .unwrap_or_else(|| crate::currency::USD.to_owned());
    let parse_currency = currency.clone();
    let money = |name: &str, s: &Option<String>, checks: &mut Vec<Check>| -> Option<Cents> {
        let v = clean(s)?;
        parse_money_for(&parse_currency, &v)
            .map_err(|e| check(checks, &format!("{name}_readable"), false, e))
            .ok()
    };
    let subtotal = money("subtotal", &read.subtotal, &mut checks);
    let tax = money("tax", &read.tax, &mut checks);
    let total = money("total", &read.total, &mut checks);
    let previous_balance = money("previous_balance", &read.previous_balance, &mut checks);
    let payments_received = money("payments_received", &read.payments_received, &mut checks);
    let amount_due = money("amount_due", &read.amount_due, &mut checks);
    let mut lines = Vec::new();
    let mut lines_ok = true;
    for (i, l) in read.lines.iter().enumerate() {
        match parse_money_for(&currency, &l.amount) {
            Ok(c) => lines.push(Line {
                description: l.description.trim().to_owned(),
                amount_cents: c,
                account: None,
                quantity: l
                    .details
                    .as_ref()
                    .and_then(|d| d.quantity.clone())
                    .filter(|q| crate::invoice_evidence::quantity_micro(q).is_some()),
                unit: l.details.as_ref().and_then(|d| d.unit.clone()),
                unit_price_cents: l
                    .details
                    .as_ref()
                    .and_then(|d| d.unit_price.as_deref())
                    .and_then(|p| parse_money_for(&currency, p).ok()),
            }),
            Err(e) => {
                lines_ok = false;
                check(
                    &mut checks,
                    "lines_readable",
                    false,
                    format!("line {}: {e}", i + 1),
                );
            }
        }
    }
    let invoice_date = date(&read.invoice_date).unwrap_or_else(|e| {
        check(&mut checks, "invoice_date_readable", false, e);
        None
    });
    let due_date = date(&read.due_date).unwrap_or_else(|e| {
        check(&mut checks, "due_date_readable", false, e);
        None
    });
    let draft = Draft {
        kind: read.kind,
        vendor_name: clean(&read.vendor_name),
        vendor_email: clean(&read.vendor_email).map(|e| e.to_lowercase()),
        account_number: clean(&read.account_number),
        invoice_number: clean(&read.invoice_number),
        invoice_date,
        due_date,
        currency: raw_currency.clone(),
        po_number: clean(&read.po_number),
        vendor_reference: clean(&read.vendor_reference),
        service_address: clean(&read.service_address),
        subtotal_cents: subtotal,
        tax_cents: tax,
        total_cents: total,
        previous_balance_cents: previous_balance,
        payments_received_cents: payments_received,
        amount_due_cents: amount_due,
        lines,
        notes: clean(&read.notes),
        credit_drafts: Vec::new(),
    };

    let kind_name = serde_json::to_value(draft.kind)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_default();
    check(
        &mut checks,
        "is_invoice",
        draft.kind == Kind::Invoice,
        match draft.kind {
            Kind::Invoice => "an invoice".to_owned(),
            Kind::Other => "this doesn't read as an invoice".to_owned(),
            _ => format!(
                "this reads as a {}, not an invoice to pay",
                kind_name.replace('_', " ")
            ),
        },
    );
    match draft.total_cents {
        Some(t) if t > 0 => check(&mut checks, "total", true, dollars(t)),
        Some(t) => check(
            &mut checks,
            "total",
            false,
            format!("the total is {}", dollars(t)),
        ),
        None if read.total.is_none() => check(&mut checks, "total", false, "no total found"),
        None => {}
    }
    check(
        &mut checks,
        "invoice_number",
        draft
            .invoice_number
            .as_deref()
            .is_some_and(|n| !invoice_key(n).is_empty()),
        draft
            .invoice_number
            .clone()
            .unwrap_or_else(|| "no invoice number found".into()),
    );
    match (draft.invoice_date, &read.invoice_date) {
        (Some(d), _) => check(&mut checks, "invoice_date", true, d.to_string()),
        (None, None) => check(&mut checks, "invoice_date", false, "no invoice date found"),
        (None, Some(_)) => {}
    }
    if let (Some(inv), Some(due)) = (draft.invoice_date, draft.due_date) {
        check(
            &mut checks,
            "due_after_invoice",
            due >= inv,
            if due >= inv {
                format!("due {due}")
            } else {
                format!("due {due} is before the invoice date {inv}")
            },
        );
    }
    match draft.currency.as_deref() {
        None => check(
            &mut checks,
            "currency",
            true,
            "USD (not printed; read as USD)",
        ),
        Some(c) if crate::currency::is_valid(c) => {
            check(&mut checks, "currency", true, c.to_owned())
        }
        Some(c) => check(
            &mut checks,
            "currency",
            false,
            format!("{c:?} isn't an ISO 4217 currency code Payvy knows"),
        ),
    }
    if let (Some(t), true) = (draft.total_cents, lines_ok) {
        let sum: Cents = draft.lines.iter().map(|l| l.amount_cents).sum();
        let tax = draft.tax_cents.unwrap_or(0);
        if draft.lines.is_empty() {
            check(&mut checks, "lines_add_up", true, "no line items read");
        } else if sum == t || sum + tax == t {
            check(
                &mut checks,
                "lines_add_up",
                true,
                format!("lines {}", dollars(sum)),
            );
        } else {
            let with_tax = if tax != 0 {
                format!(" plus {} tax", dollars(tax))
            } else {
                String::new()
            };
            check(
                &mut checks,
                "lines_add_up",
                false,
                format!(
                    "the lines add up to {}{with_tax}, but the total is {}",
                    dollars(sum),
                    dollars(t)
                ),
            );
        }
    }
    if let (Some(s), Some(x), Some(t)) = (draft.subtotal_cents, draft.tax_cents, draft.total_cents)
    {
        check(
            &mut checks,
            "subtotal_plus_tax",
            s + x == t,
            format!(
                "{} + {} tax {} {}",
                dollars(s),
                dollars(x),
                if s + x == t { "=" } else { "≠" },
                dollars(t)
            ),
        );
    }
    match (
        draft.previous_balance_cents,
        draft.payments_received_cents,
        draft.total_cents,
        draft.amount_due_cents,
    ) {
        (Some(prev), payments, Some(t), Some(due)) => {
            let paid = payments.map(i64::abs).unwrap_or(0);
            let carried = prev.checked_sub(paid);
            let expected = carried.and_then(|c| c.checked_add(t));
            let ok = expected == Some(due);
            let detail = if ok {
                let c = carried.unwrap_or(0);
                if c == 0 {
                    if paid > 0 {
                        format!(
                            "Previous balance of {} was cleared by {} in payments; this invoice is the {} due",
                            dollars(prev),
                            dollars(paid),
                            dollars(due)
                        )
                    } else {
                        format!(
                            "No balance carried from earlier invoices; this invoice is the {} due",
                            dollars(due)
                        )
                    }
                } else if c < 0 {
                    if paid > 0 {
                        format!(
                            "Carries a {} credit from earlier invoices ({} previous less {} payments); this invoice is {} leaving {} due",
                            dollars(c.abs()),
                            dollars(prev),
                            dollars(paid),
                            dollars(t),
                            dollars(due)
                        )
                    } else {
                        format!(
                            "Carries a {} credit from earlier invoices; this invoice is {} leaving {} due",
                            dollars(c.abs()),
                            dollars(t),
                            dollars(due)
                        )
                    }
                } else if paid > 0 {
                    format!(
                        "Carries {} from earlier invoices ({} previous less {} payments); this invoice is {} of the {} due",
                        dollars(c),
                        dollars(prev),
                        dollars(paid),
                        dollars(t),
                        dollars(due)
                    )
                } else {
                    format!(
                        "Carries {} from earlier invoices; this invoice is {} of the {} due",
                        dollars(c),
                        dollars(t),
                        dollars(due)
                    )
                }
            } else {
                let payment_part = if let Some(p) = payments {
                    format!(" less payments {}", dollars(p.abs()))
                } else {
                    String::new()
                };
                let sum_part = expected
                    .map(|e| format!(" is {}, not", dollars(e)))
                    .unwrap_or_else(|| " does not equal".into());
                format!(
                    "The printed amounts do not add up: previous balance {}{payment_part} plus this invoice {}{sum_part} the {} due",
                    dollars(prev),
                    dollars(t),
                    dollars(due)
                )
            };
            check(&mut checks, "balance_adds_up", ok, detail);
        }
        (None, _, Some(t), Some(due)) if due != t => {
            check(
                &mut checks,
                "balance_adds_up",
                false,
                format!(
                    "The printed amount due ({}) differs from this invoice's total ({}) with no previous balance printed",
                    dollars(due),
                    dollars(t)
                ),
            );
        }
        _ => {}
    }
    (draft, checks)
}

/// Net balance carried from earlier invoices: `previous_balance` less
/// `payments_received` (always treated as a reduction), when a previous
/// balance was printed.
pub fn carried_balance_cents(draft: &Draft) -> Option<Cents> {
    let prev = draft.previous_balance_cents?;
    let paid = draft.payments_received_cents.map(i64::abs).unwrap_or(0);
    prev.checked_sub(paid)
}

/// One open bill from earlier than this invoice, for explaining a carried balance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenBillRef {
    pub id: String,
    pub invoice_number: String,
    pub amount_cents: Cents,
    #[serde(default = "default_usd_currency")]
    pub currency: String,
}

fn default_usd_currency() -> String {
    "USD".into()
}

/// Advisory notice comparing a printed carried balance against the vendor's
/// open bills in Payvy dated before this invoice. Blocks nothing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CarriedBalanceNotice {
    pub carried_cents: Cents,
    pub open_before_cents: Cents,
    pub explained: bool,
    pub bills: Vec<OpenBillRef>,
    pub detail: String,
}

/// Compares a draft's carried balance with the vendor's other open bills
/// dated before this invoice. Returns `None` when nothing is carried.
pub fn carried_balance_notice(
    draft: &Draft,
    open_before: Vec<OpenBillRef>,
) -> Option<CarriedBalanceNotice> {
    let carried_cents = carried_balance_cents(draft).filter(|&c| c > 0)?;
    // Only bills in the draft's own currency can explain its carried balance.
    let draft_currency = draft
        .currency
        .as_deref()
        .and_then(crate::currency::normalize)
        .unwrap_or_else(|| "USD".into());
    let open_before: Vec<OpenBillRef> = open_before
        .into_iter()
        .filter(|b| b.currency == draft_currency)
        .collect();
    let open_before_cents: Cents = open_before.iter().map(|b| b.amount_cents).sum();
    let explained = open_before_cents == carried_cents;
    let detail = if explained {
        let names = match open_before.as_slice() {
            [a] => format!("bill {}", a.invoice_number),
            [a, b] => format!("bills {} and {}", a.invoice_number, b.invoice_number),
            [a, b, c] => format!(
                "bills {}, {} and {}",
                a.invoice_number, b.invoice_number, c.invoice_number
            ),
            [a, b, c, rest @ ..] => format!(
                "bills {}, {}, {} and {} more",
                a.invoice_number,
                b.invoice_number,
                c.invoice_number,
                rest.len()
            ),
            [] => String::new(),
        };
        format!("The {} carried forward is {names}", dollars(carried_cents))
    } else {
        format!(
            "This invoice carries {} from earlier invoices; Payvy has {} open for this vendor before this date.",
            dollars(carried_cents),
            dollars(open_before_cents)
        )
    };
    Some(CarriedBalanceNotice {
        carried_cents,
        open_before_cents,
        explained,
        bills: open_before,
        detail,
    })
}

/// The lines a bill can carry: positive, adding up to the total, with tax
/// as its own line. None when the draft's lines can't satisfy that (a
/// discount line, or lines that don't add up); the bill is then entered
/// without lines.
pub fn bill_lines(draft: &Draft) -> Option<Vec<Line>> {
    let total = draft.total_cents?;
    if draft.lines.is_empty() || draft.lines.iter().any(|l| l.amount_cents <= 0) {
        return None;
    }
    let sum: Cents = draft.lines.iter().map(|l| l.amount_cents).sum();
    let mut lines = draft.lines.clone();
    match draft.tax_cents {
        _ if sum == total => {}
        Some(tax) if tax > 0 && sum + tax == total => lines.push(Line::amount("Tax".into(), tax)),
        _ => return None,
    }
    Some(lines)
}

// ── Vendor matching ─────────────────────────────────────────────────────────

/// A vendor already on file, for matching.
#[derive(Debug, Clone)]
pub struct Candidate<Id> {
    pub id: Id,
    pub name: String,
    pub email: Option<String>,
    pub account_numbers: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Confidence {
    /// The name matches.
    Medium,
    /// An account number or the email domain matches.
    High,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum VendorMatch<Id> {
    Matched {
        vendor_id: Id,
        name: String,
        confidence: Confidence,
        reasons: Vec<String>,
    },
    /// More than one vendor fits equally well; a person picks.
    Ambiguous { vendor_ids: Vec<Id> },
    /// No vendor on file fits; this is probably a new one, or markers/accounts
    /// conflicted (explained in `reason`).
    NoMatch {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
}

impl<Id> VendorMatch<Id> {
    pub fn no_match() -> Self {
        Self::NoMatch { reason: None }
    }
}

/// Mail providers anyone can sign up to: sharing one says nothing about
/// being the same business.
const SHARED_DOMAINS: &[&str] = &[
    "gmail.com",
    "googlemail.com",
    "yahoo.com",
    "outlook.com",
    "hotmail.com",
    "live.com",
    "icloud.com",
    "me.com",
    "aol.com",
    "proton.me",
    "protonmail.com",
    "msn.com",
    "comcast.net",
];

/// An email's domain, unless it is a shared mailbox provider (gmail.com and
/// the like), which says nothing about who the sender works for.
pub fn business_domain(email: &str) -> Option<String> {
    domain(email)
}

fn domain(email: &str) -> Option<String> {
    let d = email
        .rsplit_once('@')?
        .1
        .trim()
        .trim_end_matches('>')
        .to_lowercase();
    (!d.is_empty() && !SHARED_DOMAINS.contains(&d.as_str())).then_some(d)
}

fn name_words(name: &str) -> Vec<String> {
    let mut words: Vec<String> = name
        .to_lowercase()
        .replace('&', " and ")
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_owned)
        .collect();
    if words.first().is_some_and(|w| w == "the") {
        words.remove(0);
    }
    words
}

/// A business name compared loosely: case, punctuation and the legal
/// suffix don't matter, so "King Environmental, LLC" is "king environmental".
pub fn name_key(name: &str) -> String {
    name_key_words(name).join(" ")
}

fn name_key_words(name: &str) -> Vec<String> {
    const SUFFIXES: &[&str] = &[
        "inc",
        "incorporated",
        "llc",
        "l l c",
        "ltd",
        "limited",
        "co",
        "corp",
        "corporation",
        "company",
        "lp",
        "llp",
        "pllc",
        "pc",
    ];
    let mut words = name_words(name);
    while words.len() > 1 && words.last().is_some_and(|w| SUFFIXES.contains(&w.as_str())) {
        words.pop();
    }
    words
}

/// A whole business name at the start of the printed name can suggest a
/// vendor for a person to choose. This is deliberately outside match_vendor.
pub fn suggests_existing_vendor(printed: &str, existing: &str) -> bool {
    let printed = printed.trim();
    let existing_words = name_key_words(existing);
    if existing_words.is_empty() {
        return false;
    }
    if existing_words.len() >= 2 && name_words(printed).starts_with(&existing_words) {
        return true;
    }
    [
        printed.rsplit_once(" - "),
        printed.rsplit_once(','),
        printed.strip_suffix(')').and_then(|s| s.rsplit_once('(')),
    ]
    .into_iter()
    .flatten()
    .any(|(base, suffix)| !suffix.trim().is_empty() && name_key_words(base) == existing_words)
}

impl<Id> Candidate<Id> {
    /// Compare the account exactly as the extraction matcher does.
    pub fn has_account_key(&self, key: &str) -> bool {
        !key.is_empty() && self.account_numbers.iter().any(|n| invoice_key(n) == key)
    }
}

/// Finds the vendor a draft is from. `sender` is the address the document
/// was emailed from, when it came by email. `markers` are the company's live
/// vendor markers and `page_text` is the document's normalized page text (each
/// page normalized via `invoice_evidence::normalized` and joined by `"\n"`).
pub fn match_vendor<Id: Clone + PartialEq>(
    draft: &Draft,
    sender: Option<&str>,
    candidates: &[Candidate<Id>],
    markers: &[crate::vendor_markers::Marker<Id>],
    page_text: Option<&str>,
) -> VendorMatch<Id> {
    let account = draft
        .account_number
        .as_deref()
        .map(invoice_key)
        .filter(|k| !k.is_empty());
    let domains: Vec<String> = [draft.vendor_email.as_deref(), sender]
        .into_iter()
        .flatten()
        .filter_map(domain)
        .collect();
    let name = draft
        .vendor_name
        .as_deref()
        .map(name_key)
        .filter(|k| !k.is_empty());
    let printed_name_key = draft
        .vendor_name
        .as_deref()
        .map(crate::vendor_markers::marker_key)
        .filter(|k| !k.is_empty());
    let normalized_pages: Option<String> = page_text.map(|t| {
        t.split('\n')
            .map(crate::invoice_evidence::normalized)
            .filter(|p| !p.is_empty())
            .collect::<Vec<_>>()
            .join("\n")
    });

    // Find every live marker that matches a candidate (either as a whole phrase
    // in the page text or equal to the read vendor_name's normalized key).
    let mut marker_hits: Vec<(&Candidate<Id>, Vec<&crate::vendor_markers::Marker<Id>>)> =
        Vec::new();
    for c in candidates {
        let matched_for_vendor: Vec<&crate::vendor_markers::Marker<Id>> = markers
            .iter()
            .filter(|m| {
                m.vendor_id == c.id
                    && !m.key.is_empty()
                    && (printed_name_key.as_deref() == Some(m.key.as_str())
                        || normalized_pages.as_deref().is_some_and(|t| {
                            crate::vendor_markers::contains_whole_phrase(t, &m.key)
                        }))
            })
            .collect();
        if !matched_for_vendor.is_empty() {
            marker_hits.push((c, matched_for_vendor));
        }
    }

    // Markers for two or more different vendors: never guess, report a conflict naming them.
    if marker_hits.len() >= 2 {
        let parts: Vec<String> = marker_hits
            .iter()
            .map(|(c, ms)| format!("'{}' ({})", ms[0].quote, c.name))
            .collect();
        return VendorMatch::NoMatch {
            reason: Some(format!(
                "markers for multiple vendors found on this invoice: {}; pick one",
                join_names(&parts)
            )),
        };
    }

    // Account-number matches never get overridden by a marker for a different vendor.
    if let Some((marker_vendor, ms)) = marker_hits.first()
        && let Some(a) = &account
    {
        let conflicting_accounts: Vec<&Candidate<Id>> = candidates
            .iter()
            .filter(|c| c.has_account_key(a) && c.id != marker_vendor.id)
            .collect();
        if !conflicting_accounts.is_empty() {
            let acct_names: Vec<String> = conflicting_accounts
                .iter()
                .map(|c| c.name.clone())
                .collect();
            return VendorMatch::NoMatch {
                reason: Some(format!(
                    "account number {} is on file for {}, but marker '{}' is remembered for {}; pick one",
                    draft.account_number.as_deref().unwrap_or_default(),
                    join_names(&acct_names),
                    ms[0].quote,
                    marker_vendor.name
                )),
            };
        }
    }

    // A remembered phrase never outranks another vendor's own name printed as
    // the vendor: that is a conflict for a person, not a match.
    if let Some((marker_vendor, ms)) = marker_hits.first()
        && let Some(n) = &name
        && let Some(named) = candidates
            .iter()
            .find(|c| c.id != marker_vendor.id && *n == name_key(&c.name))
    {
        return VendorMatch::NoMatch {
            reason: Some(format!(
                "the invoice names {}, but marker '{}' is remembered for {}; pick one",
                named.name, ms[0].quote, marker_vendor.name
            )),
        };
    }

    let mut best: Vec<(Confidence, &Candidate<Id>, Vec<String>)> = Vec::new();
    for c in candidates {
        let mut reasons = Vec::new();
        let mut confidence = None;
        if let Some(a) = &account
            && c.has_account_key(a)
        {
            reasons.push(format!(
                "account number {} is on file for {}",
                draft.account_number.as_deref().unwrap_or_default(),
                c.name
            ));
            confidence = Some(Confidence::High);
        }
        if let Some((_, ms)) = marker_hits.iter().find(|(mc, _)| mc.id == c.id) {
            for m in ms {
                reasons.push(format!("printed '{}', remembered for {}", m.quote, c.name));
            }
            confidence = Some(Confidence::High);
        }
        if let Some(d) = c.email.as_deref().and_then(domain)
            && domains.contains(&d)
        {
            reasons.push(format!("email from {d}, the domain on file for {}", c.name));
            confidence = Some(Confidence::High);
        }
        if name.as_deref().is_some_and(|n| n == name_key(&c.name)) {
            reasons.push(format!("the name matches {}", c.name));
            confidence = confidence.or(Some(Confidence::Medium));
        }
        if let Some(conf) = confidence {
            best.push((conf, c, reasons));
        }
    }
    let Some(top) = best.iter().map(|(c, _, _)| *c).max() else {
        return VendorMatch::no_match();
    };
    let mut top: Vec<_> = best.into_iter().filter(|(c, _, _)| *c == top).collect();
    if top.len() > 1 {
        // An account number beats an email domain: a vendor with several
        // entities on one domain still has one account number per entity.
        if let Some(a) = &account {
            top.retain(|(_, c, _)| c.has_account_key(a));
        }
    }
    match top.len() {
        1 => {
            let (confidence, c, reasons) = top.remove(0);
            VendorMatch::Matched {
                vendor_id: c.id.clone(),
                name: c.name.clone(),
                confidence,
                reasons,
            }
        }
        0 => VendorMatch::no_match(),
        _ => VendorMatch::Ambiguous {
            vendor_ids: top.into_iter().map(|(_, c, _)| c.id.clone()).collect(),
        },
    }
}

fn join_names(parts: &[String]) -> String {
    match parts {
        [] => String::new(),
        [only] => only.clone(),
        [a, b] => format!("{a} and {b}"),
        [head @ .., last] => format!("{}, and {last}", head.join(", ")),
    }
}

// ── Credit memos ────────────────────────────────────────────────────────────

fn standalone_credit(read: &Read) -> bool {
    read.kind == Kind::CreditMemo && read.invoices.as_deref().unwrap_or_default().is_empty()
}

fn credit_pages(read: &Read, pages: &[u32]) -> Vec<u32> {
    page_kinds(read, pages)
        .unwrap_or_default()
        .into_iter()
        .filter(|c| c.kind == PageKind::CreditMemo)
        .map(|c| c.page)
        .collect()
}

fn credit_groups_for_drafts(
    read: &Read,
    pages: &[u32],
    credit_pages: &[u32],
) -> Vec<SuggestedCredit> {
    let Ok(mut groups) = validated_credit_groups(read, pages, credit_pages) else {
        return Vec::new();
    };
    let standalone = standalone_credit(read);
    if groups.is_empty() {
        let draft_pages = if credit_pages.is_empty() {
            if !standalone || !read.page_kinds.as_deref().unwrap_or_default().is_empty() {
                return groups;
            }
            pages
        } else {
            credit_pages
        };
        groups.push(SuggestedCredit {
            pages: draft_pages.to_vec(),
            credit_number: None,
            credit_date: None,
            total: None,
            amount_cents: None,
            names_invoice_number: None,
        });
    }
    if standalone && let [group] = &mut groups[..] {
        group.credit_number = group
            .credit_number
            .take()
            .or_else(|| clean(&read.invoice_number));
        group.credit_date = group
            .credit_date
            .take()
            .or_else(|| clean(&read.invoice_date));
        if group.total.is_none() {
            group.total = clean(&read.total);
            let cur = clean(&read.currency)
                .and_then(|v| crate::currency::normalize(&v))
                .unwrap_or_else(|| crate::currency::USD.to_owned());
            group.amount_cents = group
                .total
                .as_deref()
                .and_then(|t| parse_credit_amount_for(&cur, t).ok())
                .filter(|&v| v > 0);
        }
    }
    groups
}

pub fn vendor_check<Id>(vendor_name: Option<&str>, matched: &VendorMatch<Id>) -> Check {
    let (ok, detail) = match matched {
        VendorMatch::Matched { reasons, .. } => (true, reasons.join("; ")),
        VendorMatch::Ambiguous { vendor_ids } => (
            false,
            format!(
                "{} vendors on file fit equally well; pick one",
                vendor_ids.len()
            ),
        ),
        VendorMatch::NoMatch { reason: Some(r) } => (false, r.clone()),
        VendorMatch::NoMatch { reason: None } => (
            false,
            match vendor_name {
                Some(n) => format!("no vendor on file matches {n}; create it with vendor.create"),
                None => "no vendor name found".into(),
            },
        ),
    };
    Check {
        check: "vendor".into(),
        ok,
        detail,
    }
}

fn credit_lines_check(read: &Read, parsed_total: Option<Cents>) -> Option<Check> {
    if read.lines.is_empty() {
        return None;
    }
    let cur = clean(&read.currency)
        .and_then(|v| crate::currency::normalize(&v))
        .unwrap_or_else(|| crate::currency::USD.to_owned());
    let mut sum: Cents = 0;
    for (i, l) in read.lines.iter().enumerate() {
        match parse_money_for(&cur, &l.amount) {
            Ok(c) => {
                sum = match sum.checked_add(c) {
                    Some(next) => next,
                    None => {
                        return Some(Check {
                            check: "lines_add_up".into(),
                            ok: false,
                            detail: format!("line {}: amount overflow", i + 1),
                        });
                    }
                };
            }
            Err(e) => {
                return Some(Check {
                    check: "lines_add_up".into(),
                    ok: false,
                    detail: format!("line {}: {e}", i + 1),
                });
            }
        }
    }
    let m = parsed_total?;
    let tax = clean(&read.tax)
        .and_then(|t| parse_money_for(&cur, &t).ok())
        .unwrap_or(0);
    let neg_m = -m;
    let matches_direct = sum == m || sum == neg_m;
    let matches_with_tax = tax != 0
        && (sum.checked_add(tax) == Some(m)
            || sum.checked_add(tax) == Some(neg_m)
            || (sum < 0 && tax > 0 && sum.checked_sub(tax) == Some(neg_m))
            || (sum > 0 && tax < 0 && sum.checked_sub(tax) == Some(m)));
    if matches_direct || matches_with_tax {
        Some(Check {
            check: "lines_add_up".into(),
            ok: true,
            detail: format!("lines {}", dollars(sum.abs())),
        })
    } else {
        let with_tax = if tax != 0 {
            format!(" plus {} tax", dollars(tax))
        } else {
            String::new()
        };
        Some(Check {
            check: "lines_add_up".into(),
            ok: false,
            detail: format!(
                "the lines add up to {}{with_tax}, but the credit total is {}",
                dollars(sum),
                dollars(m)
            ),
        })
    }
}

struct CreditInput<'a> {
    read: &'a Read,
    is_credit_memo: bool,
    is_credit_detail: String,
    credit_number: Option<String>,
    credit_date_raw: Option<String>,
    total_raw: Option<String>,
    names_invoice_number: Option<String>,
    pages: Vec<u32>,
    check_lines: bool,
}

fn build_credit_draft<Id>(
    input: CreditInput<'_>,
    vendor: VendorMatch<Id>,
) -> (CreditDraft<Id>, Vec<Check>) {
    let mut checks = Vec::new();
    check(
        &mut checks,
        "is_credit_memo",
        input.is_credit_memo,
        input.is_credit_detail,
    );

    let credit_currency = clean(&input.read.currency)
        .and_then(|v| crate::currency::normalize(&v))
        .unwrap_or_else(|| crate::currency::USD.to_owned());
    let mut parsed_total: Option<Cents> = None;
    let amount_cents = match input.total_raw.as_deref() {
        None => {
            check(&mut checks, "total", false, "no credit total found");
            None
        }
        Some(raw) => match parse_credit_amount_for(&credit_currency, raw) {
            Ok(c) if c > 0 => {
                parsed_total = Some(c);
                check(&mut checks, "total", true, dollars(c));
                Some(c)
            }
            Ok(_) => {
                parsed_total = Some(0);
                check(&mut checks, "total", false, "the total is $0.00");
                None
            }
            Err(e) => {
                check(&mut checks, "total", false, e);
                None
            }
        },
    };

    check(
        &mut checks,
        "credit_number",
        input
            .credit_number
            .as_deref()
            .is_some_and(|n| !invoice_key(n).is_empty()),
        input
            .credit_number
            .clone()
            .unwrap_or_else(|| "no credit number found".into()),
    );

    let credit_date = match date(&input.credit_date_raw) {
        Ok(Some(d)) => {
            check(&mut checks, "credit_date", true, d.to_string());
            Some(d)
        }
        Ok(None) => {
            check(&mut checks, "credit_date", false, "no credit date found");
            None
        }
        Err(e) => {
            check(&mut checks, "credit_date", false, e);
            None
        }
    };

    checks.push(vendor_check(
        clean(&input.read.vendor_name).as_deref(),
        &vendor,
    ));

    if let Some(c) = clean(&input.read.currency).map(|c| c.to_uppercase())
        && c != "USD"
    {
        check(
            &mut checks,
            "currency",
            false,
            format!("in {c}; Payvy handles US dollars only so far"),
        );
    }

    if input.check_lines
        && let Some(line_check) = credit_lines_check(input.read, parsed_total)
    {
        checks.push(line_check);
    }

    let draft = CreditDraft {
        vendor,
        credit_number: input.credit_number,
        credit_date,
        amount_cents,
        names_invoice_number: input.names_invoice_number,
        pages: input.pages,
    };
    (draft, checks)
}

/// Builds a [`CreditDraft`] and its checks from a standalone reading whose
/// `kind` is `credit_memo`, matching the vendor identically to invoices.
pub fn credit_from_read<Id: Clone + PartialEq>(
    read: &Read,
    pages: &[u32],
    sender: Option<&str>,
    candidates: &[Candidate<Id>],
) -> (CreditDraft<Id>, Vec<Check>) {
    let (draft, _) = interpret_invoice(read);
    let vendor = match_vendor(&draft, sender, candidates, &[], None);
    credit_from_read_with_vendor(read, pages, vendor)
}

/// Builds a [`CreditDraft`] and its checks from a reading whose `kind` is
/// `credit_memo`, using an already-computed [`VendorMatch`].
pub fn credit_from_read_with_vendor<Id: Clone + PartialEq>(
    read: &Read,
    pages: &[u32],
    vendor: VendorMatch<Id>,
) -> (CreditDraft<Id>, Vec<Check>) {
    let groups = credit_groups_for_drafts(read, pages, &credit_pages(read, pages));
    let group = match groups.as_slice() {
        [group] => Some(group),
        _ => None,
    };
    let kind_name = serde_json::to_value(read.kind)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_default();
    let is_credit_detail = match read.kind {
        Kind::CreditMemo if group.is_none() || !standalone_credit(read) => {
            "this reading does not identify one standalone credit memo".to_owned()
        }
        Kind::CreditMemo => "a credit memo".to_owned(),
        Kind::Other => "this doesn't read as a credit memo".to_owned(),
        _ => format!(
            "this reads as a {}, not a credit memo",
            kind_name.replace('_', " ")
        ),
    };
    build_credit_draft(
        CreditInput {
            read,
            is_credit_memo: standalone_credit(read) && group.is_some(),
            is_credit_detail,
            credit_number: group
                .and_then(|g| g.credit_number.clone())
                .or_else(|| clean(&read.invoice_number)),
            credit_date_raw: group
                .and_then(|g| g.credit_date.clone())
                .or_else(|| clean(&read.invoice_date)),
            total_raw: group
                .and_then(|g| g.total.clone())
                .or_else(|| clean(&read.total)),
            names_invoice_number: group.and_then(|g| g.names_invoice_number.clone()),
            pages: group.map(|g| g.pages.clone()).unwrap_or_default(),
            check_lines: true,
        },
        vendor,
    )
}

/// Builds a [`CreditDraft`] and its checks from one accepted credit memo
/// group (`SuggestedCredit`), matching the vendor identically to invoices.
pub fn credit_from_group<Id: Clone + PartialEq>(
    read: &Read,
    group: &SuggestedCredit,
    sender: Option<&str>,
    candidates: &[Candidate<Id>],
) -> (CreditDraft<Id>, Vec<Check>) {
    let (draft, _) = interpret_invoice(read);
    let vendor = match_vendor(&draft, sender, candidates, &[], None);
    credit_from_group_with_vendor(read, group, vendor)
}

/// Builds a [`CreditDraft`] and its checks from one accepted credit memo
/// group (`SuggestedCredit`), using an already-computed [`VendorMatch`].
pub fn credit_from_group_with_vendor<Id: Clone + PartialEq>(
    read: &Read,
    group: &SuggestedCredit,
    vendor: VendorMatch<Id>,
) -> (CreditDraft<Id>, Vec<Check>) {
    let sole_standalone =
        standalone_credit(read) && read.credit_memos.as_deref().map_or(0, |g| g.len()) <= 1;
    let is_credit_detail = if group.pages.is_empty() {
        "a credit memo".to_owned()
    } else {
        format!(
            "credit memo on {}",
            crate::pages::describe_pages(&group.pages)
        )
    };
    build_credit_draft(
        CreditInput {
            read,
            is_credit_memo: true,
            is_credit_detail,
            credit_number: if sole_standalone {
                group
                    .credit_number
                    .clone()
                    .or_else(|| clean(&read.invoice_number))
            } else {
                group.credit_number.clone()
            },
            credit_date_raw: if sole_standalone {
                group
                    .credit_date
                    .clone()
                    .or_else(|| clean(&read.invoice_date))
            } else {
                group.credit_date.clone()
            },
            total_raw: if sole_standalone {
                group.total.clone().or_else(|| clean(&read.total))
            } else {
                group.total.clone()
            },
            names_invoice_number: group.names_invoice_number.clone(),
            pages: group.pages.clone(),
            check_lines: sole_standalone,
        },
        vendor,
    )
}

/// Builds every suggested [`CreditDraft`] and its checks from a reading:
/// - when `credit_memos(read, pages)` finds accepted groups, one per group;
/// - for a standalone credit memo without page kinds, one from its top-level fields;
/// - else when `page_kinds` tags `credit_memo` pages without a group, one
///   incomplete draft for those pages so the credit is not missed;
/// - otherwise (plain invoice or statement-only file), empty.
pub fn credit_drafts<Id: Clone + PartialEq>(
    read: &Read,
    pages: &[u32],
    sender: Option<&str>,
    candidates: &[Candidate<Id>],
) -> Vec<(CreditDraft<Id>, Vec<Check>)> {
    let (draft, _) = interpret_invoice(read);
    let vendor = match_vendor(&draft, sender, candidates, &[], None);
    credit_drafts_with_vendor(read, pages, &vendor)
}

/// Same as [`credit_drafts`], using an already-computed [`VendorMatch`].
pub fn credit_drafts_with_vendor<Id: Clone + PartialEq>(
    read: &Read,
    pages: &[u32],
    vendor: &VendorMatch<Id>,
) -> Vec<(CreditDraft<Id>, Vec<Check>)> {
    credit_groups_for_drafts(read, pages, &credit_pages(read, pages))
        .iter()
        .map(|g| credit_from_group_with_vendor(read, g, vendor.clone()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &str) -> Option<String> {
        Some(v.into())
    }

    fn invoice() -> Read {
        Read {
            kind: Kind::Invoice,
            vendor_name: s("King Environmental, LLC"),
            vendor_email: s("AR@KingEnv.com"),
            account_number: s("004417"),
            invoice_number: s("189727"),
            invoice_date: s("2026-11-01"),
            due_date: s("2026-12-01"),
            currency: s("USD"),
            subtotal: s("425.00"),
            tax: s("34.00"),
            total: s("$459.00"),
            lines: vec![
                ReadLine {
                    details: None,
                    description: "30 yd roll-off haul".into(),
                    amount: "300.00".into(),
                },
                ReadLine {
                    details: None,
                    description: "Disposal, 2.5 tons".into(),
                    amount: "125.00".into(),
                },
            ],
            ..Read::default()
        }
    }

    #[test]
    fn money_is_read_exactly_or_not_at_all() {
        assert_eq!(parse_money("1,234.56"), Ok(123_456));
        assert_eq!(parse_money("$1,234.5"), Ok(123_450));
        assert_eq!(parse_money("12"), Ok(1_200));
        assert_eq!(parse_money("-12.00"), Ok(-1_200));
        assert_eq!(parse_money("444.36-"), Ok(-44_436));
        assert_eq!(parse_money("$444.36-"), Ok(-44_436));
        assert_eq!(parse_money("(12.00)"), Ok(-1_200));
        assert!(parse_money("-444.36-").is_err());
        assert_eq!(parse_money("$ 0.99 USD"), Ok(99));
        assert_eq!(parse_money("1,000,000.00"), Ok(100_000_000));
        assert!(parse_money("12.345").is_err());
        assert!(parse_money("1.234,56").is_err());
        assert!(parse_money("12,34.00").is_err());
        assert!(parse_money("about 40").is_err());
        assert!(parse_money("").is_err());
        assert!(parse_money("99999999999999999999").is_err());
    }

    #[test]
    fn the_service_address_is_carried_and_old_answers_lack_it() {
        let mut read = invoice();
        read.service_address = s("  8932 Beverlywood St  ");
        let (draft, _) = interpret(&read, &[1]);
        assert_eq!(
            draft.service_address.as_deref(),
            Some("8932 Beverlywood St")
        );
        let old: Read = serde_json::from_value(json!({
            "kind": "invoice", "vendor_name": null, "vendor_email": null, "vendor_address": null,
            "account_number": null, "invoice_number": null, "invoice_date": null, "due_date": null,
            "terms": null, "currency": null, "po_number": null, "subtotal": null, "tax": null,
            "total": null, "lines": [], "notes": null
        }))
        .unwrap();
        assert_eq!(old.service_address, None);
        assert!(
            schema()["required"]
                .as_array()
                .unwrap()
                .contains(&json!("service_address"))
        );
    }

    #[test]
    fn a_clean_invoice_passes_every_check() {
        let (draft, checks) = interpret(&invoice(), &[1]);
        assert!(checks.iter().all(|c| c.ok), "{checks:#?}");
        assert_eq!(draft.total_cents, Some(45_900));
        assert_eq!(draft.vendor_email.as_deref(), Some("ar@kingenv.com"));
        let lines = bill_lines(&draft).unwrap();
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[2].description, "Tax");
        assert_eq!(lines.iter().map(|l| l.amount_cents).sum::<i64>(), 45_900);
    }

    #[test]
    fn disagreeing_numbers_fail_their_checks() {
        let mut r = invoice();
        r.total = s("495.00");
        r.due_date = s("2026-10-01");
        r.kind = Kind::Statement;
        let (draft, checks) = interpret(&r, &[1]);
        let failed: Vec<&str> = checks
            .iter()
            .filter(|c| !c.ok)
            .map(|c| c.check.as_str())
            .collect();
        assert_eq!(
            failed,
            [
                "is_invoice",
                "due_after_invoice",
                "lines_add_up",
                "subtotal_plus_tax"
            ]
        );
        assert_eq!(bill_lines(&draft), None);

        let mut r = invoice();
        r.total = s("about $460");
        r.invoice_number = None;
        r.lines[0].amount = "3OO.00".into();
        let (_, checks) = interpret(&r, &[1]);
        let failed: Vec<&str> = checks
            .iter()
            .filter(|c| !c.ok)
            .map(|c| c.check.as_str())
            .collect();
        assert_eq!(
            failed,
            ["total_readable", "lines_readable", "invoice_number"]
        );
    }

    #[test]
    fn discount_lines_keep_the_bill_but_not_its_lines() {
        let mut r = invoice();
        r.tax = None;
        r.subtotal = None;
        r.total = s("400.00");
        r.lines.push(ReadLine {
            details: None,
            description: "Loyalty discount".into(),
            amount: "-25.00".into(),
        });
        let (draft, checks) = interpret(&r, &[1]);
        assert!(checks.iter().all(|c| c.ok), "{checks:#?}");
        assert_eq!(bill_lines(&draft), None);
    }

    #[test]
    fn several_invoices_are_accepted_only_on_distinct_existing_pages() {
        let inv = |pages: &[i64], n: &str, t: &str| ReadInvoice {
            pages: pages.to_vec(),
            invoice_number: s(n),
            total: s(t),
        };
        let mut r = invoice();
        // One invoice, or none listed: nothing to split.
        assert_eq!(invoices(&r, &[1, 2, 3]), Ok(vec![]));
        r.invoices = Some(vec![inv(&[1, 2, 3], "85273", "8,034.89")]);
        assert_eq!(invoices(&r, &[1, 2, 3]), Ok(vec![]));
        assert_eq!(invoices_check(&invoices(&r, &[1, 2, 3])), None);

        r.invoices = Some(vec![
            inv(&[3, 1, 2], "85273", "8,034.89"),
            inv(&[4, 5], "85274", "1,200.00"),
        ]);
        let found = invoices(&r, &[1, 2, 3, 4, 5, 6]).unwrap();
        assert_eq!(found[0].pages, [1, 2, 3], "in the document's order");
        assert_eq!(found[0].total_cents, Some(803_489));
        assert_eq!(found[1].invoice_number.as_deref(), Some("85274"));
        let c = invoices_check(&Ok(found)).unwrap();
        assert!(!c.ok);
        assert_eq!(
            c.detail,
            "this file holds 2 invoices: invoice 85273 on pages 1–3; invoice 85274 on pages 4–5"
        );
        // The document's own order, after it was rearranged.
        let found = invoices(&r, &[5, 4, 3, 2, 1]).unwrap();
        assert_eq!(found[1].pages, [5, 4]);

        for (groups, why) in [
            (
                vec![inv(&[1, 2], "a", "1"), inv(&[2, 3], "b", "1")],
                "page 2 is in more than one",
            ),
            (
                vec![inv(&[1], "a", "1"), inv(&[9], "b", "1")],
                "page 9 isn't",
            ),
            (
                vec![inv(&[1], "a", "1"), inv(&[-1], "b", "1")],
                "page -1 isn't",
            ),
            (
                vec![inv(&[1], "a", "1"), inv(&[], "b", "1")],
                "invoice 2 has no pages",
            ),
        ] {
            r.invoices = Some(groups);
            let e = invoices(&r, &[1, 2, 3]).unwrap_err();
            assert!(e.contains(why), "{why}: {e}");
            assert!(!invoices_check(&Err(e)).unwrap().ok);
        }
        // A page split off into another document isn't this one's.
        r.invoices = Some(vec![inv(&[1], "a", "1"), inv(&[2], "b", "1")]);
        assert!(invoices(&r, &[1, 3]).is_err());
    }

    #[test]
    fn answers_without_invoices_still_parse() {
        let r: Read =
            serde_json::from_value(json!({ "kind": "invoice", "total": "1.00" })).unwrap();
        assert_eq!(r.invoices, None);
        let r: Read =
            serde_json::from_value(json!({ "kind": "invoice", "invoices": null })).unwrap();
        assert_eq!(r.invoices, None);
        let r: Read = serde_json::from_value(
            json!({ "kind": "invoice", "invoices": [{ "pages": [1], "invoice_number": null, "total": null }] }),
        )
        .unwrap();
        assert_eq!(r.invoices.unwrap()[0].pages, [1]);
    }

    #[test]
    fn the_schema_is_strict_everywhere() {
        let v = schema();
        let props = v["properties"].as_object().unwrap();
        assert_eq!(v["required"].as_array().unwrap().len(), props.len());
        assert_eq!(v["additionalProperties"], false);
        assert_eq!(
            v["properties"]["lines"]["items"]["additionalProperties"],
            false
        );
        let invoice = &v["properties"]["invoices"]["items"];
        assert_eq!(invoice["additionalProperties"], false);
        assert_eq!(
            invoice["required"].as_array().unwrap().len(),
            invoice["properties"].as_object().unwrap().len()
        );
        // Every field of Read is in the schema, and a full answer parses.
        let filled: serde_json::Map<String, Value> = props
            .keys()
            .map(|k| (k.clone(), Value::Null))
            .chain([
                ("kind".into(), json!("invoice")),
                ("lines".into(), json!([])),
            ])
            .collect();
        let read: Read = serde_json::from_value(Value::Object(filled)).unwrap();
        let back = serde_json::to_value(&read).unwrap();
        assert_eq!(back.as_object().unwrap().len(), props.len());
    }

    #[test]
    fn v2_schema_is_strict_and_null_lines_remain_unreadable() {
        fn strict(v: &Value) {
            if v["type"] == "object" {
                assert_eq!(v["additionalProperties"], false);
                assert_eq!(
                    v["required"].as_array().unwrap().len(),
                    v["properties"].as_object().unwrap().len()
                );
            }
            if let Some(map) = v.as_object() {
                for value in map.values() {
                    strict(value);
                }
            }
            if let Some(items) = v.as_array() {
                for item in items {
                    strict(item);
                }
            }
        }
        strict(&schema_v2());
        let row: ReadLine =
            serde_json::from_value(json!({"description":null,"amount":null})).unwrap();
        assert!(row.description.is_empty());
        assert!(parse_money(&row.amount).is_err());
        assert_eq!(parse_money("0.00"), Ok(0));
    }

    fn vendors() -> Vec<Candidate<u32>> {
        vec![
            Candidate {
                id: 1,
                name: "King Environmental".into(),
                email: s("billing@kingenv.com"),
                account_numbers: vec![],
            },
            Candidate {
                id: 2,
                name: "Acme Supply Co.".into(),
                email: s("acme.supply@gmail.com"),
                account_numbers: vec!["4417".into()],
            },
            Candidate {
                id: 3,
                name: "Acme Supply".into(),
                email: None,
                account_numbers: vec![],
            },
        ]
    }

    #[test]
    fn vendors_match_by_account_then_domain_then_name() {
        let (mut draft, _) = interpret(&invoice(), &[1]);
        // Account number 004417 is Acme's; the email domain is King's. Both
        // are strong, so the account number decides.
        match match_vendor(&draft, None, &vendors(), &[], None) {
            VendorMatch::Matched {
                vendor_id,
                confidence,
                ..
            } => {
                assert_eq!((vendor_id, confidence), (2, Confidence::High))
            }
            other => panic!("{other:?}"),
        }
        draft.account_number = None;
        assert!(matches!(
            match_vendor(&draft, None, &vendors(), &[], None),
            VendorMatch::Matched {
                vendor_id: 1,
                confidence: Confidence::High,
                ..
            }
        ));
        // A shared mail provider proves nothing; the name alone is medium.
        draft.vendor_email = s("someone@gmail.com");
        assert!(matches!(
            match_vendor(&draft, Some("acme.supply@gmail.com"), &vendors(), &[], None),
            VendorMatch::Matched {
                vendor_id: 1,
                confidence: Confidence::Medium,
                ..
            }
        ));
        draft.vendor_name = s("ACME SUPPLY, INC.");
        assert_eq!(
            match_vendor(&draft, None, &vendors(), &[], None),
            VendorMatch::Ambiguous {
                vendor_ids: vec![2, 3]
            }
        );
        draft.vendor_name = s("Unknown Hauling");
        assert_eq!(
            match_vendor(&draft, None, &vendors(), &[], None),
            VendorMatch::no_match()
        );
    }

    #[test]
    fn vendor_markers_match_high_and_report_conflicts() {
        use crate::vendor_markers::{Marker, marker_key};

        let candidates = vec![
            Candidate {
                id: 1,
                name: "Northwind Dumpsters".into(),
                email: None,
                account_numbers: vec![],
            },
            Candidate {
                id: 2,
                name: "Desert Hauling".into(),
                email: None,
                account_numbers: vec!["DH-9001".into()],
            },
        ];
        let nw_marker = Marker {
            vendor_id: 1,
            quote: "NW Dumpsters LLC".into(),
            key: marker_key("NW Dumpsters LLC"),
        };
        let dh_marker = Marker {
            vendor_id: 2,
            quote: "Desert Dispatch".into(),
            key: marker_key("Desert Dispatch"),
        };

        // 1. Marker found in normalized page text -> High confidence with exact reason.
        let mut draft = Draft::default();
        let m = match_vendor(
            &draft,
            None,
            &candidates,
            std::slice::from_ref(&nw_marker),
            Some("remit to: nw dumpsters llc, po box 12"),
        );
        assert_eq!(
            m,
            VendorMatch::Matched {
                vendor_id: 1,
                name: "Northwind Dumpsters".into(),
                confidence: Confidence::High,
                reasons: vec![
                    "printed 'NW Dumpsters LLC', remembered for Northwind Dumpsters".into()
                ],
            }
        );

        // 2. Marker matching read vendor_name's key even without page text -> High confidence.
        draft.vendor_name = s("NW Dumpsters LLC");
        let m = match_vendor(
            &draft,
            None,
            &candidates,
            std::slice::from_ref(&nw_marker),
            None,
        );
        assert!(matches!(
            m,
            VendorMatch::Matched {
                vendor_id: 1,
                confidence: Confidence::High,
                ..
            }
        ));

        // 3. Partial word does not match as a whole phrase.
        draft.vendor_name = None;
        let short_marker = Marker {
            vendor_id: 1,
            quote: "North".into(),
            key: marker_key("North"),
        };
        assert_eq!(
            match_vendor(
                &draft,
                None,
                &candidates,
                &[short_marker],
                Some("northwest dumpsters")
            ),
            VendorMatch::no_match()
        );

        // 4. Markers for two different vendors -> NoMatch naming both in check detail.
        let m = match_vendor(
            &draft,
            None,
            &candidates,
            &[nw_marker.clone(), dh_marker],
            Some("nw dumpsters llc / desert dispatch"),
        );
        match &m {
            VendorMatch::NoMatch { reason: Some(r) } => {
                assert!(r.contains("Northwind Dumpsters"), "{r}");
                assert!(r.contains("Desert Hauling"), "{r}");
            }
            other => panic!("expected NoMatch with conflict reason, got {other:?}"),
        }
        let check = vendor_check(None, &m);
        assert!(!check.ok);
        assert!(check.detail.contains("Northwind Dumpsters"));
        assert!(check.detail.contains("Desert Hauling"));

        // 5. Marker conflicting with an account number for a different vendor -> NoMatch with reason.
        draft.account_number = s("DH-9001");
        let m = match_vendor(
            &draft,
            None,
            &candidates,
            std::slice::from_ref(&nw_marker),
            Some("remit to nw dumpsters llc"),
        );
        match &m {
            VendorMatch::NoMatch { reason: Some(r) } => {
                assert!(r.contains("DH-9001"), "{r}");
                assert!(r.contains("Desert Hauling"), "{r}");
                assert!(r.contains("Northwind Dumpsters"), "{r}");
            }
            other => panic!("expected NoMatch conflict with account, got {other:?}"),
        }

        // 5b. Marker for one vendor while the invoice prints another vendor's own name.
        draft.account_number = None;
        draft.vendor_name = s("Desert Hauling");
        let m = match_vendor(
            &draft,
            None,
            &candidates,
            std::slice::from_ref(&nw_marker),
            Some("desert hauling, subcontracted via nw dumpsters llc"),
        );
        match &m {
            VendorMatch::NoMatch { reason: Some(r) } => {
                assert!(r.contains("names Desert Hauling"), "{r}");
                assert!(r.contains("Northwind Dumpsters"), "{r}");
            }
            other => panic!("expected NoMatch conflict with printed name, got {other:?}"),
        }
        draft.vendor_name = None;

        // 6. Legacy JSON {"result":"no_match"} still deserializes cleanly.
        let legacy: VendorMatch<u32> =
            serde_json::from_value(serde_json::json!({"result": "no_match"})).unwrap();
        assert_eq!(legacy, VendorMatch::no_match());
        assert_eq!(
            serde_json::to_value(&legacy).unwrap(),
            serde_json::json!({"result": "no_match"})
        );
    }

    #[test]
    fn vendor_suggestions_require_the_whole_existing_name() {
        for printed in [
            "Wren Hollow - Depot",
            "The Wren Hollow, North",
            "WREN HOLLOW (West)",
            "Wren Hollow East Branch",
            "Wren Hollow LLC - West",
            "Wren-Hollow, LLC",
        ] {
            assert!(
                suggests_existing_vendor(printed, "Wren Hollow"),
                "{printed}"
            );
        }
        for printed in [
            "Wren Meadow - Depot",
            "Wren Holloway, West",
            "Wren",
            "West Wren Hollow",
            "",
        ] {
            assert!(
                !suggests_existing_vendor(printed, "Wren Hollow"),
                "{printed}"
            );
        }
        assert!(suggests_existing_vendor(
            "Wren Hollow LLC (West)",
            "Wren Hollow Co."
        ));
        assert!(!suggests_existing_vendor("Wren Supply - West", "Wren Co."));
        assert!(!suggests_existing_vendor("Wren Hollow", "---"));
        assert!(!suggests_existing_vendor("United Rentals", "United"));
        assert!(!suggests_existing_vendor("ABC Supply Co", "ABC"));
        assert!(suggests_existing_vendor(
            "Wren Hollow East Branch",
            "Wren Hollow LLC"
        ));
        for printed in ["United - East", "United, East", "United (East)"] {
            assert!(suggests_existing_vendor(printed, "United"), "{printed}");
        }
    }

    #[test]
    fn name_keys_drop_case_punctuation_and_suffixes() {
        assert_eq!(name_key("King Environmental, LLC"), "king environmental");
        assert_eq!(name_key("The Home Depot"), "home depot");
        assert_eq!(name_key("Smith & Sons Co."), "smith and sons");
        assert_eq!(name_key("Co"), "co");
    }

    fn monthly_invoice() -> Read {
        Read {
            kind: Kind::Invoice,
            vendor_name: s("Acme Supply"),
            invoice_number: s("190412"),
            invoice_date: s("2026-12-01"),
            due_date: s("2026-12-31"),
            currency: s("USD"),
            previous_balance: s("$111.09"),
            total: s("$111.09"),
            amount_due: s("$222.18"),
            lines: vec![ReadLine {
                details: None,
                description: "Monthly service, Dec 2026".into(),
                amount: "111.09".into(),
            }],
            ..Read::default()
        }
    }

    #[test]
    fn carried_balance_adds_up_and_drafts_this_invoices_charges() {
        let (draft, checks) = interpret(&monthly_invoice(), &[1]);
        assert!(checks.iter().all(|c| c.ok), "{checks:#?}");
        assert_eq!(draft.total_cents, Some(11_109));
        assert_eq!(draft.previous_balance_cents, Some(11_109));
        assert_eq!(draft.payments_received_cents, None);
        assert_eq!(draft.amount_due_cents, Some(22_218));
        assert_eq!(carried_balance_cents(&draft), Some(11_109));
        let bal = checks
            .iter()
            .find(|c| c.check == "balance_adds_up")
            .expect("balance_adds_up check");
        assert!(bal.ok);
        assert_eq!(
            bal.detail,
            "Carries $111.09 from earlier invoices; this invoice is $111.09 of the $222.18 due"
        );
    }

    #[test]
    fn payment_received_clears_previous_balance_signed_or_unsigned() {
        for payment in ["444.36-", "-444.36", "(444.36)", "444.36"] {
            let mut r = monthly_invoice();
            r.previous_balance = s("$444.36");
            r.payments_received = s(payment);
            r.total = s("$111.09");
            r.amount_due = s("$111.09");
            let (draft, checks) = interpret(&r, &[1]);
            assert!(checks.iter().all(|c| c.ok), "{payment}: {checks:#?}");
            assert_eq!(draft.total_cents, Some(11_109));
            assert_eq!(carried_balance_cents(&draft), Some(0));
            assert_eq!(carried_balance_notice(&draft, vec![]), None);
            let bal = checks
                .iter()
                .find(|c| c.check == "balance_adds_up")
                .expect("balance_adds_up check");
            assert!(bal.ok, "{payment}: {bal:?}");
            assert!(
                bal.detail.contains("$444.36") && bal.detail.contains("$111.09"),
                "{payment}: {}",
                bal.detail
            );
        }
    }

    #[test]
    fn carried_balance_amounts_that_do_not_add_up_fail_and_name_them() {
        let mut r = monthly_invoice();
        r.amount_due = s("$300.00");
        let (_, checks) = interpret(&r, &[1]);
        let bal = checks
            .iter()
            .find(|c| c.check == "balance_adds_up")
            .expect("balance_adds_up check");
        assert!(!bal.ok);
        assert!(bal.detail.contains("$111.09"), "{}", bal.detail);
        assert!(bal.detail.contains("$222.18"), "{}", bal.detail);
        assert!(bal.detail.contains("$300.00"), "{}", bal.detail);

        // Payments printed positively still reduce; adding instead of subtracting fails.
        let mut r2 = monthly_invoice();
        r2.previous_balance = s("444.36");
        r2.payments_received = s("100.00");
        r2.total = s("111.09");
        r2.amount_due = s("655.45");
        let (_, checks2) = interpret(&r2, &[1]);
        let bal2 = checks2
            .iter()
            .find(|c| c.check == "balance_adds_up")
            .expect("balance_adds_up check");
        assert!(!bal2.ok);
        assert!(bal2.detail.contains("$444.36"), "{}", bal2.detail);
        assert!(bal2.detail.contains("$100.00"), "{}", bal2.detail);
        assert!(bal2.detail.contains("$655.45"), "{}", bal2.detail);
    }

    #[test]
    fn model_putting_amount_due_in_total_fails_lines_check() {
        let mut r = monthly_invoice();
        r.total = s("$222.18");
        let (draft, checks) = interpret(&r, &[1]);
        // Payvy never silently swaps total and amount_due.
        assert_eq!(draft.total_cents, Some(22_218));
        let lines = checks
            .iter()
            .find(|c| c.check == "lines_add_up")
            .expect("lines_add_up check");
        assert!(!lines.ok, "expected lines_add_up to fail: {checks:#?}");
        assert_eq!(bill_lines(&draft), None);
    }

    #[test]
    fn amount_due_differs_from_total_without_previous_balance_fails() {
        let mut r = monthly_invoice();
        r.previous_balance = None;
        r.payments_received = None;
        r.total = s("$111.09");
        r.amount_due = s("$222.18");
        let (_, checks) = interpret(&r, &[1]);
        let bal = checks
            .iter()
            .find(|c| c.check == "balance_adds_up")
            .expect("balance_adds_up check");
        assert!(!bal.ok);
        assert!(bal.detail.contains("$222.18"), "{}", bal.detail);
        assert!(bal.detail.contains("$111.09"), "{}", bal.detail);
    }

    #[test]
    fn old_answer_without_balance_fields_gives_identical_draft_and_checks() {
        let old: Read = serde_json::from_value(json!({
            "kind": "invoice",
            "vendor_name": "King Environmental, LLC",
            "vendor_email": "AR@KingEnv.com",
            "vendor_address": null,
            "account_number": "004417",
            "invoice_number": "189727",
            "invoice_date": "2026-11-01",
            "due_date": "2026-12-01",
            "terms": null,
            "currency": "USD",
            "po_number": null,
            "subtotal": "425.00",
            "tax": "34.00",
            "total": "$459.00",
            "lines": [
                { "description": "30 yd roll-off haul", "amount": "300.00" },
                { "description": "Disposal, 2.5 tons", "amount": "125.00" }
            ],
            "notes": null
        }))
        .unwrap();
        assert_eq!(old.previous_balance, None);
        assert_eq!(old.payments_received, None);
        assert_eq!(old.amount_due, None);
        let (old_draft, old_checks) = interpret(&old, &[1]);
        let (cur_draft, cur_checks) = interpret(&invoice(), &[1]);
        assert_eq!(old_draft, cur_draft);
        assert_eq!(old_checks, cur_checks);
        assert!(!old_checks.iter().any(|c| c.check == "balance_adds_up"));
    }

    #[test]
    fn both_schemas_require_nullable_balance_fields() {
        for (label, s) in [("v1", schema()), ("v2", schema_v2())] {
            let required = s["required"].as_array().unwrap();
            let props = s["properties"].as_object().unwrap();
            for field in ["previous_balance", "payments_received", "amount_due"] {
                assert!(
                    required.contains(&json!(field)),
                    "{label} missing {field} in required"
                );
                let any_of = props[field]["anyOf"].as_array().unwrap();
                assert!(
                    any_of.contains(&json!({"type": "string"}))
                        && any_of.contains(&json!({"type": "null"})),
                    "{label} {field} is not nullable string: {}",
                    props[field]
                );
            }
        }
    }

    #[test]
    fn carried_balance_notice_explains_or_flags_open_bills() {
        let (mut draft, _) = interpret(&monthly_invoice(), &[1]);
        let b = |n: &str, c: i64| OpenBillRef {
            id: n.into(),
            invoice_number: n.into(),
            amount_cents: c,
            currency: "USD".into(),
        };
        let one = carried_balance_notice(&draft, vec![b("189900", 11_109)]).unwrap();
        assert!(one.explained);
        assert_eq!(one.detail, "The $111.09 carried forward is bill 189900");

        draft.previous_balance_cents = Some(44_436);
        let four = carried_balance_notice(
            &draft,
            vec![
                b("101", 11_109),
                b("102", 11_109),
                b("103", 11_109),
                b("104", 11_109),
            ],
        )
        .unwrap();
        assert!(four.explained);
        assert_eq!(
            four.detail,
            "The $444.36 carried forward is bills 101, 102, 103 and 1 more"
        );

        draft.previous_balance_cents = Some(33_327);
        let mismatch = carried_balance_notice(&draft, vec![b("101", 11_109)]).unwrap();
        assert!(!mismatch.explained);
        assert_eq!(
            mismatch.detail,
            "This invoice carries $333.27 from earlier invoices; Payvy has $111.09 open for this vendor before this date."
        );
    }

    #[test]
    fn payments_exceeding_previous_balance_worded_as_credit_carried_forward() {
        let mut r = monthly_invoice();
        r.previous_balance = s("100.00");
        r.payments_received = s("105.00");
        r.total = s("111.09");
        r.amount_due = s("106.09");
        let (draft, checks) = interpret(&r, &[1]);
        assert!(checks.iter().all(|c| c.ok), "{checks:#?}");
        assert_eq!(draft.total_cents, Some(11_109));
        assert_eq!(carried_balance_cents(&draft), Some(-500));
        assert_eq!(carried_balance_notice(&draft, vec![]), None);
        let bal = checks
            .iter()
            .find(|c| c.check == "balance_adds_up")
            .expect("balance_adds_up check");
        assert!(bal.ok);
        assert_eq!(
            bal.detail,
            "Carries a $5.00 credit from earlier invoices ($100.00 previous less $105.00 payments); this invoice is $111.09 leaving $106.09 due"
        );
    }

    #[test]
    fn page_kinds_validator_checks_membership_and_uniqueness() {
        let mut r = invoice();
        // Absent or empty parses cleanly as empty.
        assert_eq!(page_kinds(&r, &[1, 2, 3]), Ok(vec![]));
        r.page_kinds = Some(vec![]);
        assert_eq!(page_kinds(&r, &[1, 2, 3]), Ok(vec![]));

        // Valid subset, returned in the document's page order.
        r.page_kinds = Some(vec![
            ReadPageKind {
                page: 3,
                kind: PageKind::Invoice,
            },
            ReadPageKind {
                page: 1,
                kind: PageKind::Statement,
            },
        ]);
        assert_eq!(
            page_kinds(&r, &[1, 2, 3]),
            Ok(vec![
                PageClassification {
                    page: 1,
                    kind: PageKind::Statement
                },
                PageClassification {
                    page: 3,
                    kind: PageKind::Invoice
                },
            ])
        );

        // Out-of-range, zero/negative, or page not in document rejected.
        r.page_kinds = Some(vec![ReadPageKind {
            page: 4,
            kind: PageKind::Statement,
        }]);
        assert!(page_kinds(&r, &[1, 2, 3]).is_err());

        r.page_kinds = Some(vec![ReadPageKind {
            page: 0,
            kind: PageKind::Statement,
        }]);
        assert!(page_kinds(&r, &[1, 2, 3]).is_err());

        r.page_kinds = Some(vec![ReadPageKind {
            page: -1,
            kind: PageKind::Statement,
        }]);
        assert!(page_kinds(&r, &[1, 2, 3]).is_err());

        // Duplicate page rejected.
        r.page_kinds = Some(vec![
            ReadPageKind {
                page: 1,
                kind: PageKind::Statement,
            },
            ReadPageKind {
                page: 1,
                kind: PageKind::Invoice,
            },
        ]);
        assert!(page_kinds(&r, &[1, 2, 3]).is_err());

        // Rule kind parsing enforces never invoice, never other.
        assert_eq!(
            PageKind::parse_rule_kind("statement"),
            Ok(PageKind::Statement)
        );
        assert_eq!(
            PageKind::parse_rule_kind("remittance"),
            Ok(PageKind::Remittance)
        );
        assert_eq!(PageKind::parse_rule_kind("terms"), Ok(PageKind::Terms));
        assert_eq!(PageKind::parse_rule_kind("cover"), Ok(PageKind::Cover));
        assert!(PageKind::parse_rule_kind("invoice").is_err());
        assert!(PageKind::parse_rule_kind("other").is_err());
        assert!(PageKind::parse_rule_kind("bogus").is_err());
    }

    #[test]
    fn invoices_drops_groups_made_only_of_non_invoice_pages() {
        let mut r = invoice();
        r.page_kinds = Some(vec![
            ReadPageKind {
                page: 1,
                kind: PageKind::Statement,
            },
            ReadPageKind {
                page: 2,
                kind: PageKind::Statement,
            },
            ReadPageKind {
                page: 3,
                kind: PageKind::Invoice,
            },
        ]);
        r.invoices = Some(vec![
            ReadInvoice {
                pages: vec![1, 2],
                invoice_number: None,
                total: s("1,222.25"),
            },
            ReadInvoice {
                pages: vec![3],
                invoice_number: s("3896099"),
                total: s("99.00"),
            },
        ]);
        // Dropping the statement-only group leaves one invoice, so empty.
        assert_eq!(invoices(&r, &[1, 2, 3]), Ok(vec![]));

        // Two real invoices plus a statement group: only the two invoices remain.
        r.page_kinds = Some(vec![
            ReadPageKind {
                page: 1,
                kind: PageKind::Statement,
            },
            ReadPageKind {
                page: 2,
                kind: PageKind::Invoice,
            },
            ReadPageKind {
                page: 3,
                kind: PageKind::Invoice,
            },
        ]);
        r.invoices = Some(vec![
            ReadInvoice {
                pages: vec![1],
                invoice_number: None,
                total: s("500.00"),
            },
            ReadInvoice {
                pages: vec![2],
                invoice_number: s("INV-1"),
                total: s("200.00"),
            },
            ReadInvoice {
                pages: vec![3],
                invoice_number: s("INV-2"),
                total: s("300.00"),
            },
        ]);
        let found = invoices(&r, &[1, 2, 3]).unwrap();
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].pages, vec![2]);
        assert_eq!(found[1].pages, vec![3]);

        // A group mixing a statement and an invoice page is kept (not solely non-invoice).
        r.invoices = Some(vec![
            ReadInvoice {
                pages: vec![1, 2],
                invoice_number: s("INV-1"),
                total: s("200.00"),
            },
            ReadInvoice {
                pages: vec![3],
                invoice_number: s("INV-2"),
                total: s("300.00"),
            },
        ]);
        let found = invoices(&r, &[1, 2, 3]).unwrap();
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].pages, vec![1, 2]);
    }

    #[test]
    fn pages_to_hide_by_rules_covers_full_decision_table() {
        use crate::pages::PageRef;
        let p = |page: u32, hidden: bool| PageRef {
            source: None,
            page,
            rotation: 0,
            hidden,
        };
        let k = |page: u32, kind: PageKind| PageClassification { page, kind };
        let arr3 = vec![p(1, false), p(2, false), p(3, false)];
        let kinds3 = vec![
            k(1, PageKind::Statement),
            k(2, PageKind::Statement),
            k(3, PageKind::Invoice),
        ];

        // No rule -> None.
        assert_eq!(pages_to_hide_by_rules(&arr3, &kinds3, &[], &[], &[]), None);

        // Rule with no matching pages -> None.
        assert_eq!(
            pages_to_hide_by_rules(&arr3, &kinds3, &[PageKind::Terms], &[], &[]),
            None
        );

        // Disallowed rule kinds (invoice, other) are ignored.
        assert_eq!(
            pages_to_hide_by_rules(
                &arr3,
                &kinds3,
                &[PageKind::Invoice, PageKind::Other],
                &[],
                &[]
            ),
            None
        );

        // Happy path: statement rule hides pages 1 and 2, leaves invoice page 3.
        let decision =
            pages_to_hide_by_rules(&arr3, &kinds3, &[PageKind::Statement], &[], &[]).unwrap();
        assert_eq!(decision.pages, vec![1, 2]);

        // Would leave no visible invoice page (all statement pages) -> None.
        let only_statements = vec![
            k(1, PageKind::Statement),
            k(2, PageKind::Statement),
            k(3, PageKind::Other),
        ];
        assert_eq!(
            pages_to_hide_by_rules(&arr3, &only_statements, &[PageKind::Statement], &[], &[]),
            None
        );

        // Invoice page already hidden -> hiding statement pages leaves no visible invoice -> None.
        let inv_hidden = vec![p(1, false), p(2, false), p(3, true)];
        assert_eq!(
            pages_to_hide_by_rules(&inv_hidden, &kinds3, &[PageKind::Statement], &[], &[]),
            None
        );

        // Page in a suggested invoice group -> None.
        let groups = vec![Suggested {
            pages: vec![2, 3],
            invoice_number: s("INV-1"),
            total: s("99.00"),
            total_cents: Some(9_900),
        }];
        assert_eq!(
            pages_to_hide_by_rules(&arr3, &kinds3, &[PageKind::Statement], &groups, &[]),
            None
        );

        // Restored by a person: excluded from candidates; other candidates still hidden.
        let decision =
            pages_to_hide_by_rules(&arr3, &kinds3, &[PageKind::Statement], &[], &[1]).unwrap();
        assert_eq!(decision.pages, vec![2]);

        // All candidates restored -> None.
        assert_eq!(
            pages_to_hide_by_rules(&arr3, &kinds3, &[PageKind::Statement], &[], &[1, 2]),
            None
        );

        // Several kinds: statement + terms, with terms page restored -> statement still hidden.
        let arr4 = vec![p(1, false), p(2, false), p(3, false), p(4, false)];
        let kinds4 = vec![
            k(1, PageKind::Statement),
            k(2, PageKind::Invoice),
            k(3, PageKind::Terms),
            k(4, PageKind::Cover),
        ];
        let decision = pages_to_hide_by_rules(
            &arr4,
            &kinds4,
            &[PageKind::Statement, PageKind::Terms, PageKind::Cover],
            &[],
            &[3],
        )
        .unwrap();
        assert_eq!(decision.pages, vec![1, 4]);
        assert_eq!(
            decision.by_page,
            vec![k(1, PageKind::Statement), k(4, PageKind::Cover)]
        );
    }

    fn credit_memo_read() -> Read {
        Read {
            kind: Kind::CreditMemo,
            vendor_name: s("Amber Thistle Supply"),
            vendor_email: s("accounts@amber-thistle.example"),
            account_number: s("004417"),
            invoice_number: s("CM-4410"),
            invoice_date: s("2026-11-03"),
            currency: s("USD"),
            total: s("(35.00)"),
            lines: vec![ReadLine {
                details: None,
                description: "Pricing adjustment".into(),
                amount: "-35.00".into(),
            }],
            page_kinds: Some(vec![ReadPageKind {
                page: 1,
                kind: PageKind::CreditMemo,
            }]),
            credit_memos: Some(vec![ReadCreditMemo {
                pages: vec![1],
                credit_number: s("CM-4410"),
                credit_date: s("2026-11-03"),
                total: s("(35.00)"),
                names_invoice_number: s("INV-9921"),
            }]),
            ..Read::default()
        }
    }

    #[test]
    fn credit_amount_parsing_handles_all_credit_forms_and_invoices_still_refuse_negatives() {
        for form in [
            "-20.00",
            "-$20.00",
            "$-20.00",
            "20.00-",
            "$20.00-",
            "(20.00)",
            "($20.00)",
            "$(20.00)",
            "20.00 CR",
            "$20.00 CR",
            "20.00CR",
            "20.00 cr",
            "20.00 USD CR",
            "20.00 CR USD",
        ] {
            assert_eq!(parse_money(form), Ok(-2_000), "parse_money({form:?})");
            assert_eq!(
                parse_credit_amount(form),
                Ok(2_000),
                "parse_credit_amount({form:?})"
            );
            // Invoices still refuse negative totals as a bill amount.
            let mut inv = invoice();
            inv.total = s(form);
            let (draft, checks) = interpret(&inv, &[1]);
            assert_eq!(draft.total_cents, Some(-2_000), "{form}");
            let total_check = checks.iter().find(|c| c.check == "total").unwrap();
            assert!(!total_check.ok, "invoice must refuse {form:?}: {checks:#?}");
        }

        // Unsigned positive figure on a credit memo is taken as its magnitude.
        assert_eq!(parse_credit_amount("20.00"), Ok(2_000));
        assert_eq!(parse_credit_amount("$20.00"), Ok(2_000));
        assert_eq!(parse_credit_amount("1,234.56 CR"), Ok(123_456));

        // Zero forms parse to 0 so the total check can fail cleanly.
        for zero in ["0.00", "-0.00", "(0.00)", "($0.00)", "0.00 CR"] {
            assert_eq!(parse_credit_amount(zero), Ok(0), "{zero}");
        }

        // Reject double markers and garbage.
        for bad in ["-20.00 CR", "(20.00) CR", "(-20.00)", "CR", "about 20", ""] {
            assert!(parse_money(bad).is_err(), "parse_money({bad:?})");
            assert!(
                parse_credit_amount(bad).is_err(),
                "parse_credit_amount({bad:?})"
            );
        }
    }

    #[test]
    fn printed_money_preserves_invoice_formats_and_refuses_conflicting_signs() {
        for (printed, cents) in [
            ("$$12", Some(1200)),
            ("12.00 USD USD", None),
            ("(-12.00)", None),
            ("$($12.00)", None),
            ("CR 20.00", Some(-2000)),
            ("(12.00) USD", Some(-1200)),
        ] {
            assert_eq!(parse_money(printed).ok(), cents, "{printed}");
        }
    }

    #[test]
    fn a_credit_group_cannot_claim_an_unclassified_invoice() {
        let mut read: Read = serde_json::from_value(json!({
            "kind": "invoice", "lines": [], "total": "50.00",
            "invoices": [{"pages":[1]}, {"pages":[2]}],
            "credit_memos": [{"pages":[2], "total":"(5.00)"}]
        }))
        .unwrap();
        for kinds in [
            None,
            Some(vec![ReadPageKind {
                page: 1,
                kind: PageKind::Invoice,
            }]),
            Some(vec![
                ReadPageKind {
                    page: 2,
                    kind: PageKind::CreditMemo,
                },
                ReadPageKind {
                    page: 99,
                    kind: PageKind::CreditMemo,
                },
            ]),
        ] {
            read.page_kinds = kinds;
            let found = invoices(&read, &[1, 2]);
            let groups = found.as_ref().unwrap();
            assert_eq!(groups.len(), 2);
            assert_eq!(groups[0].pages, [1]);
            assert_eq!(groups[1].pages, [2]);
            let check = invoices_check(&found).unwrap();
            assert_eq!(check.check, "one_invoice");
            assert!(!check.ok);
            assert!(credit_memos(&read, &[1, 2]).unwrap().is_empty());
            let (draft, checks) = interpret(&read, &[1, 2]);
            assert!(draft.credit_drafts.is_empty());
            assert!(!checks.iter().any(|c| c.check == "credit_memo_pages"));
        }
        read.kind = Kind::CreditMemo;
        read.page_kinds = None;
        assert!(interpret(&read, &[1, 2]).0.credit_drafts.is_empty());
        read.invoices = None;
        let (draft, _) = interpret(&read, &[1, 2]);
        assert_eq!(draft.credit_drafts.len(), 1);
        assert_eq!(draft.credit_drafts[0].amount_cents, Some(5000));
    }

    #[test]
    fn a_credit_group_keeps_only_its_classified_credit_pages_in_visible_order() {
        let read: Read = serde_json::from_value(json!({
            "kind": "invoice", "lines": [],
            "page_kinds": [{"page":1,"kind":"invoice"},{"page":3,"kind":"credit_memo"},
                           {"page":4,"kind":"terms"},{"page":5,"kind":"credit_memo"}],
            "credit_memos": [{"pages":[1,2,3,4,5],"credit_number":"CM-7","total":"(5.00)"}]
        }))
        .unwrap();
        let pages = [5, 4, 3, 2, 1];
        let groups = credit_memos(&read, &pages).unwrap();
        assert_eq!(groups[0].pages, [5, 3]);
        let (draft, _) = interpret(&read, &pages);
        assert_eq!(draft.credit_drafts[0].pages, [5, 3]);
    }

    #[test]
    fn standalone_credit_memo_builds_draft_and_runs_all_checks() {
        let r = credit_memo_read();
        let (draft, checks) = credit_from_read(&r, &[1], None, &vendors());
        assert!(checks.iter().all(|c| c.ok), "{checks:#?}");
        let names: Vec<&str> = checks.iter().map(|c| c.check.as_str()).collect();
        assert_eq!(
            names,
            [
                "is_credit_memo",
                "total",
                "credit_number",
                "credit_date",
                "vendor",
                "lines_add_up",
            ]
        );
        assert_eq!(draft.credit_number.as_deref(), Some("CM-4410"));
        assert_eq!(draft.credit_date, NaiveDate::from_ymd_opt(2026, 11, 3));
        assert_eq!(draft.amount_cents, Some(3_500));
        assert_eq!(draft.names_invoice_number.as_deref(), Some("INV-9921"));
        assert_eq!(draft.pages, vec![1]);
        // Account number 004417 matches Acme (id 2), same as for invoices.
        assert!(matches!(
            draft.vendor,
            VendorMatch::Matched {
                vendor_id: 2,
                confidence: Confidence::High,
                ..
            }
        ));

        // Unsigned total on a credit memo is taken as its positive magnitude.
        let mut unsigned = credit_memo_read();
        unsigned.total = s("35.00");
        unsigned.credit_memos = None;
        unsigned.lines = vec![ReadLine {
            details: None,
            description: "Pricing adjustment".into(),
            amount: "35.00".into(),
        }];
        let (draft, checks) = credit_from_read(&unsigned, &[1], None, &vendors());
        assert!(checks.iter().all(|c| c.ok), "{checks:#?}");
        assert_eq!(draft.amount_cents, Some(3_500));
        assert_eq!(draft.names_invoice_number, None);
        assert_eq!(draft.pages, vec![1]);

        // Without lines printed, lines_add_up is omitted.
        let mut no_lines = credit_memo_read();
        no_lines.lines.clear();
        let (_, checks) = credit_from_read(&no_lines, &[1], None, &vendors());
        assert!(checks.iter().all(|c| c.ok), "{checks:#?}");
        assert!(!checks.iter().any(|c| c.check == "lines_add_up"));

        // Tax + lines matching total passes.
        let mut with_tax = credit_memo_read();
        with_tax.total = s("($108.00)");
        with_tax.tax = s("-8.00");
        with_tax.credit_memos = None;
        with_tax.lines = vec![ReadLine {
            details: None,
            description: "Returned unit".into(),
            amount: "-100.00".into(),
        }];
        let (draft, checks) = credit_from_read(&with_tax, &[1], None, &vendors());
        assert!(checks.iter().all(|c| c.ok), "{checks:#?}");
        assert_eq!(draft.amount_cents, Some(10_800));
    }

    #[test]
    fn credit_checks_catch_zero_missing_unreadable_and_mismatched_fields() {
        // Zero total fails the total check and yields amount_cents = None.
        for zero in ["0.00", "-0.00", "(0.00)", "0.00 CR"] {
            let mut r = credit_memo_read();
            r.total = s(zero);
            r.credit_memos = None;
            r.lines.clear();
            let (draft, checks) = credit_from_read(&r, &[1], None, &vendors());
            assert_eq!(draft.amount_cents, None, "{zero}");
            let total = checks.iter().find(|c| c.check == "total").unwrap();
            assert!(!total.ok, "{zero}: {total:?}");
        }

        // Wrong kind, missing number, bad date, unmatched vendor, disagreeing lines.
        let mut bad = credit_memo_read();
        bad.kind = Kind::Invoice;
        bad.account_number = None;
        bad.vendor_email = None;
        bad.vendor_name = s("Unknown Co");
        bad.invoice_number = None;
        bad.invoice_date = s("11/03/2026");
        bad.total = s("20.00 CR");
        bad.credit_memos = None;
        bad.lines = vec![ReadLine {
            details: None,
            description: "Item".into(),
            amount: "-15.00".into(),
        }];
        let (draft, checks) = credit_from_read(&bad, &[1], None, &vendors());
        assert_eq!(draft.amount_cents, Some(2_000));
        assert_eq!(draft.credit_date, None);
        assert_eq!(draft.vendor, VendorMatch::no_match());
        let failed: Vec<&str> = checks
            .iter()
            .filter(|c| !c.ok)
            .map(|c| c.check.as_str())
            .collect();
        assert_eq!(
            failed,
            [
                "is_credit_memo",
                "credit_number",
                "credit_date",
                "vendor",
                "lines_add_up",
            ]
        );
    }

    #[test]
    fn credit_pages_never_enter_invoice_groups_and_statement_plus_credit_yields_zero_invoices_and_one_credit()
     {
        // 1. Statement (pages 1–2) + Credit memo (page 3).
        let stmt_plus_credit = Read {
            kind: Kind::Statement,
            vendor_name: s("Amber Thistle Supply"),
            vendor_email: s("accounts@amber-thistle.example"),
            account_number: s("004417"),
            invoice_date: s("2026-11-30"),
            total: s("955.50"),
            lines: vec![
                ReadLine {
                    details: None,
                    description: "Inv 7710".into(),
                    amount: "410.00".into(),
                },
                ReadLine {
                    details: None,
                    description: "Credit Memo CM-2041".into(),
                    amount: "(75.00)".into(),
                },
            ],
            page_kinds: Some(vec![
                ReadPageKind {
                    page: 1,
                    kind: PageKind::Statement,
                },
                ReadPageKind {
                    page: 2,
                    kind: PageKind::Statement,
                },
                ReadPageKind {
                    page: 3,
                    kind: PageKind::CreditMemo,
                },
            ]),
            // Even if a model mistakenly proposes statement and credit memo in `invoices`:
            invoices: Some(vec![
                ReadInvoice {
                    pages: vec![1, 2],
                    invoice_number: None,
                    total: s("955.50"),
                },
                ReadInvoice {
                    pages: vec![3],
                    invoice_number: s("CM-2041"),
                    total: s("($75.00)"),
                },
            ]),
            credit_memos: Some(vec![ReadCreditMemo {
                pages: vec![3],
                credit_number: s("CM-2041"),
                credit_date: s("2026-11-24"),
                total: s("($75.00)"),
                names_invoice_number: s("CH-7745"),
            }]),
            ..Read::default()
        };

        // Zero invoices offered.
        assert_eq!(invoices(&stmt_plus_credit, &[1, 2, 3]), Ok(vec![]));
        assert_eq!(
            invoices_check(&invoices(&stmt_plus_credit, &[1, 2, 3])),
            None
        );

        // One credit group accepted.
        let groups = credit_memos(&stmt_plus_credit, &[1, 2, 3]).unwrap();
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].pages, vec![3]);
        assert_eq!(groups[0].credit_number.as_deref(), Some("CM-2041"));
        assert_eq!(groups[0].amount_cents, Some(7_500));
        assert_eq!(groups[0].names_invoice_number.as_deref(), Some("CH-7745"));

        // One CreditDraft, all checks pass (statement lines are not checked as credit lines).
        let drafts = credit_drafts(&stmt_plus_credit, &[1, 2, 3], None, &vendors());
        assert_eq!(drafts.len(), 1);
        let (cd, checks) = &drafts[0];
        assert!(checks.iter().all(|c| c.ok), "{checks:#?}");
        assert!(!checks.iter().any(|c| c.check == "lines_add_up"));
        assert_eq!(cd.credit_number.as_deref(), Some("CM-2041"));
        assert_eq!(cd.credit_date, NaiveDate::from_ymd_opt(2026, 11, 24));
        assert_eq!(cd.amount_cents, Some(7_500));
        assert_eq!(cd.names_invoice_number.as_deref(), Some("CH-7745"));
        assert_eq!(cd.pages, vec![3]);

        // Stored reading: still fails `is_invoice` as today, and Draft exposes the credit draft.
        let (draft, inv_checks) = interpret(&stmt_plus_credit, &[1, 2, 3]);
        assert_eq!(
            inv_checks
                .iter()
                .find(|c| c.check == "credit_memo_pages")
                .unwrap()
                .detail,
            "Page 3 is credit memo CM-2041 for $75.00: record it as a credit."
        );
        let is_inv = inv_checks.iter().find(|c| c.check == "is_invoice").unwrap();
        assert!(!is_inv.ok);
        assert_eq!(draft.credit_drafts.len(), 1);
        assert_eq!(draft.credit_drafts[0].amount_cents, Some(7_500));
        assert_eq!(
            draft.credit_drafts[0].names_invoice_number.as_deref(),
            Some("CH-7745")
        );
        assert_eq!(draft.credit_drafts[0].pages, vec![3]);

        // 2. Statement-only reading keeps failing `is_invoice` and has no credit drafts.
        let stmt_only = Read {
            kind: Kind::Statement,
            vendor_name: s("Acme Supply"),
            page_kinds: Some(vec![
                ReadPageKind {
                    page: 1,
                    kind: PageKind::Statement,
                },
                ReadPageKind {
                    page: 2,
                    kind: PageKind::Statement,
                },
            ]),
            ..Read::default()
        };
        let (draft, inv_checks) = interpret(&stmt_only, &[1, 2]);
        assert!(
            !inv_checks
                .iter()
                .find(|c| c.check == "is_invoice")
                .unwrap()
                .ok
        );
        assert!(draft.credit_drafts.is_empty());
        assert!(
            serde_json::to_value(&draft)
                .unwrap()
                .get("credit_drafts")
                .is_none()
        );
        assert!(credit_drafts(&stmt_only, &[1, 2], None, &vendors()).is_empty());

        // 3. A credit memo page mixed into an invoice group is stripped so it never enters an invoice group.
        let mut mixed = invoice();
        mixed.page_kinds = Some(vec![
            ReadPageKind {
                page: 1,
                kind: PageKind::Invoice,
            },
            ReadPageKind {
                page: 2,
                kind: PageKind::CreditMemo,
            },
            ReadPageKind {
                page: 3,
                kind: PageKind::Invoice,
            },
        ]);
        mixed.invoices = Some(vec![
            ReadInvoice {
                pages: vec![1, 2],
                invoice_number: s("INV-1"),
                total: s("200.00"),
            },
            ReadInvoice {
                pages: vec![3],
                invoice_number: s("INV-2"),
                total: s("300.00"),
            },
        ]);
        let found = invoices(&mixed, &[1, 2, 3]).unwrap();
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].pages, vec![1]);
        assert_eq!(found[1].pages, vec![3]);

        // 4. A group made only of credit memo pages is dropped even alongside one real invoice.
        mixed.invoices = Some(vec![
            ReadInvoice {
                pages: vec![1],
                invoice_number: s("INV-1"),
                total: s("200.00"),
            },
            ReadInvoice {
                pages: vec![2],
                invoice_number: s("CM-1"),
                total: s("(20.00)"),
            },
        ]);
        assert_eq!(invoices(&mixed, &[1, 2, 3]), Ok(vec![]));

        mixed.page_kinds.as_mut().unwrap().pop();
        // A classification alone must flag the page, even without a usable group.
        let (_, checks) = interpret(&mixed, &[1, 2]);
        assert!(
            checks
                .iter()
                .any(|c| c.check == "credit_memo_pages" && !c.ok && c.detail.contains("Page 2"))
        );
        mixed.credit_memos = Some(vec![ReadCreditMemo {
            pages: vec![2],
            credit_number: s("CM-1108"),
            credit_date: None,
            total: s("(35.00)"),
            names_invoice_number: None,
        }]);
        let (draft, checks) = interpret(&mixed, &[1, 2]);
        assert_eq!(draft.total_cents, Some(45_900));
        let failed: Vec<_> = checks.iter().filter(|c| !c.ok).collect();
        assert_eq!(failed.len(), 1);
        assert_eq!(failed[0].check, "credit_memo_pages");
        assert_eq!(
            failed[0].detail,
            "Page 2 is credit memo CM-1108 for $35.00: record it as a credit, not as part of this invoice."
        );

        // 5. Credit memo group validation rejects empty, out-of-range, and duplicate pages.
        let mut bad_cm = stmt_plus_credit.clone();
        bad_cm.credit_memos = Some(vec![ReadCreditMemo {
            pages: vec![],
            credit_number: s("CM-1"),
            credit_date: None,
            total: s("(10.00)"),
            names_invoice_number: None,
        }]);
        assert!(credit_memos(&bad_cm, &[1, 2, 3]).is_err());

        bad_cm.credit_memos = Some(vec![ReadCreditMemo {
            pages: vec![9],
            credit_number: s("CM-1"),
            credit_date: None,
            total: s("(10.00)"),
            names_invoice_number: None,
        }]);
        assert!(credit_memos(&bad_cm, &[1, 2, 3]).is_err());

        bad_cm.credit_memos = Some(vec![
            ReadCreditMemo {
                pages: vec![3],
                credit_number: s("CM-1"),
                credit_date: None,
                total: s("(10.00)"),
                names_invoice_number: None,
            },
            ReadCreditMemo {
                pages: vec![3],
                credit_number: s("CM-2"),
                credit_date: None,
                total: s("(20.00)"),
                names_invoice_number: None,
            },
        ]);
        assert!(credit_memos(&bad_cm, &[1, 2, 3]).is_err());
    }

    #[test]
    fn page_rules_refuse_credit_memo_like_invoice_and_other() {
        assert!(!PageKind::CreditMemo.is_rule_kind());
        let err = PageKind::parse_rule_kind("credit_memo").unwrap_err();
        assert!(
            err.contains("page rules can't hide credit_memo pages"),
            "{err}"
        );

        use crate::pages::PageRef;
        let arr = vec![
            PageRef {
                source: None,
                page: 1,
                rotation: 0,
                hidden: false,
            },
            PageRef {
                source: None,
                page: 2,
                rotation: 0,
                hidden: false,
            },
        ];
        let kinds = vec![
            PageClassification {
                page: 1,
                kind: PageKind::Invoice,
            },
            PageClassification {
                page: 2,
                kind: PageKind::CreditMemo,
            },
        ];
        assert_eq!(
            pages_to_hide_by_rules(&arr, &kinds, &[PageKind::CreditMemo], &[], &[]),
            None
        );
    }

    #[test]
    fn old_stored_answers_and_drafts_without_credit_fields_still_parse() {
        let old_read: Read = serde_json::from_value(json!({
            "kind": "invoice",
            "vendor_name": "Amber Thistle Supply",
            "vendor_email": "accounts@amber-thistle.example",
            "vendor_address": null,
            "account_number": "004417",
            "invoice_number": "189727",
            "invoice_date": "2026-11-01",
            "due_date": "2026-12-01",
            "terms": null,
            "currency": "USD",
            "po_number": null,
            "subtotal": "425.00",
            "tax": "34.00",
            "total": "$459.00",
            "lines": [],
            "notes": null
        }))
        .unwrap();
        assert_eq!(old_read.credit_memos, None);
        assert_eq!(old_read.page_kinds, None);

        let old_draft: Draft = serde_json::from_value(json!({
            "kind": "statement",
            "vendor_name": "Acme Supply",
            "vendor_email": null,
            "account_number": "A-7781",
            "invoice_number": null,
            "invoice_date": null,
            "due_date": null,
            "currency": null,
            "po_number": null,
            "subtotal_cents": null,
            "tax_cents": null,
            "total_cents": 8725,
            "lines": [],
            "notes": null
        }))
        .unwrap();
        assert!(old_draft.credit_drafts.is_empty());

        // Both v1 and v2 schemas include credit_memo in page_kinds and strict credit_memos.
        for (label, s) in [("v1", schema()), ("v2", schema_v2())] {
            let pk_enum = s["properties"]["page_kinds"]["items"]["properties"]["kind"]["enum"]
                .as_array()
                .unwrap();
            assert!(
                pk_enum.contains(&json!("credit_memo")),
                "{label} page_kinds missing credit_memo"
            );
            let cm = &s["properties"]["credit_memos"]["items"];
            assert_eq!(cm["additionalProperties"], false, "{label}");
            assert_eq!(
                cm["required"].as_array().unwrap().len(),
                cm["properties"].as_object().unwrap().len(),
                "{label}"
            );
            assert!(
                s["required"]
                    .as_array()
                    .unwrap()
                    .contains(&json!("credit_memos")),
                "{label} missing credit_memos in required"
            );
        }
    }
}
