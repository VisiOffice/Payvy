//! The ledger a company keeps. Payvy holds the bill and the payment it
//! already sent through the customer's bank. A [`Ledger`] records them.
//! NetSuite, VisiBooks, QuickBooks and Xero implement the trait. None of
//! them are asked to move money.
//!
//! A repeat of the same request hash returns the first id and does not call
//! the ledger again. A different hash after a post is a conflict. When a key
//! the adapter already accepted arrives with a different body, the adapter
//! refuses it and does not return the first id. The server supplies a [`Ledger`];
//! [`VisiBooks`] records over HTTPS, and unit tests supply [`FakeLedger`].

mod fake;
mod http_transport;
pub mod oauth;
pub mod open_http;
pub mod qbo;
mod visibooks;
pub mod xero;
pub use open_http::{OpenHttp, OpenHttpFeatures, RemoteCapabilities};
pub use qbo::{Qbo, QboEnvironment, QboOAuth};
pub use visibooks::VisiBooks;
pub use xero::{Xero, XeroOAuth};

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use chrono::NaiveDate;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use uuid::Uuid;

pub use fake::FakeLedger;

/// A ledger provider Payvy can connect to. Exhaustive matching on this enum
/// guarantees every new provider answers at every dispatch site.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Provider {
    Visibooks,
    OpenHttp,
    Qbo,
    Xero,
    Netsuite,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthKind {
    ApiKeyWithOrigin,
    OAuth2AuthorizationCode,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VoidMode {
    Void,
    Delete,
    Unsupported,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DimensionMode {
    GenericSegments {
        max_per_line: Option<u8>,
    },
    FixedSlots {
        department: bool,
        class: bool,
        location: bool,
    },
    TrackingCategories {
        max_per_line: u8,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum IdempotencyMode {
    NativeReceipt,
    RequestHeader,
    ClientLookup,
}

/// Declarative provider capabilities returned by `ledger.settings` and
/// enforced by commands without branching on provider strings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Capabilities {
    pub provider: Provider,
    pub display_name: &'static str,
    pub auth_kind: AuthKind,
    pub supports_sandbox: bool,
    pub supports_ap_account: bool,
    pub supports_void_bill: VoidMode,
    pub supports_void_payment: VoidMode,
    pub supports_credit_adjustment: bool,
    /// Whether `ledger.void` must reverse any posted credit adjustment before
    /// voiding/deleting the bill (true for QBO, Xero, and Open HTTP; false when
    /// credit adjustments are unsupported or cascade with the bill void).
    pub reverse_credit_before_void: bool,
    pub supports_document_link: bool,
    pub supports_file_attachment: bool,
    pub supports_bank_reference: bool,
    pub dimension_mode: DimensionMode,
    pub idempotency_mode: IdempotencyMode,
}

impl Provider {
    pub const ALL: [Provider; 5] = [
        Provider::Visibooks,
        Provider::OpenHttp,
        Provider::Qbo,
        Provider::Xero,
        Provider::Netsuite,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Provider::Visibooks => "visibooks",
            Provider::OpenHttp => "open_http",
            Provider::Qbo => "qbo",
            Provider::Xero => "xero",
            Provider::Netsuite => "netsuite",
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Provider::Visibooks => "VisiBooks",
            Provider::OpenHttp => "Open HTTP Ledger",
            Provider::Qbo => "QuickBooks Online",
            Provider::Xero => "Xero",
            Provider::Netsuite => "NetSuite",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|p| p.as_str() == value)
    }

    pub fn capabilities(self) -> Capabilities {
        match self {
            Provider::Visibooks => Capabilities {
                provider: self,
                display_name: self.display_name(),
                auth_kind: AuthKind::ApiKeyWithOrigin,
                supports_sandbox: false,
                supports_ap_account: true,
                supports_void_bill: VoidMode::Void,
                supports_void_payment: VoidMode::Void,
                supports_credit_adjustment: false,
                reverse_credit_before_void: false,
                supports_document_link: true,
                supports_file_attachment: false,
                supports_bank_reference: true,
                dimension_mode: DimensionMode::GenericSegments {
                    max_per_line: Some(1),
                },
                idempotency_mode: IdempotencyMode::NativeReceipt,
            },
            Provider::OpenHttp => Capabilities {
                provider: self,
                display_name: self.display_name(),
                auth_kind: AuthKind::ApiKeyWithOrigin,
                supports_sandbox: false,
                supports_ap_account: true,
                supports_void_bill: VoidMode::Void,
                supports_void_payment: VoidMode::Void,
                supports_credit_adjustment: true,
                reverse_credit_before_void: true,
                supports_document_link: true,
                supports_file_attachment: true,
                supports_bank_reference: true,
                dimension_mode: DimensionMode::GenericSegments { max_per_line: None },
                idempotency_mode: IdempotencyMode::NativeReceipt,
            },
            Provider::Qbo => Capabilities {
                provider: self,
                display_name: self.display_name(),
                auth_kind: AuthKind::OAuth2AuthorizationCode,
                supports_sandbox: true,
                supports_ap_account: true,
                supports_void_bill: VoidMode::Delete,
                supports_void_payment: VoidMode::Void,
                supports_credit_adjustment: true,
                reverse_credit_before_void: true,
                supports_document_link: false,
                supports_file_attachment: true,
                supports_bank_reference: true,
                dimension_mode: DimensionMode::FixedSlots {
                    department: true,
                    class: true,
                    location: false,
                },
                idempotency_mode: IdempotencyMode::ClientLookup,
            },
            Provider::Xero => Capabilities {
                provider: self,
                display_name: self.display_name(),
                auth_kind: AuthKind::OAuth2AuthorizationCode,
                supports_sandbox: false,
                supports_ap_account: false,
                supports_void_bill: VoidMode::Void,
                supports_void_payment: VoidMode::Delete,
                supports_credit_adjustment: true,
                reverse_credit_before_void: true,
                supports_document_link: false,
                supports_file_attachment: true,
                supports_bank_reference: false,
                dimension_mode: DimensionMode::TrackingCategories { max_per_line: 2 },
                idempotency_mode: IdempotencyMode::RequestHeader,
            },
            Provider::Netsuite => Capabilities {
                provider: self,
                display_name: self.display_name(),
                auth_kind: AuthKind::OAuth2AuthorizationCode,
                supports_sandbox: true,
                supports_ap_account: true,
                supports_void_bill: VoidMode::Void,
                supports_void_payment: VoidMode::Void,
                supports_credit_adjustment: true,
                reverse_credit_before_void: false,
                supports_document_link: true,
                supports_file_attachment: true,
                supports_bank_reference: true,
                dimension_mode: DimensionMode::FixedSlots {
                    department: true,
                    class: true,
                    location: true,
                },
                idempotency_mode: IdempotencyMode::NativeReceipt,
            },
        }
    }
}

/// How many times a busy ledger is tried before the refusal is returned.
pub const CONCURRENCY_ATTEMPTS: u32 = 3;

/// How long one ledger call may take, so a hung adapter cannot stall
/// the posting worker (or a by-hand post) forever.
pub const LEDGER_CALL_TIMEOUT: Duration = Duration::from_secs(30);

/// Stable codes a person can act on. `bill_not_posted` is Payvy's own: the
/// payment was asked for before the bill had a posted link.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Code {
    NeedsAuth,
    PeriodClosed,
    MissingField,
    UnknownAccount,
    VendorUnlinked,
    Currency,
    DuplicateInvoice,
    Conflict,
    Concurrency,
    Timeout,
    PaymentUnmapped,
    BillNotPosted,
    Unsupported,
}

impl Code {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NeedsAuth => "needs_auth",
            Self::PeriodClosed => "period_closed",
            Self::MissingField => "missing_field",
            Self::UnknownAccount => "unknown_account",
            Self::VendorUnlinked => "vendor_unlinked",
            Self::Currency => "currency",
            Self::DuplicateInvoice => "duplicate_invoice",
            Self::Conflict => "conflict",
            Self::Concurrency => "concurrency",
            Self::Timeout => "timeout",
            Self::PaymentUnmapped => "payment_unmapped",
            Self::BillNotPosted => "bill_not_posted",
            Self::Unsupported => "not_supported",
        }
    }
}

/// Why a post or void stopped. `write_link` is false when a posted or voided
/// link must be left as it is (a replay is not an error; a conflict is).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LedgerError {
    pub code: Code,
    pub detail: String,
    pub request_hash: Option<String>,
    pub write_link: bool,
}

impl LedgerError {
    pub fn new(code: Code, detail: impl Into<String>) -> Self {
        Self {
            code,
            detail: detail.into(),
            request_hash: None,
            write_link: true,
        }
    }

    pub fn keep_link(mut self) -> Self {
        self.write_link = false;
        self
    }

    pub fn with_hash(mut self, hash: String) -> Self {
        self.request_hash = Some(hash);
        self
    }
}

impl std::fmt::Display for LedgerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.detail)
    }
}

impl std::error::Error for LedgerError {}

/// AAD for a sealed ledger credential: `ledger:<provider>`. The plaintext
/// never goes in a command, an event, or a log.
pub fn seal_purpose(provider: &str) -> String {
    format!("ledger:{provider}")
}

pub fn vendor_key(id: Uuid) -> String {
    format!("payvy:vendor:{id}")
}

pub fn bill_key(id: Uuid) -> String {
    format!("payvy:bill:{id}")
}

pub fn payment_key(id: Uuid) -> String {
    format!("payvy:payment:{id}")
}

/// ISO 4217 minor-unit exponent for a currency code (0 for JPY/KRW/etc.,
/// 3 for KWD/BHD/etc., 2 for USD/EUR/GBP/CAD/etc.).
pub(crate) fn currency_exponent(currency: &str) -> u32 {
    match currency {
        "JPY" | "KRW" | "VND" | "CLP" | "ISK" | "BIF" | "DJF" | "GNF" | "KMF" | "PYG" | "RWF"
        | "UGX" | "VUV" | "XAF" | "XOF" | "XPF" => 0,
        "KWD" | "BHD" | "OMR" | "JOD" | "TND" | "IQD" | "LYD" => 3,
        _ => 2,
    }
}

/// Minor units to a decimal string for `currency`, by its exponent.
/// Never a binary float.
pub fn minor_to_amount(minor: i64, currency: &str) -> String {
    let exp = currency_exponent(currency);
    let value = i128::from(minor);
    let negative = value < 0;
    let value = value.unsigned_abs();
    let scale = 10u128.pow(exp);
    let (whole, rem) = (value / scale, value % scale);
    if exp == 0 {
        if negative {
            format!("-{whole}")
        } else {
            format!("{whole}")
        }
    } else if negative {
        format!("-{whole}.{rem:0exp$}", exp = exp as usize)
    } else {
        format!("{whole}.{rem:0exp$}", exp = exp as usize)
    }
}

/// Two decimal places, from integer cents. Never a binary float.
pub fn cents_to_amount(cents: i64) -> String {
    let value = i128::from(cents);
    let negative = value < 0;
    let value = value.unsigned_abs();
    let (dollars, rem) = (value / 100, value % 100);
    if negative {
        format!("-{dollars}.{rem:02}")
    } else {
        format!("{dollars}.{rem:02}")
    }
}

/// sha256 of the canonical JSON. Struct field order is the order serde writes.
pub fn body_hash(body: &impl Serialize) -> String {
    let bytes = serde_json::to_vec(body).expect("ledger body is plain data");
    hex::encode(Sha256::digest(bytes))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Posted {
    pub external_id: String,
    pub external_key: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PostedOutcome {
    pub posted: Posted,
    pub replay: bool,
    pub hash: String,
}

/// What a preview can know without calling the ledger.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Plan {
    Replay(PostedOutcome),
    Ready { external_key: String, hash: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkStatus {
    Linked,
    Posted,
    Error,
    Voided,
}

impl LinkStatus {
    pub fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "linked" => Self::Linked,
            "posted" => Self::Posted,
            "error" => Self::Error,
            "voided" => Self::Voided,
            _ => return None,
        })
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Linked => "linked",
            Self::Posted => "posted",
            Self::Error => "error",
            Self::Voided => "voided",
        }
    }
}

#[derive(Debug, Clone)]
pub struct LinkView {
    pub status: LinkStatus,
    pub external_id: Option<String>,
    pub external_key: String,
    pub request_hash: Option<String>,
}

#[derive(Debug, Clone)]
pub struct DraftLine {
    pub account_id: String,
    pub amount_cents: i64,
    pub memo: String,
    pub department_id: Option<String>,
    pub class_id: Option<String>,
    pub location_id: Option<String>,
}

#[derive(Debug, Clone)]
pub struct BillDraft {
    pub site_segment_ids: Vec<String>,
    pub bill_id: Uuid,
    /// The service period the bill covers, when known (an allocated PO's
    /// period). Part of the post body and therefore of its hash: changing
    /// it after posting is a changed bill, never a silent replay.
    pub service_period: Option<(NaiveDate, NaiveDate)>,
    /// The date to post the bill on when it is posted at payment (the
    /// payment date). Not part of the sent body or its hash: the adapter
    /// uses it for the bill's issue date instead of the invoice date.
    pub post_date: Option<NaiveDate>,
    pub vendor_external_id: String,
    pub invoice_number: String,
    pub invoice_date: NaiveDate,
    pub due_date: Option<NaiveDate>,
    pub memo: String,
    pub amount_cents: i64,
    /// ISO 4217 currency of the amounts; must match the books (no FX).
    pub currency: String,
    pub lines: Vec<DraftLine>,
}

#[derive(Debug, Clone)]
pub struct PaymentDraft {
    pub payment_id: Uuid,
    pub amount_cents: i64,
    pub currency: String,
    pub tran_date: NaiveDate,
    /// The payment method only. A bank reference that arrives later is not
    /// part of the hash or the body sent to the ledger.
    pub memo: String,
    /// Empty when the Payvy bank connection has no ledger account yet.
    pub bank_account_id: String,
    /// Empty when the bill has no posted link.
    pub bill_external_id: String,
    pub vendor_external_id: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct BillLineBody {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub segment_ids: Vec<String>,
    pub account_id: String,
    pub amount: String,
    pub memo: String,
    pub department_id: Option<String>,
    pub class_id: Option<String>,
    pub location_id: Option<String>,
}

/// A service period as calendar dates, as sent to the ledger.
#[derive(Debug, Clone, Serialize)]
pub struct ServicePeriod {
    pub starts_on: String,
    pub ends_on: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct BillBody {
    pub external_key: String,
    /// The payment date when posting at payment; the adapter's issue
    /// date. Never serialized into the body or its hash.
    #[serde(skip)]
    pub post_date: Option<String>,
    /// Optional AP account configured on the connection (e.g. QBO `APAccountRef`).
    /// Books configuration, not part of the bill's canonical identity hash.
    #[serde(skip)]
    pub ap_account_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub service_period: Option<ServicePeriod>,
    pub vendor_external_id: String,
    pub subsidiary_id: String,
    pub invoice_number: String,
    pub invoice_date: String,
    pub due_date: Option<String>,
    pub memo: String,
    pub currency: String,
    pub lines: Vec<BillLineBody>,
}

/// What a first post sends. `account_id` is the bank mapping at that moment.
/// The stored request hash omits it, so removing the mapping later still
/// replays the first id. Remapping does not post a second payment: the books
/// already have the first account.
#[derive(Debug, Clone, Serialize)]
pub struct PaymentBody {
    pub external_key: String,
    pub bill_external_id: String,
    pub vendor_external_id: String,
    pub subsidiary_id: String,
    pub account_id: String,
    /// Optional AP account configured on the connection. Books configuration,
    /// omitted from the stored payment identity hash.
    #[serde(skip)]
    pub ap_account_id: Option<String>,
    /// Normalized type of `account_id` from synced accounts (e.g. `"bank"` or
    /// `"credit_card"`), used by providers like QBO to choose `PayType`.
    #[serde(skip)]
    pub bank_account_type: Option<String>,
    pub tran_date: String,
    pub memo: String,
    pub currency: String,
    pub amount: String,
}

/// A non-cash reduction of one posted bill. The bill owns the adjustment:
/// voiding the bill also reverses the adjustment in the books.
#[derive(Debug, Clone, Serialize)]
pub struct CreditAdjustment {
    pub external_key: String,
    pub bill_external_id: String,
    pub paid_on: NaiveDate,
    pub credits: Vec<CreditLine>,
}

#[derive(Debug, Clone, Serialize)]
pub struct CreditLine {
    pub credit_id: Uuid,
    pub credit_number: String,
    pub amount_cents: i64,
}

#[derive(Debug, Clone, Default)]
pub struct Defaults {
    pub expense_account_id: Option<String>,
    pub department_id: Option<String>,
    pub class_id: Option<String>,
    pub location_id: Option<String>,
    /// Any other string the company set, keyed by the field name.
    pub extra: BTreeMap<String, String>,
}

impl Defaults {
    pub fn from_json(value: &Value) -> Self {
        let mut extra = BTreeMap::new();
        if let Some(object) = value.as_object() {
            for (key, item) in object {
                let Some(text) = text_of(item) else { continue };
                match key.as_str() {
                    "expense_account_id" | "department_id" | "class_id" | "location_id" => {}
                    other => {
                        extra.insert(other.to_owned(), text);
                    }
                }
            }
        }
        Self {
            expense_account_id: string_field(value, "expense_account_id"),
            department_id: string_field(value, "department_id"),
            class_id: string_field(value, "class_id"),
            location_id: string_field(value, "location_id"),
            extra,
        }
    }
}

#[derive(Debug, Clone)]
pub struct AccountRec {
    pub external_id: String,
    pub inactive: bool,
    /// Field names the account cannot post without. `segment_type:<id>`
    /// asks for a line segment of that type (VisiBooks segmentation).
    pub requires: Vec<String>,
    /// The ledger's account type when the catalog says it ("expense",
    /// "cogs", "asset", "bank", "credit_card"...). A bill line posts only to
    /// an expense or COGS account; a cache row without a type is not checked.
    pub account_type: Option<String>,
    /// Optional provider sub-type ("bank", "cash", "credit_card", ...).
    pub sub_type: Option<String>,
}

/// A segment a bill line can carry (VisiBooks: department, class,
/// location or any other type the books define).
#[derive(Debug, Clone)]
pub struct SegmentRec {
    pub external_id: String,
    pub type_id: String,
    /// Active and accepting postings.
    pub usable: bool,
}

/// The reference data a ledger publishes, read by `ledger.sync` and kept in
/// Payvy's cache so a bill is checked before it is sent. Ids are strings.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Catalog {
    /// Home ISO 4217 currency reported by the books, when published.
    pub home_currency: Option<String>,
    /// Display name of the company/entity in the books, when published.
    pub entity_name: Option<String>,
    pub accounts: Vec<CatalogAccount>,
    pub periods: Vec<CatalogPeriod>,
    /// Nothing may post before this date.
    pub ledger_start_date: Option<NaiveDate>,
    pub vendors: Vec<CatalogVendor>,
    pub segments: Vec<CatalogSegment>,
    /// Whether accounts' required segment types are enforced.
    pub segmentation_enabled: bool,
    /// Optional server-advertised features for `open_http` connections
    /// probed from `GET /v1/capabilities`.
    pub open_http_features: Option<OpenHttpFeatures>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogAccount {
    pub id: String,
    pub number: Option<String>,
    pub name: String,
    pub account_type: String,
    pub sub_type: Option<String>,
    pub active: bool,
    pub required_segment_type_ids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogPeriod {
    pub id: String,
    pub name: String,
    pub start: NaiveDate,
    pub end: NaiveDate,
    /// "open", "closed" or "locked". Anything but open refuses postings.
    pub status: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogVendor {
    pub id: String,
    pub name: String,
    pub email: Option<String>,
    pub archived: bool,
    pub ap_owner: Option<String>,
    pub default_expense_account_id: Option<String>,
    /// ISO 4217 currency of this vendor in the books, when published.
    pub currency: Option<String>,
    /// The vendor's id in another system, with that system's name. Matched
    /// only as a pair: an id without a source is never matched alone.
    pub external_source: Option<String>,
    pub external_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogSegment {
    pub id: String,
    pub name: String,
    pub code: Option<String>,
    pub active: bool,
    pub accepts_postings: bool,
    pub type_id: String,
    pub type_name: String,
}

#[derive(Debug, Clone)]
pub struct PeriodRec {
    pub start: NaiveDate,
    pub end: NaiveDate,
    /// Closed, or the period record is inactive.
    pub closed: bool,
}

#[derive(Debug, Clone)]
pub struct Books {
    pub currency: String,
    pub subsidiary_id: String,
    pub ap_account_id: Option<String>,
    pub defaults: Defaults,
    pub accounts: Vec<AccountRec>,
    pub periods: Vec<PeriodRec>,
    pub vendor_currency: Option<String>,
    /// Empty when no segment catalog has been read: segment ids are then
    /// sent unchecked, as before the catalog existed.
    pub segments: Vec<SegmentRec>,
    /// The vendor's default expense account in the ledger, used for a line
    /// with no account before the company default.
    pub vendor_default_account: Option<String>,
}

pub fn account_rec(external_id: String, inactive: bool, detail: &Value) -> AccountRec {
    let requires = detail
        .get("requires")
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(text_of).collect())
        .unwrap_or_default();
    let account_type =
        string_field(detail, "account_type").or_else(|| string_field(detail, "type"));
    let sub_type = string_field(detail, "sub_type");
    AccountRec {
        external_id,
        inactive,
        requires,
        account_type,
        sub_type,
    }
}

pub fn segment_rec(external_id: String, inactive: bool, detail: &Value) -> Option<SegmentRec> {
    let type_id = string_field(detail, "type_id")?;
    let accepts = detail
        .get("accepts_postings")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    Some(SegmentRec {
        external_id,
        type_id,
        usable: !inactive && accepts,
    })
}

pub fn vendor_default_account(detail: &Value) -> Option<String> {
    string_field(detail, "default_expense_account_id")
}

/// None when the cache row has no start and end. A missing catalog is an
/// open period, so phase one can post before a period list exists.
pub fn period_rec(inactive: bool, detail: &Value) -> Option<PeriodRec> {
    let start = date_field(detail, "start")?;
    let end = date_field(detail, "end")?;
    let closed = inactive
        || detail
            .get("closed")
            .and_then(Value::as_bool)
            .unwrap_or(false);
    Some(PeriodRec { start, end, closed })
}

pub fn vendor_currency(detail: &Value) -> Option<String> {
    string_field(detail, "currency")
}

#[derive(Debug)]
pub enum PrepareError {
    Invalid(String),
    Ledger(LedgerError),
}

/// The id the ledger assigned, or the id already stored for this key.
pub trait Ledger: Send + Sync {
    fn capabilities(&self) -> Capabilities;

    fn post_bill<'a>(
        &'a self,
        body: &'a BillBody,
    ) -> Pin<Box<dyn Future<Output = Result<Posted, LedgerError>> + Send + 'a>>;

    fn post_payment<'a>(
        &'a self,
        body: &'a PaymentBody,
    ) -> Pin<Box<dyn Future<Output = Result<Posted, LedgerError>> + Send + 'a>>;

    fn post_credit_adjustment<'a>(
        &'a self,
        body: &'a CreditAdjustment,
    ) -> Pin<Box<dyn Future<Output = Result<Posted, LedgerError>> + Send + 'a>>;

    fn void_credit_adjustment<'a>(
        &'a self,
        external_id: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<(), LedgerError>> + Send + 'a>>;

    /// Repeated voids of an existing record succeed without another reversal.
    /// An unknown record is refused.
    fn void_bill<'a>(
        &'a self,
        external_id: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<(), LedgerError>> + Send + 'a>>;

    fn void_payment<'a>(
        &'a self,
        external_id: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<(), LedgerError>> + Send + 'a>>;

    /// Point the ledger's bill at its document in Payvy. Idempotent and
    /// cheap; not part of the post body or its hash.
    fn set_document_link<'a>(
        &'a self,
        bill_external_key: &'a str,
        url: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<(), LedgerError>> + Send + 'a>>;

    /// Tell the ledger the bank's reference for a payment (learned after
    /// posting, often by polling the bank). Idempotent; not part of the
    /// payment body or its hash, so a late reference never replays a post.
    /// Providers keyed by Payvy's external key use `payment_external_key`;
    /// providers that sparse-update by native id (e.g. QBO) use `payment_external_id`.
    fn set_bank_reference<'a>(
        &'a self,
        payment_external_key: &'a str,
        payment_external_id: Option<&'a str>,
        reference: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<(), LedgerError>> + Send + 'a>>;

    /// The ledger's file id. The same bill and name with the same bytes returns
    /// the id already stored. Different bytes for that name are a conflict.
    fn attach_file<'a>(
        &'a self,
        bill_external_id: &'a str,
        name: &'a str,
        bytes: &'a [u8],
    ) -> Pin<Box<dyn Future<Output = Result<String, LedgerError>> + Send + 'a>>;

    /// The ledger's accounts, periods, vendors and segments. Read-only.
    fn catalog<'a>(
        &'a self,
    ) -> Pin<Box<dyn Future<Output = Result<Catalog, LedgerError>> + Send + 'a>> {
        Box::pin(async {
            Err(LedgerError::new(
                Code::NeedsAuth,
                "this ledger's accounts and vendors can't be read yet",
            ))
        })
    }
}

pub fn plan_bill(
    books: &Books,
    draft: &BillDraft,
    existing: Option<&LinkView>,
) -> Result<Plan, PrepareError> {
    Ok(match decide_bill(books, draft, existing)? {
        Decision::Replay(outcome) => Plan::Replay(outcome),
        Decision::Send { body, hash } => Plan::Ready {
            external_key: body.external_key,
            hash,
        },
    })
}

pub async fn submit_bill(
    ledger: &dyn Ledger,
    books: &Books,
    draft: &BillDraft,
    existing: Option<&LinkView>,
) -> Result<PostedOutcome, PrepareError> {
    match decide_bill(books, draft, existing)? {
        Decision::Replay(outcome) => Ok(outcome),
        Decision::Send { body, hash } => match send_post(ledger, Post::Bill(&body)).await {
            Ok(posted) => Ok(PostedOutcome {
                posted,
                replay: false,
                hash,
            }),
            Err(error) => Err(PrepareError::Ledger(error.with_hash(hash))),
        },
    }
}

pub fn plan_payment(
    books: &Books,
    draft: &PaymentDraft,
    existing: Option<&LinkView>,
) -> Result<Plan, PrepareError> {
    Ok(match decide_payment(books, draft, existing)? {
        DecisionPay::Replay(outcome) => Plan::Replay(outcome),
        DecisionPay::Send { body, hash } => Plan::Ready {
            external_key: body.external_key,
            hash,
        },
    })
}

pub async fn submit_payment(
    ledger: &dyn Ledger,
    books: &Books,
    draft: &PaymentDraft,
    existing: Option<&LinkView>,
) -> Result<PostedOutcome, PrepareError> {
    match decide_payment(books, draft, existing)? {
        DecisionPay::Replay(outcome) => Ok(outcome),
        DecisionPay::Send { body, hash } => match send_post(ledger, Post::Payment(&body)).await {
            Ok(posted) => Ok(PostedOutcome {
                posted,
                replay: false,
                hash,
            }),
            Err(error) => Err(PrepareError::Ledger(error.with_hash(hash))),
        },
    }
}

pub async fn submit_credit_adjustment(
    ledger: &dyn Ledger,
    body: &CreditAdjustment,
    existing: Option<&LinkView>,
) -> Result<PostedOutcome, LedgerError> {
    let hash = body_hash(body);
    let (posted, replay) = match gate(existing, &hash, &body.external_key)? {
        Gate::Replay(posted) => (posted, true),
        Gate::Ready => (
            send_post(ledger, Post::Credit(body))
                .await
                .map_err(|e| e.with_hash(hash.clone()))?,
            false,
        ),
    };
    Ok(PostedOutcome {
        posted,
        replay,
        hash,
    })
}

#[derive(Debug)]
pub struct VoidFailure {
    /// How many leading payment ids this call voided before it stopped.
    pub payments_voided: usize,
    pub error: LedgerError,
}

/// Voids each posted payment, oldest first, then the bill.
///
/// The caller passes every still-posted payment, including a returned
/// payment whose reversal has not reached the books.
///
/// If one payment void is refused, later payments and the bill stay posted.
/// Payments already voided in this call stay voided.
pub async fn void_posted(
    ledger: &dyn Ledger,
    bill_external_id: &str,
    payment_external_ids: &[&str],
) -> Result<usize, VoidFailure> {
    void_with_payments(ledger, Void::Bill(bill_external_id), payment_external_ids).await
}

/// Unwind a credited settlement, keeping its invoice open for repayment.
pub async fn reverse_credit_settlement(
    ledger: &dyn Ledger,
    adjustment_id: &str,
    payment_id: Option<&str>,
) -> Result<usize, VoidFailure> {
    void_with_payments(ledger, Void::Credit(adjustment_id), payment_id.as_slice()).await
}

async fn void_with_payments(
    ledger: &dyn Ledger,
    record: Void<'_>,
    payment_external_ids: &[&str],
) -> Result<usize, VoidFailure> {
    let mut voided = 0;
    for payment in payment_external_ids {
        if let Err(error) = send_void(ledger, Void::Payment(payment)).await {
            return Err(VoidFailure {
                payments_voided: voided,
                error,
            });
        }
        voided += 1;
    }
    if let Err(error) = send_void(ledger, record).await {
        return Err(VoidFailure {
            payments_voided: voided,
            error,
        });
    }
    Ok(voided)
}

enum Decision {
    Replay(PostedOutcome),
    Send { body: Box<BillBody>, hash: String },
}

enum DecisionPay {
    Replay(PostedOutcome),
    Send {
        body: Box<PaymentBody>,
        hash: String,
    },
}

fn decide_bill(
    books: &Books,
    draft: &BillDraft,
    existing: Option<&LinkView>,
) -> Result<Decision, PrepareError> {
    // The hash is compared before the books are checked. A closed period, an
    // inactive account, or a missing vendor must not turn a replay into an error.
    let (body, hash) = compose_bill(books, draft);
    match gate(existing, &hash, &body.external_key).map_err(PrepareError::Ledger)? {
        Gate::Replay(posted) => Ok(Decision::Replay(PostedOutcome {
            posted,
            replay: true,
            hash,
        })),
        Gate::Ready => {
            validate_bill(books, draft, &body)?;
            Ok(Decision::Send {
                body: Box::new(body),
                hash,
            })
        }
    }
}

fn decide_payment(
    books: &Books,
    draft: &PaymentDraft,
    existing: Option<&LinkView>,
) -> Result<DecisionPay, PrepareError> {
    let (body, hash) = compose_payment(books, draft);
    match gate(existing, &hash, &body.external_key).map_err(PrepareError::Ledger)? {
        Gate::Replay(posted) => Ok(DecisionPay::Replay(PostedOutcome {
            posted,
            replay: true,
            hash,
        })),
        Gate::Ready => {
            validate_payment(books, draft)?;
            Ok(DecisionPay::Send {
                body: Box::new(body),
                hash,
            })
        }
    }
}

enum Gate {
    Replay(Posted),
    Ready,
}

fn gate(existing: Option<&LinkView>, hash: &str, external_key: &str) -> Result<Gate, LedgerError> {
    let Some(link) = existing else {
        return Ok(Gate::Ready);
    };
    match link.status {
        LinkStatus::Posted if link.request_hash.as_deref() == Some(hash) => {
            let external_id = link
                .external_id
                .clone()
                .filter(|id| !id.is_empty())
                .ok_or_else(|| {
                    LedgerError::new(Code::Conflict, "the posted link has no ledger id").keep_link()
                })?;
            let external_key = if link.external_key.is_empty() {
                external_key.to_owned()
            } else {
                link.external_key.clone()
            };
            Ok(Gate::Replay(Posted {
                external_id,
                external_key,
            }))
        }
        LinkStatus::Posted => {
            Err(LedgerError::new(Code::Conflict, "This changed after it was posted").keep_link())
        }
        LinkStatus::Voided => Err(LedgerError::new(
            Code::Conflict,
            "This was voided in the ledger and is not posted again",
        )
        .keep_link()),
        LinkStatus::Linked | LinkStatus::Error => Ok(Gate::Ready),
    }
}

/// The stored payment hash. The bank account is left out: it is books
/// configuration and can disappear after the payment is posted.
#[derive(Serialize)]
struct PaymentIdentity {
    external_key: String,
    bill_external_id: String,
    vendor_external_id: String,
    subsidiary_id: String,
    tran_date: String,
    memo: String,
    currency: String,
    amount: String,
}

fn compose_bill(books: &Books, draft: &BillDraft) -> (BillBody, String) {
    let body = BillBody {
        external_key: bill_key(draft.bill_id),
        post_date: draft.post_date.map(|d| d.to_string()),
        ap_account_id: filled(&books.ap_account_id),
        service_period: draft.service_period.map(|(starts, ends)| ServicePeriod {
            starts_on: starts.to_string(),
            ends_on: ends.to_string(),
        }),
        vendor_external_id: draft.vendor_external_id.trim().to_owned(),
        subsidiary_id: books.subsidiary_id.trim().to_owned(),
        invoice_number: draft.invoice_number.clone(),
        invoice_date: draft.invoice_date.to_string(),
        due_date: draft.due_date.map(|date| date.to_string()),
        memo: draft.memo.clone(),
        currency: draft.currency.clone(),
        lines: compose_lines(books, draft),
    };
    let hash = body_hash(&body);
    (body, hash)
}

fn compose_lines(books: &Books, draft: &BillDraft) -> Vec<BillLineBody> {
    let source = if draft.lines.is_empty() {
        vec![DraftLine {
            account_id: String::new(),
            amount_cents: draft.amount_cents,
            memo: draft.memo.clone(),
            department_id: None,
            class_id: None,
            location_id: None,
        }]
    } else {
        draft.lines.clone()
    };
    source
        .iter()
        .map(|line| {
            let mut body = BillLineBody {
                segment_ids: Vec::new(),
                account_id: filled(&Some(line.account_id.clone()))
                    .or_else(|| filled(&books.vendor_default_account))
                    .or_else(|| books.defaults.expense_account_id.clone())
                    .unwrap_or_default(),
                amount: minor_to_amount(line.amount_cents, &draft.currency),
                memo: line.memo.clone(),
                department_id: segment(line, &books.defaults, "department"),
                class_id: segment(line, &books.defaults, "class"),
                location_id: segment(line, &books.defaults, "location"),
            };
            // The ledger owns segment type ids. Explicit coding wins, then
            // site defaults, then company defaults of each remaining type.
            let type_of = |id: &str| {
                books
                    .segments
                    .iter()
                    .find(|s| s.external_id == id)
                    .map(|s| &s.type_id)
            };
            for id in &draft.site_segment_ids {
                let kind = type_of(id);
                if kind.is_some()
                    && [&line.department_id, &line.class_id, &line.location_id]
                        .into_iter()
                        .flatten()
                        .any(|v| type_of(v) == kind)
                {
                    continue;
                }
                for slot in [
                    &mut body.department_id,
                    &mut body.class_id,
                    &mut body.location_id,
                ] {
                    if kind.is_some() && slot.as_ref().is_some_and(|v| type_of(v) == kind) {
                        *slot = None;
                    }
                }
                body.segment_ids.push(id.clone());
            }
            body
        })
        .collect()
}

fn validate_bill(books: &Books, draft: &BillDraft, body: &BillBody) -> Result<(), PrepareError> {
    check_books(books)?;
    if draft.currency != books.currency {
        return Err(ledger(
            Code::Currency,
            format!(
                "this bill is in {} and the books are in {}; Payvy does not convert currencies, so it can't post this bill yet",
                draft.currency, books.currency
            ),
        ));
    }
    if body.vendor_external_id.is_empty() {
        return Err(ledger(
            Code::VendorUnlinked,
            "confirm the vendor's ledger match before posting",
        ));
    }
    if draft.amount_cents <= 0 {
        return Err(PrepareError::Invalid(
            "amount_cents must be more than zero".into(),
        ));
    }
    let cents: Vec<i64> = if draft.lines.is_empty() {
        vec![draft.amount_cents]
    } else {
        draft.lines.iter().map(|line| line.amount_cents).collect()
    };
    let sum = cents.into_iter().try_fold(0i64, i64::checked_add);
    let Some(sum) = sum else {
        return Err(PrepareError::Invalid(
            "line amounts exceed the supported range".into(),
        ));
    };
    if sum != draft.amount_cents {
        return Err(PrepareError::Invalid(format!(
            "the lines add up to {sum} cents but the bill is {} cents",
            draft.amount_cents
        )));
    }
    let posting_date = draft.post_date.unwrap_or(draft.invoice_date);
    if period_closed(&books.periods, posting_date) {
        return Err(ledger(
            Code::PeriodClosed,
            format!("the bill date {posting_date} is in a closed accounting period"),
        ));
    }
    for line in &body.lines {
        validate_line(books, line)?;
    }
    Ok(())
}

fn bank_account_type(books: &Books, account_id: &str) -> Option<String> {
    let account = books
        .accounts
        .iter()
        .find(|a| a.external_id == account_id)?;
    let kind = account.account_type.as_deref();
    let sub = account.sub_type.as_deref();
    if kind == Some("credit_card") || sub == Some("credit_card") {
        return Some("credit_card".into());
    }
    if kind == Some("bank") || matches!(sub, Some("bank" | "cash")) {
        return Some("bank".into());
    }
    account
        .account_type
        .clone()
        .or_else(|| account.sub_type.clone())
}

fn compose_payment(books: &Books, draft: &PaymentDraft) -> (PaymentBody, String) {
    let identity = PaymentIdentity {
        external_key: payment_key(draft.payment_id),
        bill_external_id: draft.bill_external_id.trim().to_owned(),
        vendor_external_id: draft.vendor_external_id.trim().to_owned(),
        subsidiary_id: books.subsidiary_id.trim().to_owned(),
        tran_date: draft.tran_date.to_string(),
        memo: draft.memo.clone(),
        currency: draft.currency.clone(),
        amount: minor_to_amount(draft.amount_cents, &draft.currency),
    };
    let hash = body_hash(&identity);
    let account_id = draft.bank_account_id.trim().to_owned();
    let body = PaymentBody {
        external_key: identity.external_key.clone(),
        bill_external_id: identity.bill_external_id.clone(),
        vendor_external_id: identity.vendor_external_id.clone(),
        subsidiary_id: identity.subsidiary_id.clone(),
        bank_account_type: bank_account_type(books, &account_id),
        ap_account_id: filled(&books.ap_account_id),
        account_id,
        tran_date: identity.tran_date,
        memo: identity.memo,
        currency: identity.currency,
        amount: identity.amount,
    };
    (body, hash)
}

fn validate_payment(books: &Books, draft: &PaymentDraft) -> Result<(), PrepareError> {
    check_books(books)?;
    if draft.currency != books.currency {
        return Err(ledger(
            Code::Currency,
            format!(
                "this payment is in {} and the books are in {}; Payvy does not convert currencies, so it can't post this payment yet",
                draft.currency, books.currency
            ),
        ));
    }
    if draft.vendor_external_id.trim().is_empty() {
        return Err(ledger(
            Code::VendorUnlinked,
            "confirm the vendor's ledger match before posting",
        ));
    }
    if draft.bill_external_id.trim().is_empty() {
        return Err(ledger(
            Code::BillNotPosted,
            "the bill is not in the ledger yet",
        ));
    }
    if draft.bank_account_id.trim().is_empty() {
        return Err(ledger(
            Code::PaymentUnmapped,
            "map the bank connection before this payment can post",
        ));
    }
    if draft.amount_cents <= 0 {
        return Err(PrepareError::Invalid(
            "amount_cents must be more than zero".into(),
        ));
    }
    if period_closed(&books.periods, draft.tran_date) {
        return Err(ledger(
            Code::PeriodClosed,
            format!(
                "the payment date {} is in a closed accounting period",
                draft.tran_date
            ),
        ));
    }
    Ok(())
}

/// Whether `date` falls in any closed or locked accounting period (including a
/// ledger closing date or pre-start-date span).
pub fn is_period_closed(books: &Books, date: NaiveDate) -> bool {
    period_closed(&books.periods, date)
}

fn period_closed(periods: &[PeriodRec], date: NaiveDate) -> bool {
    periods
        .iter()
        .any(|period| date >= period.start && date <= period.end && period.closed)
}

fn check_books(books: &Books) -> Result<(), PrepareError> {
    if books.currency.trim().is_empty() {
        return Err(ledger(
            Code::Currency,
            "this connection's currency is not set",
        ));
    }
    if let Some(currency) = &books.vendor_currency
        && currency != &books.currency
    {
        return Err(ledger(
            Code::Currency,
            format!(
                "this vendor's currency is {currency} and the books are in {}; Payvy does not convert currencies",
                books.currency
            ),
        ));
    }
    if books.subsidiary_id.trim().is_empty() {
        return Err(ledger(
            Code::MissingField,
            "subsidiary is required and is not set",
        ));
    }
    Ok(())
}

fn validate_line(books: &Books, line: &BillLineBody) -> Result<(), PrepareError> {
    if line.account_id.is_empty() {
        return Err(ledger(
            Code::MissingField,
            "account is required and is not set",
        ));
    }
    let account_id = &line.account_id;
    let Some(account) = books
        .accounts
        .iter()
        .find(|account| account.external_id == *account_id)
    else {
        return Err(ledger(
            Code::UnknownAccount,
            format!("account {account_id} is not in the ledger cache"),
        ));
    };
    if account.inactive {
        return Err(ledger(
            Code::UnknownAccount,
            format!("account {account_id} is inactive"),
        ));
    }
    if let Some(kind) = &account.account_type
        && !matches!(
            kind.as_str(),
            "expense" | "cogs" | "cost_of_goods_sold" | "other_expense"
        )
    {
        return Err(ledger(
            Code::UnknownAccount,
            format!("account {account_id} is not an expense account ({kind})"),
        ));
    }
    let line_segments: Vec<&String> = [&line.department_id, &line.class_id, &line.location_id]
        .into_iter()
        .flatten()
        .chain(line.segment_ids.iter())
        .collect();
    if !books.segments.is_empty() || !line.segment_ids.is_empty() {
        for id in &line_segments {
            match books.segments.iter().find(|s| &s.external_id == *id) {
                Some(segment) if segment.usable => {}
                Some(_) => {
                    return Err(ledger(
                        Code::MissingField,
                        format!("segment {id} is inactive or doesn't take postings"),
                    ));
                }
                None => {
                    return Err(ledger(
                        Code::MissingField,
                        format!("segment {id} is not in the ledger cache"),
                    ));
                }
            }
        }
    }
    for name in &account.requires {
        if let Some(type_id) = name.strip_prefix("segment_type:") {
            let present = line_segments.iter().any(|id| {
                books
                    .segments
                    .iter()
                    .any(|s| &s.external_id == *id && s.type_id == type_id)
            });
            if !present {
                return Err(ledger(
                    Code::MissingField,
                    format!("account {account_id} needs a segment of type {type_id}"),
                ));
            }
            continue;
        }
        let present = match name.as_str() {
            "department" => line.department_id.is_some(),
            "class" => line.class_id.is_some(),
            "location" => line.location_id.is_some(),
            other => books.defaults.extra.contains_key(other),
        };
        if !present {
            return Err(ledger(
                Code::MissingField,
                format!("{name} is required and is not set"),
            ));
        }
    }
    Ok(())
}

fn segment(line: &DraftLine, defaults: &Defaults, name: &str) -> Option<String> {
    let on_line = match name {
        "department" => filled(&line.department_id),
        "class" => filled(&line.class_id),
        "location" => filled(&line.location_id),
        _ => None,
    };
    if on_line.is_some() {
        return on_line;
    }
    match name {
        "department" => filled(&defaults.department_id),
        "class" => filled(&defaults.class_id),
        "location" => filled(&defaults.location_id),
        _ => None,
    }
}

fn ledger(code: Code, detail: impl Into<String>) -> PrepareError {
    PrepareError::Ledger(LedgerError::new(code, detail))
}

fn filled(value: &Option<String>) -> Option<String> {
    value
        .as_ref()
        .map(|text| text.trim().to_owned())
        .filter(|text| !text.is_empty())
}

fn text_of(value: &Value) -> Option<String> {
    value
        .as_str()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

fn string_field(value: &Value, key: &str) -> Option<String> {
    value.get(key).and_then(text_of)
}

fn date_field(value: &Value, key: &str) -> Option<NaiveDate> {
    let text = value.get(key)?.as_str()?;
    NaiveDate::parse_from_str(text, "%Y-%m-%d").ok()
}

#[derive(Clone, Copy)]
enum Post<'a> {
    Bill(&'a BillBody),
    Payment(&'a PaymentBody),
    Credit(&'a CreditAdjustment),
}

#[derive(Clone, Copy)]
enum Void<'a> {
    Credit(&'a str),
    Bill(&'a str),
    Payment(&'a str),
}

async fn send_post(ledger: &dyn Ledger, op: Post<'_>) -> Result<Posted, LedgerError> {
    let mut last = None;
    for attempt in 1..=CONCURRENCY_ATTEMPTS {
        let pending = match op {
            Post::Bill(body) => ledger.post_bill(body),
            Post::Payment(body) => ledger.post_payment(body),
            Post::Credit(body) => ledger.post_credit_adjustment(body),
        };
        match wait_for(pending).await {
            Ok(posted) => return Ok(posted),
            Err(error) if busy(&error, attempt) => {
                last = Some(error);
                pause(attempt).await;
            }
            Err(error) => return Err(error),
        }
    }
    Err(last.expect("a busy ledger was tried"))
}

async fn send_void(ledger: &dyn Ledger, op: Void<'_>) -> Result<(), LedgerError> {
    let mut last = None;
    for attempt in 1..=CONCURRENCY_ATTEMPTS {
        let pending = match op {
            Void::Bill(id) => ledger.void_bill(id),
            Void::Credit(id) => ledger.void_credit_adjustment(id),
            Void::Payment(id) => ledger.void_payment(id),
        };
        match wait_for(pending).await {
            Ok(()) => return Ok(()),
            Err(error) if busy(&error, attempt) => {
                last = Some(error);
                pause(attempt).await;
            }
            Err(error) => return Err(error),
        }
    }
    Err(last.expect("a busy ledger was tried"))
}

async fn wait_for<T>(
    pending: Pin<Box<dyn Future<Output = Result<T, LedgerError>> + Send + '_>>,
) -> Result<T, LedgerError> {
    match tokio::time::timeout(LEDGER_CALL_TIMEOUT, pending).await {
        Ok(result) => result,
        Err(_elapsed) => Err(LedgerError::new(
            Code::Timeout,
            "the ledger did not answer in time",
        )),
    }
}

fn busy(error: &LedgerError, attempt: u32) -> bool {
    error.code == Code::Concurrency && attempt < CONCURRENCY_ATTEMPTS
}

async fn pause(attempt: u32) {
    tokio::time::sleep(Duration::from_millis(200 * u64::from(attempt))).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn books() -> Books {
        Books {
            currency: "USD".into(),
            subsidiary_id: "1".into(),
            ap_account_id: None,
            defaults: Defaults {
                expense_account_id: Some("65".into()),
                ..Defaults::default()
            },
            accounts: vec![AccountRec {
                external_id: "65".into(),
                inactive: false,
                requires: vec![],
                account_type: None,
                sub_type: None,
            }],
            periods: vec![],
            vendor_currency: None,
            segments: vec![],
            vendor_default_account: None,
        }
    }

    fn draft(memo: &str) -> BillDraft {
        BillDraft {
            site_segment_ids: Vec::new(),
            bill_id: Uuid::from_u128(7),
            service_period: None,
            post_date: None,
            vendor_external_id: "v1".into(),
            invoice_number: "1001".into(),
            invoice_date: NaiveDate::from_ymd_opt(2027, 1, 15).unwrap(),
            due_date: None,
            memo: memo.into(),
            amount_cents: 1_250,
            currency: "USD".into(),
            lines: vec![],
        }
    }

    #[test]
    fn site_segments_take_precedence_by_ledger_type_and_are_checked_again_on_post() {
        let mut books = books();
        let mut draft = draft("");
        for (id, kind) in [
            ("from-site", "office"),
            ("from-company", "office"),
            ("from-line", "office"),
        ] {
            books.segments.push(SegmentRec {
                external_id: id.into(),
                type_id: kind.into(),
                usable: true,
            });
        }
        books.defaults.location_id = Some("from-company".into());
        draft.site_segment_ids = vec!["from-site".into()];
        let body = compose_lines(&books, &draft);
        assert_eq!(body[0].location_id, None);
        assert_eq!(body[0].segment_ids, ["from-site"]);
        draft.lines = vec![DraftLine {
            account_id: "65".into(),
            amount_cents: 1250,
            memo: String::new(),
            class_id: None,
            department_id: None,
            location_id: Some("from-line".into()),
        }];
        let body = compose_lines(&books, &draft);
        assert_eq!(body[0].location_id.as_deref(), Some("from-line"));
        assert!(body[0].segment_ids.is_empty());
        draft.lines.clear();
        let body = compose_bill(&books, &draft).0;
        validate_bill(&books, &draft, &body).unwrap();
        books.segments[0].usable = false;
        assert!(matches!(validate_bill(&books, &draft, &body),
            Err(PrepareError::Ledger(error)) if error.code == Code::MissingField
                && error.detail.contains("from-site")));
    }

    #[test]
    fn amounts_are_two_decimal_strings() {
        assert_eq!(cents_to_amount(1_250), "12.50");
        assert_eq!(cents_to_amount(-150), "-1.50");
        assert_eq!(cents_to_amount(-5), "-0.05");
        assert_eq!(cents_to_amount(0), "0.00");
    }

    #[test]
    fn a_changed_memo_changes_the_hash() {
        let books = books();
        let (_, first) = compose_bill(&books, &draft(""));
        let (_, second) = compose_bill(&books, &draft("changed"));
        assert_ne!(first, second);
    }

    #[test]
    fn a_discount_line_is_a_negative_amount() {
        let books = books();
        let mut draft = draft("");
        draft.lines = vec![
            DraftLine {
                account_id: "65".into(),
                amount_cents: 1_500,
                memo: "work".into(),
                department_id: None,
                class_id: None,
                location_id: None,
            },
            DraftLine {
                account_id: "65".into(),
                amount_cents: -250,
                memo: "discount".into(),
                department_id: None,
                class_id: None,
                location_id: None,
            },
        ];
        let (body, _) = compose_bill(&books, &draft);
        assert_eq!(body.lines[1].amount, "-2.50");
    }

    #[test]
    fn closed_period_missing_department_and_currency_do_not_build_a_body_call() {
        let mut books = books();
        books.periods.push(PeriodRec {
            start: NaiveDate::from_ymd_opt(2027, 1, 1).unwrap(),
            end: NaiveDate::from_ymd_opt(2027, 1, 31).unwrap(),
            closed: true,
        });
        let PrepareError::Ledger(error) = plan_bill(&books, &draft(""), None).unwrap_err() else {
            panic!("closed period");
        };
        assert_eq!(error.code, Code::PeriodClosed);

        books.periods.clear();
        books.accounts[0].requires = vec!["department".into()];
        let PrepareError::Ledger(error) = plan_bill(&books, &draft(""), None).unwrap_err() else {
            panic!("department");
        };
        assert_eq!(error.code, Code::MissingField);
        assert!(error.detail.contains("department"), "{}", error.detail);

        books.accounts[0].requires.clear();
        books.currency = "EUR".into();
        let PrepareError::Ledger(error) = plan_bill(&books, &draft(""), None).unwrap_err() else {
            panic!("currency");
        };
        assert_eq!(error.code, Code::Currency);
    }

    #[tokio::test]
    async fn replay_returns_the_first_id_and_a_change_conflicts() {
        let fake = FakeLedger::new();
        let books = books();
        let first = submit_bill(&fake, &books, &draft("a"), None).await.unwrap();
        assert!(!first.replay);
        let again = submit_bill(
            &fake,
            &books,
            &draft("a"),
            Some(&LinkView {
                status: LinkStatus::Posted,
                external_id: Some(first.posted.external_id.clone()),
                external_key: first.posted.external_key.clone(),
                request_hash: Some(first.hash.clone()),
            }),
        )
        .await
        .unwrap();
        assert!(again.replay);
        assert_eq!(again.posted.external_id, first.posted.external_id);
        let PrepareError::Ledger(error) = submit_bill(
            &fake,
            &books,
            &draft("b"),
            Some(&LinkView {
                status: LinkStatus::Posted,
                external_id: Some(first.posted.external_id.clone()),
                external_key: first.posted.external_key.clone(),
                request_hash: Some(first.hash),
            }),
        )
        .await
        .unwrap_err() else {
            panic!("conflict");
        };
        assert_eq!(error.code, Code::Conflict);
        assert_eq!(error.detail, "This changed after it was posted");
        assert!(!error.write_link);
        assert_eq!(
            fake.calls(),
            vec![format!("post_bill {}", bill_key(Uuid::from_u128(7)))]
        );
    }

    #[tokio::test]
    async fn concurrency_is_retried_then_stopped() {
        let fake = FakeLedger::new();
        fake.script_err(LedgerError::new(Code::Concurrency, "busy"));
        let posted = submit_bill(&fake, &books(), &draft(""), None)
            .await
            .unwrap();
        assert_eq!(posted.posted.external_id, "fake-bill-1");
        assert_eq!(fake.calls().len(), 2);

        let fake = FakeLedger::new();
        for _ in 0..CONCURRENCY_ATTEMPTS {
            fake.script_err(LedgerError::new(Code::Concurrency, "busy"));
        }
        let PrepareError::Ledger(error) = submit_bill(&fake, &books(), &draft(""), None)
            .await
            .unwrap_err()
        else {
            panic!("exhausted");
        };
        assert_eq!(error.code, Code::Concurrency);
        assert_eq!(fake.calls().len(), CONCURRENCY_ATTEMPTS as usize);
    }

    #[tokio::test]
    async fn a_refused_payment_void_does_not_void_the_bill() {
        let fake = FakeLedger::new();
        fake.script_err(LedgerError::new(
            Code::Conflict,
            "the ledger refused the void",
        ));
        let error = void_posted(&fake, "fake-bill-1", &["fake-payment-1"])
            .await
            .unwrap_err();
        assert_eq!(error.payments_voided, 0);
        assert_eq!(
            fake.calls(),
            vec!["void_payment fake-payment-1".to_string()]
        );
    }

    #[test]
    fn payment_before_the_bill_and_without_a_bank_map() {
        let books = books();
        let draft = PaymentDraft {
            payment_id: Uuid::from_u128(9),
            amount_cents: 1_250,
            currency: "USD".into(),
            tran_date: NaiveDate::from_ymd_opt(2027, 1, 20).unwrap(),
            memo: "ach txn".into(),
            bank_account_id: String::new(),
            bill_external_id: String::new(),
            vendor_external_id: "v1".into(),
        };
        let PrepareError::Ledger(error) = plan_payment(&books, &draft, None).unwrap_err() else {
            panic!("bill");
        };
        assert_eq!(error.code, Code::BillNotPosted);
        let mapped = PaymentDraft {
            bill_external_id: "fake-bill-1".into(),
            ..draft
        };
        let PrepareError::Ledger(error) = plan_payment(&books, &mapped, None).unwrap_err() else {
            panic!("map");
        };
        assert_eq!(error.code, Code::PaymentUnmapped);
    }

    fn closed_january() -> PeriodRec {
        PeriodRec {
            start: NaiveDate::from_ymd_opt(2027, 1, 1).unwrap(),
            end: NaiveDate::from_ymd_opt(2027, 1, 31).unwrap(),
            closed: true,
        }
    }

    fn posted_link(outcome: &PostedOutcome) -> LinkView {
        LinkView {
            status: LinkStatus::Posted,
            external_id: Some(outcome.posted.external_id.clone()),
            external_key: outcome.posted.external_key.clone(),
            request_hash: Some(outcome.hash.clone()),
        }
    }

    fn payment_draft(id: u128, bank: &str) -> PaymentDraft {
        PaymentDraft {
            payment_id: Uuid::from_u128(id),
            amount_cents: 1_250,
            currency: "USD".into(),
            tran_date: NaiveDate::from_ymd_opt(2027, 1, 20).unwrap(),
            memo: "ach".into(),
            bank_account_id: bank.into(),
            bill_external_id: "fake-bill-1".into(),
            vendor_external_id: "v1".into(),
        }
    }

    #[tokio::test]
    async fn a_closed_period_after_posting_still_replays() {
        let fake = FakeLedger::new();
        let mut books = books();
        let first = submit_bill(&fake, &books, &draft("a"), None).await.unwrap();
        books.periods.push(closed_january());
        let again = submit_bill(&fake, &books, &draft("a"), Some(&posted_link(&first)))
            .await
            .unwrap();
        assert!(again.replay);
        assert_eq!(again.posted.external_id, first.posted.external_id);

        books.periods.clear();
        books.accounts[0].inactive = true;
        let again = submit_bill(&fake, &books, &draft("a"), Some(&posted_link(&first)))
            .await
            .unwrap();
        assert!(again.replay);
        assert_eq!(fake.calls().len(), 1);

        let mut cleared = draft("a");
        cleared.vendor_external_id.clear();
        let PrepareError::Ledger(error) =
            submit_bill(&fake, &books, &cleared, Some(&posted_link(&first)))
                .await
                .unwrap_err()
        else {
            panic!("vendor cleared");
        };
        assert_eq!(error.code, Code::Conflict);
        assert_eq!(error.detail, "This changed after it was posted");
        assert!(!error.write_link);
        assert_eq!(fake.calls().len(), 1);
    }

    #[tokio::test]
    async fn a_payment_in_a_closed_period_is_refused_before_a_call() {
        let fake = FakeLedger::new();
        let mut books = books();
        books.periods.push(closed_january());
        let PrepareError::Ledger(error) =
            plan_payment(&books, &payment_draft(9, "77"), None).unwrap_err()
        else {
            panic!("preview");
        };
        assert_eq!(error.code, Code::PeriodClosed);
        let PrepareError::Ledger(error) =
            submit_payment(&fake, &books, &payment_draft(9, "77"), None)
                .await
                .unwrap_err()
        else {
            panic!("post");
        };
        assert_eq!(error.code, Code::PeriodClosed);
        assert!(fake.calls().is_empty());
    }

    #[tokio::test]
    async fn a_posted_payment_replays_after_the_bank_map_is_gone() {
        let fake = FakeLedger::new();
        let books = books();
        let first = submit_payment(&fake, &books, &payment_draft(9, "77"), None)
            .await
            .unwrap();
        assert_eq!(first.posted.external_id, "fake-payment-1");
        let mut cleared = payment_draft(9, "");
        let again = submit_payment(&fake, &books, &cleared, Some(&posted_link(&first)))
            .await
            .unwrap();
        assert!(again.replay);
        assert_eq!(again.posted.external_id, first.posted.external_id);

        let mut closed = books.clone();
        closed.periods.push(closed_january());
        cleared.bank_account_id = "88".into();
        let again = submit_payment(&fake, &closed, &cleared, Some(&posted_link(&first)))
            .await
            .unwrap();
        assert!(again.replay);
        assert_eq!(fake.calls().len(), 1);

        let PrepareError::Ledger(error) =
            submit_payment(&fake, &books, &payment_draft(9, "88"), None)
                .await
                .unwrap_err()
        else {
            panic!("different body");
        };
        assert_eq!(error.code, Code::Conflict);
        assert!(error.detail.contains("different body"), "{}", error.detail);
        let same = submit_payment(&fake, &books, &payment_draft(9, "77"), None)
            .await
            .unwrap();
        assert_eq!(same.posted.external_id, first.posted.external_id);
        assert!(!same.replay);
    }

    #[tokio::test]
    async fn voiding_reverses_every_posted_payment() {
        let fake = FakeLedger::new();
        let bill = submit_bill(&fake, &books(), &draft("a"), None)
            .await
            .unwrap();
        let first = submit_payment(&fake, &books(), &payment_draft(9, "77"), None)
            .await
            .unwrap();
        let second = submit_payment(&fake, &books(), &payment_draft(10, "88"), None)
            .await
            .unwrap();
        let n = void_posted(
            &fake,
            &bill.posted.external_id,
            &[
                first.posted.external_id.as_str(),
                second.posted.external_id.as_str(),
            ],
        )
        .await
        .unwrap();
        assert_eq!(n, 2);
        assert_eq!(
            fake.calls().iter().skip(3).cloned().collect::<Vec<_>>(),
            vec![
                format!("void_payment {}", first.posted.external_id),
                format!("void_payment {}", second.posted.external_id),
                format!("void_bill {}", bill.posted.external_id),
            ]
        );
    }

    #[tokio::test]
    async fn a_later_payment_void_stops_before_the_bill() {
        let fake = FakeLedger::new();
        let bill = submit_bill(&fake, &books(), &draft("a"), None)
            .await
            .unwrap();
        let first = submit_payment(&fake, &books(), &payment_draft(9, "77"), None)
            .await
            .unwrap();
        let second = submit_payment(&fake, &books(), &payment_draft(10, "88"), None)
            .await
            .unwrap();
        fake.script_ok();
        fake.script_err(LedgerError::new(
            Code::Conflict,
            "the ledger refused the void",
        ));
        let error = void_posted(
            &fake,
            &bill.posted.external_id,
            &[
                first.posted.external_id.as_str(),
                second.posted.external_id.as_str(),
            ],
        )
        .await
        .unwrap_err();
        assert_eq!(error.payments_voided, 1);
        assert!(
            !fake
                .calls()
                .iter()
                .any(|call| call.starts_with("void_bill"))
        );
        // Recover the whole operation after a partially completed void. The
        // first payment is already voided, so its replay must not stop recovery.
        let count = void_posted(
            &fake,
            &bill.posted.external_id,
            &[&first.posted.external_id, &second.posted.external_id],
        )
        .await
        .unwrap();
        assert_eq!(count, 2);
    }

    #[tokio::test]
    async fn the_fake_refuses_a_different_body_and_an_unknown_void() {
        let fake = FakeLedger::new();
        fake.script_err(LedgerError::new(Code::DuplicateInvoice, "dup"));
        let PrepareError::Ledger(error) = submit_bill(&fake, &books(), &draft("a"), None)
            .await
            .unwrap_err()
        else {
            panic!("scripted");
        };
        assert_eq!(error.code, Code::DuplicateInvoice);
        let posted = submit_bill(&fake, &books(), &draft("b"), None)
            .await
            .unwrap();
        assert_eq!(posted.posted.external_id, "fake-bill-1");

        let unknown = fake.void_bill("missing").await.unwrap_err();
        assert_eq!(unknown.code, Code::Conflict);
        assert!(unknown.detail.contains("unknown"), "{}", unknown.detail);
        fake.void_bill(&posted.posted.external_id).await.unwrap();
        fake.void_bill(&posted.posted.external_id).await.unwrap();
        let PrepareError::Ledger(error) = submit_bill(&fake, &books(), &draft("b"), None)
            .await
            .unwrap_err()
        else {
            panic!("voided post");
        };
        assert_eq!(error.code, Code::Conflict);

        let file = fake
            .attach_file(&posted.posted.external_id, "invoice.pdf", b"one")
            .await
            .unwrap();
        let again = fake
            .attach_file(&posted.posted.external_id, "invoice.pdf", b"one")
            .await
            .unwrap();
        assert_eq!(file, again);
        let changed = fake
            .attach_file(&posted.posted.external_id, "invoice.pdf", b"two")
            .await
            .unwrap_err();
        assert_eq!(changed.code, Code::Conflict);
    }

    #[tokio::test]
    async fn non_usd_same_currency_books_post_and_mismatches_refuse() {
        let fake = FakeLedger::new();
        let mut books = books();
        books.currency = "EUR".into();
        books.vendor_currency = Some("EUR".into());
        let mut bill = draft("eur bill");
        bill.currency = "EUR".into();
        let posted = submit_bill(&fake, &books, &bill, None).await.unwrap();
        assert_eq!(posted.posted.external_id, "fake-bill-1");

        // Zero-decimal JPY books work without FX.
        let mut jpy_books = books.clone();
        jpy_books.currency = "JPY".into();
        jpy_books.vendor_currency = Some("JPY".into());
        let mut jpy_bill = draft("jpy bill");
        jpy_bill.bill_id = Uuid::from_u128(8);
        jpy_bill.currency = "JPY".into();
        jpy_bill.amount_cents = 1500;
        let jpy_posted = submit_bill(&fake, &jpy_books, &jpy_bill, None)
            .await
            .unwrap();
        assert_eq!(jpy_posted.posted.external_id, "fake-bill-2");
        assert_eq!(fake.last_bill().unwrap().lines[0].amount, "1500");

        // Mismatched vendor currency or bill currency still refuses without calling the ledger.
        books.vendor_currency = Some("USD".into());
        let PrepareError::Ledger(err) = plan_bill(&books, &bill, None).unwrap_err() else {
            panic!("vendor currency mismatch");
        };
        assert_eq!(err.code, Code::Currency);
    }

    #[tokio::test]
    async fn ap_account_and_bank_account_type_pass_through_without_changing_hashes() {
        let fake = FakeLedger::new();
        let mut books = books();
        books.accounts.push(AccountRec {
            external_id: "cc-1".into(),
            inactive: false,
            requires: vec![],
            account_type: Some("credit_card".into()),
            sub_type: Some("credit_card".into()),
        });
        let (_, hash_without_ap) = compose_bill(&books, &draft("a"));
        books.ap_account_id = Some("ap-25".into());
        let (body_with_ap, hash_with_ap) = compose_bill(&books, &draft("a"));
        assert_eq!(hash_without_ap, hash_with_ap);
        assert_eq!(body_with_ap.ap_account_id.as_deref(), Some("ap-25"));

        let bill = submit_bill(&fake, &books, &draft("a"), None).await.unwrap();
        let mut pay = payment_draft(11, "cc-1");
        pay.bill_external_id = bill.posted.external_id.clone();
        submit_payment(&fake, &books, &pay, None).await.unwrap();
        let sent = fake.last_payment().unwrap();
        assert_eq!(sent.ap_account_id.as_deref(), Some("ap-25"));
        assert_eq!(sent.bank_account_type.as_deref(), Some("credit_card"));
    }

    #[test]
    fn provider_registry_round_trips_every_variant() {
        for provider in Provider::ALL {
            assert_eq!(Provider::parse(provider.as_str()), Some(provider));
            let caps = provider.capabilities();
            assert_eq!(caps.provider, provider);
            assert!(!caps.display_name.is_empty());
        }
        assert_eq!(Provider::parse("unknown"), None);
    }

    #[test]
    fn every_provider_explicitly_decides_reverse_credit_before_void() {
        // Exhaustive match (no wildcard arm): adding a new Provider variant
        // forces an explicit decision on whether `ledger.void` must reverse
        // posted credit adjustments before voiding/deleting the bill.
        for provider in Provider::ALL {
            let caps = provider.capabilities();
            let expected = match provider {
                // QBO, Xero, and Open HTTP track credit adjustments separately
                // and require explicit reversal before voiding/deleting the bill.
                Provider::Qbo | Provider::Xero | Provider::OpenHttp => true,
                // VisiBooks does not support credit adjustments yet
                // (`supports_credit_adjustment == false`), so no posted
                // adjustment can exist to reverse.
                Provider::Visibooks => {
                    assert!(!caps.supports_credit_adjustment);
                    false
                }
                // NetSuite / FakeLedger cascades bill voids to adjustments.
                Provider::Netsuite => false,
            };
            assert_eq!(
                caps.reverse_credit_before_void, expected,
                "{provider:?} reverse_credit_before_void mismatch"
            );
        }
        // Open HTTP disables reverse_credit_before_void when the remote server
        // advertises `credit_adjustments: false`, and enables it when `true`.
        let off = OpenHttpFeatures {
            credit_adjustments: false,
            ..OpenHttpFeatures::default()
        }
        .to_capabilities();
        assert!(!off.reverse_credit_before_void);
        let on = OpenHttpFeatures {
            credit_adjustments: true,
            ..OpenHttpFeatures::default()
        }
        .to_capabilities();
        assert!(on.reverse_credit_before_void);
    }
}
