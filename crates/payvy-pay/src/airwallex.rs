//! Airwallex client. Payvy never holds money: this client asks the
//! customer's own Airwallex account to pay a beneficiary that already
//! lives in Airwallex.
//!
//! Only the last four digits of any account number ever leave this
//! crate. Full account numbers and IBANs are used only inside
//! [`beneficiary_fingerprint`] and are then dropped. The API key and
//! bearer token never appear in `Debug`, errors or logs.

use std::{
    fmt,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::Mutex;

use crate::{BankError, Status, redact_numbers};

#[path = "airwallex_beneficiaries.rs"]
mod beneficiaries;
pub use beneficiaries::{
    BeneficiaryError, BeneficiaryForm, BeneficiarySchemaQuery, EntityType, FIXED_PATHS, FieldError,
    FormField, FormOption, NewBeneficiary,
};
#[path = "airwallex_cards.rs"]
mod cards;
pub use cards::AirwallexCardholder;

pub const AIRWALLEX_PRODUCTION: &str = "https://api.airwallex.com/api/v1";
pub const AIRWALLEX_SANDBOX: &str = "https://api.sandbox.airwallex.com/api/v1";
/// Pinned API version. At or after 2025-06-30, so the newer transfer
/// statuses documented for that version apply.
pub const AIRWALLEX_API_VERSION: &str = "2025-06-30";

type HmacSha256 = Hmac<Sha256>;

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Days from civil date (Howard Hinnant's algorithm).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Parse Airwallex `expires_at` (`2021-06-18T16:30:00+0000`, also
/// `+00:00` / `Z` / fractional seconds) to epoch milliseconds.
fn parse_expires_at_ms(s: &str) -> Option<i64> {
    let s = s.trim();
    if s.len() < 19 {
        return None;
    }
    let year: i64 = s.get(0..4)?.parse().ok()?;
    let month: i64 = s.get(5..7)?.parse().ok()?;
    let day: i64 = s.get(8..10)?.parse().ok()?;
    let hour: i64 = s.get(11..13)?.parse().ok()?;
    let min: i64 = s.get(14..16)?.parse().ok()?;
    let sec: i64 = s.get(17..19)?.parse().ok()?;
    let mut rest = &s[19..];
    let mut frac_ms: i64 = 0;
    if let Some(r) = rest.strip_prefix('.') {
        let digits: String = r.chars().take_while(|c| c.is_ascii_digit()).collect();
        if digits.is_empty() {
            return None;
        }
        let mut padded = digits.clone();
        while padded.len() < 3 {
            padded.push('0');
        }
        frac_ms = padded[..3].parse().ok()?;
        rest = &r[digits.len()..];
    }
    let offset_sec: i64 = if rest.is_empty() || rest == "Z" || rest == "z" {
        0
    } else {
        let (sign, body) = match rest.strip_prefix('+') {
            Some(b) => (1i64, b),
            None => {
                let b = rest.strip_prefix('-')?;
                (-1i64, b)
            }
        };
        let cleaned: String = body.chars().filter(|c| *c != ':').collect();
        if cleaned.len() != 4 || !cleaned.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let oh: i64 = cleaned[..2].parse().ok()?;
        let om: i64 = cleaned[2..].parse().ok()?;
        sign * (oh * 3600 + om * 60)
    };
    let days = days_from_civil(year, month, day);
    let epoch_sec = days * 86_400 + hour * 3600 + min * 60 + sec - offset_sec;
    Some(epoch_sec * 1000 + frac_ms)
}

/// Number of minor units per major unit is 10^exponent. ISO 4217:
/// 0 for JPY/KRW and peers, 3 for BHD/KWD/OMR/JOD/TND and peers,
/// 2 otherwise.
pub fn currency_exponent(currency: &str) -> u32 {
    match currency.trim().to_ascii_uppercase().as_str() {
        "BIF" | "CLP" | "DJF" | "GNF" | "ISK" | "JPY" | "KMF" | "KRW" | "PYG" | "RWF" | "UGX"
        | "VND" | "VUV" | "XAF" | "XOF" | "XPF" => 0,
        "BHD" | "IQD" | "JOD" | "KWD" | "LYD" | "OMR" | "TND" => 3,
        _ => 2,
    }
}

/// Exact minor units from a decimal amount, never through `f64`.
/// `None` for anything that is not a whole number of minor units.
pub fn exact_minor(amount: &Value, currency: &str) -> Option<i64> {
    let text = match amount {
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.trim().to_owned(),
        _ => return None,
    };
    let exp = currency_exponent(currency);
    let (negative, digits) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text.strip_prefix('+').unwrap_or(&text)),
    };
    let (whole, frac_raw) = digits.split_once('.').unwrap_or((digits, ""));
    if whole.is_empty() || !whole.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if !frac_raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    // Trailing zeros beyond the exponent are still exact.
    let frac_trimmed_len = frac_raw.trim_end_matches('0').len();
    if frac_trimmed_len > exp as usize {
        return None;
    }
    let scale = 10i64.checked_pow(exp)?;
    let whole_val: i64 = whole.parse().ok()?;
    let mut frac_padded = frac_raw.to_owned();
    while frac_padded.len() < exp as usize {
        frac_padded.push('0');
    }
    frac_padded.truncate(exp as usize);
    let frac_val: i64 = if frac_padded.is_empty() {
        0
    } else {
        frac_padded.parse().ok()?
    };
    let minor = whole_val.checked_mul(scale)?.checked_add(frac_val)?;
    Some(if negative { -minor } else { minor })
}

/// Format minor units as a decimal string in major units, exactly.
pub fn format_major(amount_minor: i64, currency: &str) -> String {
    let exp = currency_exponent(currency);
    if exp == 0 {
        return amount_minor.to_string();
    }
    let sign = if amount_minor < 0 { "-" } else { "" };
    let abs = (amount_minor as i128).unsigned_abs();
    let scale = 10u128.pow(exp);
    format!(
        "{}{}.{:0width$}",
        sign,
        abs / scale,
        abs % scale,
        width = exp as usize
    )
}

fn last_four(number: &str) -> String {
    let chars: Vec<char> = number
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect();
    chars[chars.len().saturating_sub(4)..].iter().collect()
}

fn normalised_account(value: &str) -> String {
    value
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '-')
        .collect::<String>()
        .to_ascii_uppercase()
}

/// Destination fingerprint for a beneficiary.
///
/// Exact construction: SHA-256 (hex, lower case) over the concatenation,
/// for each field in order, of a 4-byte big-endian length prefix followed
/// by the field's UTF-8 bytes. Fields, normalised as shown, are:
/// 1. bank country code — trimmed, upper case;
/// 2. account currency — trimmed, upper case;
/// 3. transfer method / local clearing system — the local clearing
///    system upper case if present, else the sorted, upper-case
///    transfer methods joined with `,`;
/// 4. routing type 1 — trimmed, lower case;
/// 5. routing value 1 — spaces and hyphens removed, upper case;
/// 6. routing type 2 — trimmed, lower case (empty if absent);
/// 7. routing value 2 — spaces and hyphens removed, upper case (empty if absent);
/// 8. account number or IBAN — IBAN if present else account number,
///    upper case with spaces and hyphens removed.
///
/// The name and any other beneficiary field are not included, so the
/// fingerprint changes whenever the destination changes and not
/// otherwise (in particular not when the beneficiary is renamed).
#[allow(clippy::too_many_arguments)]
pub fn beneficiary_fingerprint(
    bank_country: &str,
    account_currency: &str,
    transfer_method_or_clearing: &str,
    routing_type1: &str,
    routing_value1: &str,
    routing_type2: &str,
    routing_value2: &str,
    account_or_iban: &str,
) -> String {
    let fields: [String; 8] = [
        bank_country.trim().to_ascii_uppercase(),
        account_currency.trim().to_ascii_uppercase(),
        transfer_method_or_clearing.trim().to_ascii_uppercase(),
        routing_type1.trim().to_ascii_lowercase(),
        normalised_account(routing_value1),
        routing_type2.trim().to_ascii_lowercase(),
        normalised_account(routing_value2),
        normalised_account(account_or_iban),
    ];
    let mut hasher = Sha256::new();
    for field in &fields {
        hasher.update((field.len() as u32).to_be_bytes());
        hasher.update(field.as_bytes());
    }
    hex::encode(hasher.finalize())
}

/// US local payout rails. The strings are Airwallex
/// `local_clearing_system` values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AirwallexRail {
    Ach,
    NextDayAch,
    Fedwire,
    FedNow,
    PaperCheck,
}

/// Short alias used by beneficiary method lists.
pub type Rail = AirwallexRail;

impl AirwallexRail {
    pub fn local_clearing_system(self) -> &'static str {
        match self {
            AirwallexRail::Ach => "ACH",
            AirwallexRail::NextDayAch => "NEXT_DAY_ACH",
            AirwallexRail::Fedwire => "FEDWIRE",
            AirwallexRail::FedNow => "FEDNOW",
            AirwallexRail::PaperCheck => "PAPER_CHECK",
        }
    }

    pub fn as_str(self) -> &'static str {
        self.local_clearing_system()
    }

    pub fn from_local_clearing_system(s: &str) -> Option<Self> {
        match s.trim().to_ascii_uppercase().as_str() {
            "ACH" => Some(AirwallexRail::Ach),
            "NEXT_DAY_ACH" => Some(AirwallexRail::NextDayAch),
            "FEDWIRE" => Some(AirwallexRail::Fedwire),
            "FEDNOW" => Some(AirwallexRail::FedNow),
            "PAPER_CHECK" => Some(AirwallexRail::PaperCheck),
            _ => None,
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::from_local_clearing_system(s)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Balance {
    pub currency: String,
    pub available_minor: i64,
    pub pending_minor: i64,
    pub reserved_minor: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FinancialTransaction {
    pub id: String,
    /// Signed minor units.
    pub amount_minor: i64,
    pub fee_minor: i64,
    pub currency: String,
    pub status: String,
    pub source_id: Option<String>,
    pub source_type: Option<String>,
    pub created_at: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FinancialTransactionQuery {
    pub batch_id: Option<String>,
    pub currency: Option<String>,
    pub from_created_at: Option<String>,
    pub to_created_at: Option<String>,
    pub source_id: Option<String>,
    pub status: Option<String>,
    /// Stop after this many transactions. 0 means no caller limit
    /// (still bounded by the documented page limit).
    pub limit: usize,
    pub page_size: Option<usize>,
}

pub type FinancialTransactionsQuery = FinancialTransactionQuery;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Beneficiary {
    pub id: String,
    pub name: String,
    pub entity_type: String,
    pub currency: String,
    pub bank_country: String,
    pub methods: Vec<Rail>,
    /// e.g. `USD ACH ••6789`. Last four only.
    pub display: String,
    /// See [`beneficiary_fingerprint`].
    pub fingerprint: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Transfer {
    pub id: String,
    pub request_id: String,
    /// Raw Airwallex status. Use [`payvy_status`] to interpret it.
    pub status: String,
    pub beneficiary_id: String,
    pub source_currency: String,
    pub transfer_currency: String,
    pub amount_minor: i64,
    pub source_amount_minor: Option<i64>,
    pub fee_minor: Option<i64>,
    pub fee_currency: Option<String>,
    pub failure_reason: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

impl Transfer {
    pub fn payvy_status(&self) -> Option<Status> {
        payvy_status(&self.status)
    }
}

/// Map an Airwallex transfer status to Payvy's payment status.
///
/// Note: `FAILED` after `PAID` means the payment was returned. This
/// function maps the raw `FAILED` to [`Status::Failed`]; the server
/// decides from the payment's history whether it is a return.
pub fn payvy_status(raw: &str) -> Option<Status> {
    match raw {
        "IN_APPROVAL" => Some(Status::AwaitingBankApproval),
        "APPROVAL_REJECTED" | "APPROVAL_BLOCKED" => Some(Status::Rejected),
        "APPROVAL_RECALLED" => Some(Status::Cancelled),
        "SCHEDULED" | "OVERDUE" | "PROCESSING" | "SENT" => Some(Status::Pending),
        "PAID" => Some(Status::Sent),
        "FAILED" => Some(Status::Failed),
        "CANCELLED" => Some(Status::Cancelled),
        _ => None,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TransferRequest {
    pub request_id: String,
    pub beneficiary_id: String,
    pub source_currency: String,
    pub transfer_currency: String,
    pub amount_minor: i64,
    /// The rail the caller expects. Airwallex takes the rail from the
    /// saved beneficiary, so this is not sent: the server must pick a
    /// beneficiary whose `methods` contain it (see `Beneficiary`).
    pub rail: AirwallexRail,
    pub reference: String,
}

impl TransferRequest {
    pub fn new(
        request_id: impl Into<String>,
        beneficiary_id: impl Into<String>,
        source_currency: impl Into<String>,
        transfer_currency: impl Into<String>,
        amount_minor: i64,
        rail: AirwallexRail,
        reference: impl Into<String>,
    ) -> Self {
        Self {
            request_id: request_id.into(),
            beneficiary_id: beneficiary_id.into(),
            source_currency: source_currency.into(),
            transfer_currency: transfer_currency.into(),
            amount_minor,
            rail,
            reference: reference.into(),
        }
    }
}

/// Fee information returned by validate/create, when Airwallex gives it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct TransferValidation {
    pub fee_minor: Option<i64>,
    pub fee_currency: Option<String>,
    pub amount_beneficiary_receives_minor: Option<i64>,
    pub amount_payer_pays_minor: Option<i64>,
    pub source_amount_minor: Option<i64>,
    pub transfer_amount_minor: Option<i64>,
}

pub type ValidateTransferResult = TransferValidation;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub enum CreateTransferOutcome {
    Created(Transfer),
    AlreadyExists(Transfer),
}

pub type CreateTransferResult = CreateTransferOutcome;

#[derive(Clone)]
struct CachedToken {
    token: String,
    expires_at_ms: i64,
}

pub struct Airwallex {
    base: String,
    client_id: String,
    api_key: String,
    login_as: Option<String>,
    http: reqwest::Client,
    token: Mutex<Option<CachedToken>>,
}

impl fmt::Debug for Airwallex {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Airwallex")
            .field("base", &self.base)
            .field("api_version", &AIRWALLEX_API_VERSION)
            .field("has_login_as", &self.login_as.is_some())
            .finish_non_exhaustive()
    }
}

/// Airwallex ids go into URL paths: allow only the characters its ids
/// use, so a stored value can never change which endpoint is called.
fn path_id(id: &str) -> Result<&str, BankError> {
    if !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        Ok(id)
    } else {
        Err(BankError::Refused("not an Airwallex id".into()))
    }
}

fn add_days_iso(input: &str, days: i64) -> Option<String> {
    // input starts YYYY-MM-DD
    if input.len() < 10 {
        return None;
    }
    let y: i64 = input.get(0..4)?.parse().ok()?;
    let m: i64 = input.get(5..7)?.parse().ok()?;
    let d: i64 = input.get(8..10)?.parse().ok()?;
    let total = days_from_civil(y, m, d) + days;
    // civil from days (Hinnant inverse)
    let z = total + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { y + 1 } else { y };
    let suffix = if input.len() > 10 { &input[10..] } else { "" };
    Some(format!("{year:04}-{month:02}-{day:02}{suffix}"))
}

impl Airwallex {
    pub fn new(
        base: &str,
        client_id: &str,
        api_key: &str,
        login_as: Option<&str>,
    ) -> anyhow::Result<Self> {
        Self::with_timeout(base, client_id, api_key, login_as, Duration::from_secs(30))
    }

    fn with_timeout(
        base: &str,
        client_id: &str,
        api_key: &str,
        login_as: Option<&str>,
        timeout: Duration,
    ) -> anyhow::Result<Self> {
        let http = reqwest::Client::builder()
            .timeout(timeout)
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        Ok(Self {
            base: base.trim().trim_end_matches('/').to_owned(),
            client_id: client_id.trim().to_owned(),
            api_key: api_key.trim().to_owned(),
            login_as: login_as
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty()),
            http,
            token: Mutex::new(None),
        })
    }

    fn scrub(&self, text: &str) -> String {
        let mut out = redact_numbers(text);
        for secret in [&self.api_key, &self.client_id] {
            if secret.len() >= 4 {
                out = out.replace(secret.as_str(), "[redacted]");
            }
        }
        out
    }

    fn error_from(&self, status: u16, body: &Value) -> BankError {
        let code = body["code"].as_str().unwrap_or("");
        let message = body["message"]
            .as_str()
            .or_else(|| body["error"].as_str())
            .unwrap_or("");
        let mut text = if !code.is_empty() && !message.is_empty() {
            format!("{code}: {message}")
        } else if !message.is_empty() {
            message.to_owned()
        } else if !code.is_empty() {
            code.to_owned()
        } else {
            // validation details may carry field sources/codes only
            let details = &body["details"]["errors"];
            if let Some(arr) = details.as_array() {
                let parts: Vec<String> = arr
                    .iter()
                    .map(|e| {
                        format!(
                            "{} {}",
                            e["source"].as_str().unwrap_or(""),
                            e["code"].as_str().unwrap_or("")
                        )
                    })
                    .collect();
                if parts.is_empty() {
                    format!("HTTP {status}")
                } else {
                    format!("validation_failed: {}", parts.join(", "))
                }
            } else {
                format!("HTTP {status}")
            }
        };
        text = self.scrub(&text);
        match status {
            401 | 403 => BankError::Unauthorized(text),
            429 | 500..=599 => BankError::Unclear(text),
            400..=499 => BankError::Refused(text),
            _ => BankError::Unclear(text),
        }
    }

    async fn login_locked(&self, cached: &mut Option<CachedToken>) -> Result<String, BankError> {
        let url = format!("{}/authentication/login", self.base);
        let mut req = self
            .http
            .post(url)
            .header("x-client-id", &self.client_id)
            .header("x-api-key", &self.api_key)
            .header("x-api-version", AIRWALLEX_API_VERSION);
        if let Some(login_as) = &self.login_as {
            req = req.header("x-login-as", login_as);
        }
        let res = req
            .send()
            .await
            .map_err(|_| BankError::Unclear("couldn't reach Airwallex".into()))?;
        let status = res.status().as_u16();
        let text = res.text().await.unwrap_or_default();
        let body: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        if !(200..300).contains(&status) {
            return Err(self.error_from(status, &body));
        }
        let token = body["token"]
            .as_str()
            .or_else(|| body["access_token"].as_str())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| BankError::Unclear("Airwallex login returned no token".into()))?
            .to_owned();
        let expires_at_ms = body["expires_at"]
            .as_str()
            .and_then(parse_expires_at_ms)
            .unwrap_or_else(|| now_ms() + 30 * 60 * 1000);
        *cached = Some(CachedToken {
            token: token.clone(),
            expires_at_ms,
        });
        Ok(token)
    }

    async fn token(&self) -> Result<String, BankError> {
        let mut guard = self.token.lock().await;
        if let Some(c) = guard.as_ref()
            && c.expires_at_ms - now_ms() > 60_000
        {
            return Ok(c.token.clone());
        }
        self.login_locked(&mut guard).await
    }

    async fn clear_token(&self, token: &str) {
        let mut guard = self.token.lock().await;
        if guard.as_ref().map(|c| c.token.as_str()) == Some(token) {
            *guard = None;
        }
    }

    fn url(&self, path: &str, query: &[(&str, String)]) -> Result<reqwest::Url, BankError> {
        let mut url = reqwest::Url::parse(&format!("{}{path}", self.base))
            .map_err(|_| BankError::Refused("invalid Airwallex URL".into()))?;
        if !query.is_empty() {
            let mut pairs = url.query_pairs_mut();
            for (k, v) in query {
                pairs.append_pair(k, v);
            }
        }
        Ok(url)
    }

    /// One authenticated call. On 401 the cached token is cleared and
    /// the call is retried once with a fresh login.
    async fn request(
        &self,
        method: reqwest::Method,
        url: reqwest::Url,
        body: Option<Value>,
    ) -> Result<(u16, Value), BankError> {
        for attempt in 0..2 {
            let token = self.token().await?;
            let mut req = self
                .http
                .request(method.clone(), url.clone())
                .bearer_auth(&token)
                .header("x-api-version", AIRWALLEX_API_VERSION);
            if let Some(b) = &body {
                req = req.json(b);
            }
            let res = req
                .send()
                .await
                .map_err(|_| BankError::Unclear("couldn't reach Airwallex".into()))?;
            let status = res.status().as_u16();
            let text = res.text().await.unwrap_or_default();
            let parsed: Value = if text.trim().is_empty() {
                Value::Null
            } else {
                serde_json::from_str(&text).unwrap_or(Value::Null)
            };
            if status == 401 && attempt == 0 {
                self.clear_token(&token).await;
                continue;
            }
            return Ok((status, parsed));
        }
        Err(BankError::Unclear("couldn't reach Airwallex".into()))
    }

    async fn get_ok(&self, url: reqwest::Url) -> Result<Value, BankError> {
        let (status, body) = self.request(reqwest::Method::GET, url, None).await?;
        if (200..300).contains(&status) {
            Ok(body)
        } else {
            Err(self.error_from(status, &body))
        }
    }

    async fn post_ok(&self, url: reqwest::Url, body: Value) -> Result<Value, BankError> {
        let (status, resp) = self.request(reqwest::Method::POST, url, Some(body)).await?;
        if (200..300).contains(&status) {
            Ok(resp)
        } else {
            Err(self.error_from(status, &resp))
        }
    }

    pub async fn balances(&self) -> Result<Vec<Balance>, BankError> {
        let body = self.get_ok(self.url("/balances/current", &[])?).await?;
        let arr = body.as_array().ok_or_else(|| {
            BankError::Unclear("Airwallex returned an unknown balances shape".into())
        })?;
        let mut out = Vec::new();
        for item in arr {
            let currency = item["currency"]
                .as_str()
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    BankError::Unclear("Airwallex returned a balance without a currency".into())
                })?
                .to_owned();
            let convert = |key: &str| -> Result<i64, BankError> {
                let v = &item[key];
                if v.is_null() {
                    return Err(BankError::Unclear(format!(
                        "Airwallex returned a balance without {key}"
                    )));
                }
                exact_minor(v, &currency).ok_or_else(|| {
                    BankError::Unclear(
                        "Airwallex returned a balance amount that is not exact".into(),
                    )
                })
            };
            out.push(Balance {
                currency: currency.clone(),
                available_minor: convert("available_amount")?,
                pending_minor: convert("pending_amount")?,
                reserved_minor: convert("reserved_amount")?,
            });
        }
        Ok(out)
    }

    pub async fn financial_transactions(
        &self,
        query: &FinancialTransactionQuery,
    ) -> Result<Vec<FinancialTransaction>, BankError> {
        let page_size = query.page_size.unwrap_or(100).clamp(1, 1000);
        let limit = if query.limit == 0 {
            usize::MAX
        } else {
            query.limit
        };
        let mut out: Vec<FinancialTransaction> = Vec::new();
        // page_num max is 2000 in the docs.
        for page_num in 0..=2000usize {
            let mut params: Vec<(&str, String)> = vec![
                ("page_num", page_num.to_string()),
                ("page_size", page_size.to_string()),
            ];
            if let Some(v) = &query.batch_id {
                params.push(("batch_id", v.clone()));
            }
            if let Some(v) = &query.currency {
                params.push(("currency", v.clone()));
            }
            if let Some(v) = &query.from_created_at {
                params.push(("from_created_at", v.clone()));
            }
            if let Some(v) = &query.to_created_at {
                params.push(("to_created_at", v.clone()));
            }
            if let Some(v) = &query.source_id {
                params.push(("source_id", v.clone()));
            }
            if let Some(v) = &query.status {
                params.push(("status", v.clone()));
            }
            let body = self
                .get_ok(self.url("/financial_transactions", &params)?)
                .await?;
            let items = body["items"].as_array().ok_or_else(|| {
                BankError::Unclear(
                    "Airwallex returned an unknown financial transactions shape".into(),
                )
            })?;
            for item in items {
                out.push(Self::financial_transaction(item)?);
                if out.len() >= limit {
                    out.truncate(limit);
                    return Ok(out);
                }
            }
            let has_more = body["has_more"].as_bool().unwrap_or(false);
            if !has_more {
                return Ok(out);
            }
        }
        Ok(out)
    }

    fn financial_transaction(v: &Value) -> Result<FinancialTransaction, BankError> {
        let currency = v["currency"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                BankError::Unclear(
                    "Airwallex returned a financial transaction without currency".into(),
                )
            })?
            .to_owned();
        let amount_minor = exact_minor(&v["amount"], &currency).ok_or_else(|| {
            BankError::Unclear(
                "Airwallex returned a financial transaction amount that is not exact".into(),
            )
        })?;
        let fee_minor = if v["fee"].is_null() {
            0
        } else {
            exact_minor(&v["fee"], &currency).ok_or_else(|| {
                BankError::Unclear(
                    "Airwallex returned a financial transaction fee that is not exact".into(),
                )
            })?
        };
        Ok(FinancialTransaction {
            id: v["id"].as_str().unwrap_or_default().to_owned(),
            amount_minor,
            fee_minor,
            currency,
            status: v["status"].as_str().unwrap_or_default().to_owned(),
            source_id: v["source_id"].as_str().map(str::to_owned),
            source_type: v["source_type"].as_str().map(str::to_owned),
            created_at: v["created_at"].as_str().unwrap_or_default().to_owned(),
        })
    }

    fn parse_beneficiary(v: &Value) -> Result<Beneficiary, BankError> {
        let inner = if v["beneficiary"].is_object() {
            &v["beneficiary"]
        } else {
            v
        };
        let id = v["id"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                BankError::Unclear("Airwallex returned a beneficiary without an id".into())
            })?
            .to_owned();
        let details = &inner["bank_details"];
        let currency = details["account_currency"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        let bank_country = details["bank_country_code"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        let clearing = details["local_clearing_system"].as_str().unwrap_or("");
        let mut methods: Vec<Rail> = Vec::new();
        if let Some(rail) = AirwallexRail::from_local_clearing_system(clearing) {
            methods.push(rail);
        }
        let account_or_iban = details["iban"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| details["account_number"].as_str())
            .unwrap_or("");
        let name = details["account_name"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| inner["company_name"].as_str().map(str::to_owned))
            .or_else(|| {
                let first = inner["first_name"].as_str().unwrap_or("");
                let last = inner["last_name"].as_str().unwrap_or("");
                let full = format!("{first} {last}").trim().to_owned();
                if full.is_empty() { None } else { Some(full) }
            })
            .or_else(|| v["nickname"].as_str().map(str::to_owned))
            .unwrap_or_default();
        let transfer_methods_joined = {
            let mut list: Vec<String> = v["transfer_methods"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|m| m.as_str().map(|s| s.to_ascii_uppercase()))
                .collect();
            if list.is_empty()
                && let Some(arr) = inner["transfer_methods"].as_array()
            {
                list = arr
                    .iter()
                    .filter_map(|m| m.as_str().map(|s| s.to_ascii_uppercase()))
                    .collect();
            }
            list.sort();
            list.join(",")
        };
        let clearing_or_method = if !clearing.is_empty() {
            clearing.to_owned()
        } else {
            transfer_methods_joined.clone()
        };
        let fingerprint = beneficiary_fingerprint(
            &bank_country,
            &currency,
            &clearing_or_method,
            details["account_routing_type1"].as_str().unwrap_or(""),
            details["account_routing_value1"].as_str().unwrap_or(""),
            details["account_routing_type2"].as_str().unwrap_or(""),
            details["account_routing_value2"].as_str().unwrap_or(""),
            account_or_iban,
        );
        let display = if account_or_iban.trim().is_empty() {
            let label = if !clearing.is_empty() {
                clearing.to_ascii_uppercase()
            } else if !transfer_methods_joined.is_empty() {
                transfer_methods_joined.clone()
            } else {
                "BANK".to_owned()
            };
            format!("{} {}", currency, label).trim().to_owned()
        } else {
            let label = methods
                .first()
                .map(|r| r.local_clearing_system().to_owned())
                .unwrap_or_else(|| {
                    if clearing.is_empty() {
                        "BANK".to_owned()
                    } else {
                        clearing.to_ascii_uppercase()
                    }
                });
            format!("{} {} ••{}", currency, label, last_four(account_or_iban))
        };
        Ok(Beneficiary {
            id,
            name,
            entity_type: inner["entity_type"].as_str().unwrap_or_default().to_owned(),
            currency,
            bank_country,
            methods,
            display,
            fingerprint,
        })
    }

    pub async fn beneficiaries(&self) -> Result<Vec<Beneficiary>, BankError> {
        let mut out = Vec::new();
        let mut page_num: usize = 0;
        let mut page_cursor: Option<String> = None;
        for _ in 0..100 {
            let mut params: Vec<(&str, String)> = vec![("page_size", "100".into())];
            if let Some(cursor) = &page_cursor {
                params.push(("page", cursor.clone()));
            } else {
                params.push(("page_num", page_num.to_string()));
            }
            let body = self.get_ok(self.url("/beneficiaries", &params)?).await?;
            let items: Vec<&Value> = if let Some(arr) = body.as_array() {
                arr.iter().collect()
            } else if let Some(arr) = body["items"].as_array() {
                arr.iter().collect()
            } else if let Some(arr) = body["beneficiaries"].as_array() {
                arr.iter().collect()
            } else if let Some(arr) = body["data"].as_array() {
                arr.iter().collect()
            } else {
                return Err(BankError::Unclear(
                    "Airwallex returned an unknown beneficiaries shape".into(),
                ));
            };
            let count = items.len();
            for item in items {
                out.push(Self::parse_beneficiary(item)?);
            }
            if body.as_array().is_some() {
                return Ok(out);
            }
            if let Some(next) = body["page_after"].as_str().filter(|s| !s.is_empty()) {
                let next = next.to_owned();
                if page_cursor.as_deref() == Some(next.as_str()) {
                    return Ok(out);
                }
                page_cursor = Some(next);
                continue;
            }
            if body["has_more"].as_bool() == Some(true) && count > 0 {
                page_num += 1;
                page_cursor = None;
                continue;
            }
            return Ok(out);
        }
        Ok(out)
    }

    /// One beneficiary by id. `Ok(None)` only for a 404: any other
    /// refusal (a bad request, missing permission) is an error, so a
    /// caller does not mistake it for a beneficiary that is gone.
    pub async fn beneficiary(&self, id: &str) -> Result<Option<Beneficiary>, BankError> {
        let url = self.url(&format!("/beneficiaries/{}", path_id(id)?), &[])?;
        let (status, body) = self.request(reqwest::Method::GET, url, None).await?;
        if status == 404 {
            return Ok(None);
        }
        if (200..300).contains(&status) {
            Ok(Some(Self::parse_beneficiary(&body)?))
        } else {
            Err(self.error_from(status, &body))
        }
    }

    fn transfer_body(req: &TransferRequest) -> Value {
        // Never send transfer_date: omitting it dispatches as soon as
        // possible; a date routes through scheduled-transfer logic.
        // No `beneficiary` object: the Create Transfer reference says it
        // must be empty when `beneficiary_id` is given. The rail is part
        // of the saved beneficiary (its `local_clearing_system`), so the
        // caller pays by a rail by choosing a beneficiary whose `methods`
        // contain it; `req.rail` is checked against that, not sent.
        json!({
            "request_id": req.request_id,
            "beneficiary_id": req.beneficiary_id,
            "source_currency": req.source_currency,
            "transfer_currency": req.transfer_currency,
            "transfer_amount": format_major(req.amount_minor, &req.transfer_currency),
            "transfer_method": "LOCAL",
            "reference": req.reference,
            "reason": "bill_payment",
            "fee_paid_by": "PAYER"
        })
    }

    fn transfer_validation(body: &Value, req: &TransferRequest) -> TransferValidation {
        let fee_currency = body["fee_currency"].as_str().map(str::to_owned);
        let fee_cur = fee_currency.as_deref().unwrap_or(&req.source_currency);
        TransferValidation {
            fee_minor: if body["fee_amount"].is_null() {
                None
            } else {
                exact_minor(&body["fee_amount"], fee_cur)
            },
            fee_currency,
            amount_beneficiary_receives_minor: if body["amount_beneficiary_receives"].is_null() {
                None
            } else {
                exact_minor(&body["amount_beneficiary_receives"], &req.transfer_currency)
            },
            amount_payer_pays_minor: if body["amount_payer_pays"].is_null() {
                None
            } else {
                exact_minor(&body["amount_payer_pays"], &req.source_currency)
            },
            source_amount_minor: if body["source_amount"].is_null() {
                None
            } else {
                exact_minor(&body["source_amount"], &req.source_currency)
            },
            transfer_amount_minor: if body["transfer_amount"].is_null() {
                None
            } else {
                exact_minor(&body["transfer_amount"], &req.transfer_currency)
            },
        }
    }

    /// Validate a transfer. Creates nothing.
    pub async fn validate_transfer(
        &self,
        req: &TransferRequest,
    ) -> Result<TransferValidation, BankError> {
        let body = Self::transfer_body(req);
        let resp = self
            .post_ok(self.url("/transfers/validate", &[])?, body)
            .await?;
        Ok(Self::transfer_validation(&resp, req))
    }

    fn parse_transfer(v: &Value) -> Result<Transfer, BankError> {
        let id = v["id"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                BankError::Unclear("Airwallex returned a transfer without an id".into())
            })?
            .to_owned();
        let transfer_currency = v["transfer_currency"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        let source_currency = v["source_currency"].as_str().unwrap_or_default().to_owned();
        let fee_currency = v["fee_currency"].as_str().map(str::to_owned);
        let amount_minor =
            exact_minor(&v["transfer_amount"], &transfer_currency).ok_or_else(|| {
                BankError::Unclear("Airwallex returned a transfer amount that is not exact".into())
            })?;
        let source_amount_minor = if v["source_amount"].is_null() {
            None
        } else {
            Some(
                exact_minor(&v["source_amount"], &source_currency).ok_or_else(|| {
                    BankError::Unclear(
                        "Airwallex returned a transfer source amount that is not exact".into(),
                    )
                })?,
            )
        };
        let fee_minor = if v["fee_amount"].is_null() {
            None
        } else {
            let cur = fee_currency.as_deref().unwrap_or(&source_currency);
            Some(exact_minor(&v["fee_amount"], cur).ok_or_else(|| {
                BankError::Unclear("Airwallex returned a transfer fee that is not exact".into())
            })?)
        };
        let raw_failure = v["failure"]["message"]
            .as_str()
            .or_else(|| v["funding"]["failure_reason"].as_str())
            .or_else(|| v["failure_reason"].as_str());
        Ok(Transfer {
            id,
            request_id: v["request_id"].as_str().unwrap_or_default().to_owned(),
            status: v["status"].as_str().unwrap_or_default().to_owned(),
            beneficiary_id: v["beneficiary_id"].as_str().unwrap_or_default().to_owned(),
            source_currency,
            transfer_currency,
            amount_minor,
            source_amount_minor,
            fee_minor,
            fee_currency,
            failure_reason: raw_failure.map(redact_numbers),
            created_at: v["created_at"].as_str().unwrap_or_default().to_owned(),
            updated_at: v["updated_at"].as_str().unwrap_or_default().to_owned(),
        })
    }

    pub async fn create_transfer(
        &self,
        req: &TransferRequest,
    ) -> Result<CreateTransferOutcome, BankError> {
        let body = Self::transfer_body(req);
        let url = self.url("/transfers/create", &[])?;
        let (status, resp) = self.request(reqwest::Method::POST, url, Some(body)).await?;
        if (200..300).contains(&status) {
            return Ok(CreateTransferOutcome::Created(Self::parse_transfer(&resp)?));
        }
        let code = resp["code"].as_str().unwrap_or("");
        if code == "request_id_duplicate" {
            match self.find_by_request_id(&req.request_id).await {
                Ok(Some(t)) => return Ok(CreateTransferOutcome::AlreadyExists(t)),
                Ok(None) => {
                    return Err(BankError::Unclear(
                        "Airwallex said this request_id was used, but no transfer was found for it"
                            .into(),
                    ));
                }
                Err(_) => {
                    return Err(BankError::Unclear(
                        "Airwallex said this request_id was used, but the transfer could not be looked up"
                            .into(),
                    ));
                }
            }
        }
        Err(self.error_from(status, &resp))
    }

    async fn list_transfers(
        &self,
        params_base: Vec<(&str, String)>,
    ) -> Result<Vec<Transfer>, BankError> {
        let mut out = Vec::new();
        let mut page_cursor: Option<String> = None;
        for _ in 0..100 {
            let mut params = params_base.clone();
            params.push(("page_size", "100".into()));
            if let Some(cursor) = &page_cursor {
                params.push(("page", cursor.clone()));
            }
            let body = self.get_ok(self.url("/transfers", &params)?).await?;
            let items = body["items"].as_array().ok_or_else(|| {
                BankError::Unclear("Airwallex returned an unknown transfers shape".into())
            })?;
            for item in items {
                out.push(Self::parse_transfer(item)?);
            }
            match body["page_after"].as_str().filter(|s| !s.is_empty()) {
                Some(next) if page_cursor.as_deref() != Some(next) => {
                    page_cursor = Some(next.to_owned());
                }
                _ => return Ok(out),
            }
        }
        Ok(out)
    }

    async fn find_by_request_id(&self, request_id: &str) -> Result<Option<Transfer>, BankError> {
        let all = self
            .list_transfers(vec![("request_id", request_id.to_owned())])
            .await?;
        Ok(all.into_iter().find(|t| t.request_id == request_id))
    }

    pub async fn transfer(&self, id: &str) -> Result<Transfer, BankError> {
        let body = self
            .get_ok(self.url(&format!("/transfers/{}", path_id(id)?), &[])?)
            .await?;
        Self::parse_transfer(&body)
    }

    /// Look a transfer up by `request_id`. The list endpoint's date
    /// range is at most 30 days, so when `created_from` is given the
    /// `to_created_at` is clamped to 30 days after it. An empty
    /// `created_from` omits the range (Airwallex then returns the
    /// last 30 days).
    pub async fn transfer_by_request_id(
        &self,
        request_id: &str,
        created_from: &str,
    ) -> Result<Option<Transfer>, BankError> {
        let mut params: Vec<(&str, String)> = vec![("request_id", request_id.to_owned())];
        if !created_from.trim().is_empty() {
            params.push(("from_created_at", created_from.to_owned()));
            if let Some(to) = add_days_iso(created_from, 30) {
                params.push(("to_created_at", to));
            }
        }
        let all = self.list_transfers(params).await?;
        Ok(all.into_iter().find(|t| t.request_id == request_id))
    }

    pub async fn cancel_transfer(&self, id: &str) -> Result<(), BankError> {
        let url = self.url(&format!("/transfers/{}/cancel", path_id(id)?), &[])?;
        let (status, body) = self
            .request(reqwest::Method::POST, url, Some(json!({})))
            .await?;
        if (200..300).contains(&status) {
            Ok(())
        } else {
            Err(self.error_from(status, &body))
        }
    }
}

/// Verify an Airwallex webhook signature.
///
/// HMAC-SHA256, keyed with `secret`, over `timestamp_header` (exactly
/// as received) concatenated with the raw body, hex encoded. The
/// signature is compared in constant time and timestamps outside
/// `tolerance_ms` of `now_ms` are rejected.
pub fn verify_webhook(
    secret: &[u8],
    timestamp_header: &str,
    raw_body: &[u8],
    signature_hex: &str,
    now_ms: i64,
    tolerance_ms: i64,
) -> bool {
    if tolerance_ms < 0 {
        return false;
    }
    let ts: i64 = match timestamp_header.trim().parse() {
        Ok(v) => v,
        Err(_) => return false,
    };
    let diff = now_ms.checked_sub(ts).map(|d| d.abs());
    match diff {
        Some(d) if d <= tolerance_ms => {}
        _ => return false,
    }
    let sig_bytes = match hex::decode(signature_hex.trim()) {
        Ok(b) if b.len() == 32 => b,
        _ => return false,
    };
    let mut mac = match HmacSha256::new_from_slice(secret) {
        Ok(m) => m,
        Err(_) => return false,
    };
    mac.update(timestamp_header.as_bytes());
    mac.update(raw_body);
    let expected = mac.finalize().into_bytes();
    // Constant-time compare (subtle). verify_slice would do the same,
    // but spelling it out keeps the property visible at this boundary.
    use subtle::ConstantTimeEq;
    expected.as_slice().ct_eq(&sig_bytes).into()
}

#[cfg(test)]
#[path = "airwallex_tests.rs"]
mod tests;
