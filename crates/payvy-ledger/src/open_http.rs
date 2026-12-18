//! Open Accounting HTTP Protocol (`v1`) ledger adapter (`provider: "open_http"`).
//!
//! Formalized wire contract documented in `docs/open-accounting-protocol.md`.
//! Shares HTTPS-only origin rules, sensitive bearer headers, no-redirect policy,
//! 30-second timeouts, bounded response reads, and redacted error mapping with
//! `VisiBooks`. Neither `OpenHttp` nor its internals implement `Debug` or
//! `Serialize`, so credentials can never leak into logs or events.

use std::{future::Future, net::SocketAddr, pin::Pin, time::Duration};

use reqwest::{
    Client, Method, Url,
    header::{HeaderName, HeaderValue},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::{
    AuthKind, BillBody, Capabilities, Catalog, Code, CreditAdjustment, DimensionMode,
    IdempotencyMode, Ledger, LedgerError, PaymentBody, Posted, Provider, VoidMode,
    currency_exponent,
    http_transport::{
        self, CATALOG_PAGE_LIMIT, CATALOG_SYNC_TIMEOUT, MAX_CATALOG_PAGE_BYTES, MAX_CATALOG_PAGES,
        MAX_CATALOG_ROWS_PER_LIST, MAX_WRITE_BYTES, parse_account, parse_period, parse_segment,
        parse_vendor, percent_encode, text, unreadable, validate_external_key,
    },
};

type Call<'a, T> = Pin<Box<dyn Future<Output = Result<T, LedgerError>> + Send + 'a>>;

const LABEL: &str = "Open HTTP Ledger";
const ENTITY_HEADER: HeaderName = HeaderName::from_static("x-ledger-entity-id");
const ATTACHMENT_FILENAME_HEADER: HeaderName = HeaderName::from_static("x-attachment-filename");
const MAX_ATTACH_BYTES: usize = 20 * 1024 * 1024;
const MAX_ID_LEN: usize = 128;

fn default_true() -> bool {
    true
}

fn default_void_mode() -> VoidMode {
    VoidMode::Void
}

/// Optional feature flags advertised by an Open HTTP Ledger server at
/// `GET /v1/capabilities`. Stored on the connection row during `ledger.sync` so
/// `ledger.settings` and posting calls adapt without an extra HTTP round-trip.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenHttpFeatures {
    #[serde(default = "default_true")]
    pub ap_account: bool,
    #[serde(default)]
    pub credit_adjustments: bool,
    #[serde(default)]
    pub attachments: bool,
    #[serde(default)]
    pub document_link: bool,
    #[serde(default)]
    pub bank_reference: bool,
    #[serde(default = "default_void_mode")]
    pub void_bill: VoidMode,
    #[serde(default = "default_void_mode")]
    pub void_payment: VoidMode,
    #[serde(default)]
    pub max_segments_per_line: Option<u8>,
}

impl Default for OpenHttpFeatures {
    fn default() -> Self {
        Self {
            ap_account: true,
            credit_adjustments: false,
            attachments: false,
            document_link: false,
            bank_reference: false,
            void_bill: VoidMode::Void,
            void_payment: VoidMode::Void,
            max_segments_per_line: None,
        }
    }
}

impl OpenHttpFeatures {
    /// Convert the server's advertised feature flags into Payvy's uniform
    /// [`Capabilities`] view for `Provider::OpenHttp`.
    pub fn to_capabilities(&self) -> Capabilities {
        Capabilities {
            provider: Provider::OpenHttp,
            display_name: Provider::OpenHttp.display_name(),
            auth_kind: AuthKind::ApiKeyWithOrigin,
            supports_sandbox: false,
            supports_ap_account: self.ap_account,
            supports_void_bill: self.void_bill,
            supports_void_payment: self.void_payment,
            supports_credit_adjustment: self.credit_adjustments,
            reverse_credit_before_void: self.credit_adjustments,
            supports_document_link: self.document_link,
            supports_file_attachment: self.attachments,
            supports_bank_reference: self.bank_reference,
            dimension_mode: DimensionMode::GenericSegments {
                max_per_line: self.max_segments_per_line,
            },
            idempotency_mode: IdempotencyMode::NativeReceipt,
        }
    }
}

/// Parsed response from `GET /v1/capabilities`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteCapabilities {
    pub protocol_version: u32,
    pub entity_name: Option<String>,
    pub home_currency: Option<String>,
    pub features: OpenHttpFeatures,
}

/// Open Accounting HTTP Protocol (`v1`) recording client.
pub struct OpenHttp {
    client: Client,
    base: Url,
    entity: String,
    capabilities: Capabilities,
    catalog_timeout: Duration,
}

impl OpenHttp {
    /// HTTPS origin only. Credentials are installed as a sensitive header and
    /// never exposed through `Debug` or provider error messages.
    pub fn new(origin: &str, entity: &str, token: &str) -> Result<Self, LedgerError> {
        Self::build(origin, entity, token, false, None)
    }

    /// HTTPS origin pinned to a pre-checked `SocketAddr` so DNS rebinding
    /// cannot redirect the connection inward after SSRF validation.
    pub fn new_pinned(
        origin: &str,
        entity: &str,
        token: &str,
        addr: SocketAddr,
    ) -> Result<Self, LedgerError> {
        Self::build(origin, entity, token, false, Some(addr))
    }

    /// Loopback origin over plain HTTP, allowed only in debug/test builds.
    /// Refuses non-loopback origins and all release-build calls.
    pub fn new_local(origin: &str, entity: &str, token: &str) -> Result<Self, LedgerError> {
        Self::build(origin, entity, token, true, None)
    }

    /// Loopback origin pinned to a pre-checked `SocketAddr` (debug/test only).
    pub fn new_local_pinned(
        origin: &str,
        entity: &str,
        token: &str,
        addr: SocketAddr,
    ) -> Result<Self, LedgerError> {
        Self::build(origin, entity, token, true, Some(addr))
    }

    /// Apply server-advertised features previously fetched from
    /// `GET /v1/capabilities`.
    pub fn with_features(mut self, features: OpenHttpFeatures) -> Self {
        self.capabilities = features.to_capabilities();
        self
    }

    #[cfg(test)]
    fn with_catalog_timeout(mut self, timeout: Duration) -> Self {
        self.catalog_timeout = timeout;
        self
    }

    fn build(
        origin: &str,
        entity: &str,
        token: &str,
        local_test: bool,
        pinned: Option<SocketAddr>,
    ) -> Result<Self, LedgerError> {
        let base = http_transport::parse_origin(origin, local_test, pinned, LABEL)?;
        validate_id(entity, "entity")?;
        validate_token(token)?;
        let client = http_transport::build_bearer_client(
            &base,
            token,
            ENTITY_HEADER,
            entity,
            pinned,
            LABEL,
        )?;
        Ok(Self {
            client,
            base,
            entity: entity.to_owned(),
            capabilities: Provider::OpenHttp.capabilities(),
            catalog_timeout: CATALOG_SYNC_TIMEOUT,
        })
    }

    /// Query `GET /v1/capabilities` to learn the target entity's name, home
    /// currency, and supported optional features.
    pub async fn probe_capabilities(&self) -> Result<RemoteCapabilities, LedgerError> {
        let response = http_transport::send_json(
            &self.client,
            &self.base,
            Method::GET,
            "/v1/capabilities",
            None,
            MAX_WRITE_BYTES,
            LABEL,
        )
        .await?;
        let data = response
            .get("data")
            .and_then(Value::as_object)
            .ok_or_else(|| unreadable(LABEL, "capabilities without data"))?;
        let protocol_version = match data.get("protocol_version") {
            None | Some(Value::Null) => 1u32,
            Some(v) => {
                let version = v
                    .as_u64()
                    .and_then(|n| u32::try_from(n).ok())
                    .ok_or_else(|| unreadable(LABEL, "an invalid protocol_version"))?;
                if version != 1 {
                    return Err(LedgerError::new(
                        Code::Unsupported,
                        "This Open HTTP Ledger protocol version is not supported",
                    ));
                }
                version
            }
        };
        let entity_name = data
            .get("entity_name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let home_currency = match data.get("currency") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => {
                let cur = s.trim();
                if cur.is_empty() {
                    None
                } else {
                    validate_currency(cur)?;
                    Some(cur.to_owned())
                }
            }
            Some(_) => return Err(unreadable(LABEL, "an invalid currency")),
        };
        let features = match data.get("features") {
            None | Some(Value::Null) => OpenHttpFeatures::default(),
            Some(value) => serde_json::from_value::<OpenHttpFeatures>(value.clone())
                .map_err(|_| unreadable(LABEL, "unreadable capability features"))?,
        };
        if matches!(features.void_bill, VoidMode::Delete)
            || matches!(features.void_payment, VoidMode::Delete)
        {
            return Err(LedgerError::new(
                Code::Unsupported,
                "Open HTTP Ledger protocol v1 supports only 'void' or 'unsupported' void modes",
            ));
        }
        Ok(RemoteCapabilities {
            protocol_version,
            entity_name,
            home_currency,
            features,
        })
    }

    async fn write(&self, method: Method, path: &str, body: Value) -> Result<Value, LedgerError> {
        http_transport::send_json(
            &self.client,
            &self.base,
            method,
            path,
            Some(&body),
            MAX_WRITE_BYTES,
            LABEL,
        )
        .await
    }

    async fn read_page(&self, path: &str) -> Result<Value, LedgerError> {
        http_transport::send_json(
            &self.client,
            &self.base,
            Method::GET,
            path,
            None,
            MAX_CATALOG_PAGE_BYTES,
            LABEL,
        )
        .await
    }

    /// Read all rows from a cursor-paginated catalog endpoint, enforcing
    /// strictly increasing row IDs (either integer or lexicographical string,
    /// never mixed), no more rows than requested per page, at most
    /// `MAX_CATALOG_PAGES` pages, and at most `MAX_CATALOG_ROWS_PER_LIST` rows
    /// without cloning pages or rows.
    async fn read_all(&self, path: &str) -> Result<(Vec<Value>, Value), LedgerError> {
        let mut rows = Vec::new();
        let mut first = Value::Null;
        let mut after: Option<CursorId> = None;
        let joiner = if path.contains('?') { '&' } else { '?' };
        for _ in 0..MAX_CATALOG_PAGES {
            let url = match &after {
                Some(cursor) => format!(
                    "{path}{joiner}limit={CATALOG_PAGE_LIMIT}&after={}",
                    percent_encode(&cursor.as_query())
                ),
                None => format!("{path}{joiner}limit={CATALOG_PAGE_LIMIT}"),
            };
            let mut page = self.read_page(&url).await?;
            let more = page
                .pointer("/page/has_more")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let data = match page.get_mut("data").map(Value::take) {
                Some(Value::Array(arr)) => arr,
                _ => return Err(unreadable(LABEL, "a list without data")),
            };
            if data.len() > CATALOG_PAGE_LIMIT {
                return Err(unreadable(LABEL, "more rows than requested in a page"));
            }
            if rows.len() + data.len() > MAX_CATALOG_ROWS_PER_LIST {
                return Err(unreadable(LABEL, "more than 20,000 rows in a catalog list"));
            }
            let empty = data.is_empty();
            for row in data {
                let id = CursorId::from_row(&row)?;
                if let Some(prev) = &after
                    && !id.strictly_after(prev)?
                {
                    return Err(unreadable(LABEL, "ids that don't increase"));
                }
                after = Some(id);
                rows.push(row);
            }
            if first.is_null() {
                first = page;
            }
            if !more || empty {
                return Ok((rows, first));
            }
        }
        Err(unreadable(LABEL, "more than 200 pages"))
    }

    fn check_entity(&self, entity: &str) -> Result<(), LedgerError> {
        if entity != self.entity {
            return Err(missing("Ledger entity does not match this connection"));
        }
        Ok(())
    }

    async fn posted(&self, path: &str, body: Value, key: &str) -> Result<Posted, LedgerError> {
        let result = self.write(Method::PUT, path, body).await?;
        let echoed = result
            .pointer("/data/external_key")
            .and_then(Value::as_str)
            .or_else(|| result.pointer("/data/external_id").and_then(Value::as_str));
        if echoed != Some(key) {
            return Err(LedgerError::new(
                Code::Conflict,
                "Open HTTP Ledger returned a different external key",
            ));
        }
        let external_id = parse_record_id(result.pointer("/data/id")).ok_or_else(|| {
            LedgerError::new(
                Code::Timeout,
                "Open HTTP Ledger did not return a record ID; retry the same request",
            )
        })?;
        match result.pointer("/data/status").and_then(Value::as_str) {
            Some("posted" | "matched" | "approved" | "partially_paid" | "closed" | "confirmed") => {
            }
            _ => {
                return Err(LedgerError::new(
                    Code::Conflict,
                    "Open HTTP Ledger record is not posted or has been voided",
                ));
            }
        }
        Ok(Posted {
            external_id,
            external_key: key.to_owned(),
        })
    }

    async fn void_record(&self, kind: &str, external_id: &str) -> Result<(), LedgerError> {
        validate_id(external_id, "record")?;
        let result = self
            .write(
                Method::POST,
                &format!("/v1/{kind}/{}/void", percent_encode(external_id)),
                json!({}),
            )
            .await?;
        let returned_id = parse_record_id(result.pointer("/data/id"));
        let status = result.pointer("/data/status").and_then(Value::as_str);
        if returned_id.as_deref() != Some(external_id) || !matches!(status, Some("void" | "voided"))
        {
            return Err(LedgerError::new(
                Code::Conflict,
                "Open HTTP Ledger did not confirm the requested void",
            ));
        }
        Ok(())
    }
}

impl Ledger for OpenHttp {
    fn capabilities(&self) -> Capabilities {
        self.capabilities.clone()
    }

    fn post_bill<'a>(&'a self, body: &'a BillBody) -> Call<'a, Posted> {
        Box::pin(async move {
            self.check_entity(&body.subsidiary_id)?;
            validate_external_key(&body.external_key)?;
            validate_id(&body.vendor_external_id, "vendor")?;
            validate_currency(&body.currency)?;
            if let Some(ap) = &body.ap_account_id {
                validate_id(ap, "AP account")?;
            }
            let max_segments = match self.capabilities.dimension_mode {
                DimensionMode::GenericSegments { max_per_line } => max_per_line,
                DimensionMode::TrackingCategories { max_per_line } => Some(max_per_line),
                DimensionMode::FixedSlots { .. } => None,
            };
            let issue = body.post_date.as_ref().unwrap_or(&body.invoice_date);
            let due = body.due_date.as_ref().unwrap_or(issue);
            let mut lines = Vec::with_capacity(body.lines.len());
            for line in &body.lines {
                validate_id(&line.account_id, "account")?;
                let amount_minor = parse_minor_units(&line.amount, &body.currency)?;
                let mut segments = Vec::new();
                for seg in [&line.department_id, &line.class_id, &line.location_id]
                    .into_iter()
                    .flatten()
                    .chain(line.segment_ids.iter())
                {
                    validate_id(seg, "segment")?;
                    if !segments.iter().any(|existing: &String| existing == seg) {
                        segments.push(seg.clone());
                    }
                }
                if let Some(limit) = max_segments
                    && segments.len() > usize::from(limit)
                {
                    return Err(missing(&format!(
                        "This ledger supports at most {limit} segment(s) per bill line"
                    )));
                }
                let mut item = json!({
                    "account_id": line.account_id,
                    "amount_minor": amount_minor,
                    "amount": line.amount,
                    "description": line.memo,
                });
                if !segments.is_empty() {
                    item["segment_ids"] = json!(segments);
                }
                lines.push(item);
            }
            let mut bill = json!({
                "vendor_id": body.vendor_external_id,
                "vendor_invoice_number": body.invoice_number,
                "issue_date": issue,
                "due_date": due,
                "currency": body.currency,
                "notes": body.memo,
                "lines": lines,
            });
            if self.capabilities.supports_ap_account
                && let Some(ap) = &body.ap_account_id
            {
                bill["ap_account_id"] = json!(ap);
            }
            if let Some(period) = &body.service_period {
                bill["service_period"] = json!({
                    "starts_on": period.starts_on,
                    "ends_on": period.ends_on,
                });
            }
            self.posted(
                &format!("/v1/bills/{}", body.external_key),
                json!({ "bill": bill }),
                &body.external_key,
            )
            .await
        })
    }

    fn post_payment<'a>(&'a self, body: &'a PaymentBody) -> Call<'a, Posted> {
        Box::pin(async move {
            self.check_entity(&body.subsidiary_id)?;
            validate_external_key(&body.external_key)?;
            validate_id(&body.vendor_external_id, "vendor")?;
            validate_id(&body.account_id, "bank account")?;
            validate_id(&body.bill_external_id, "bill")?;
            validate_currency(&body.currency)?;
            if let Some(ap) = &body.ap_account_id {
                validate_id(ap, "AP account")?;
            }
            let method = match body.memo.as_str() {
                "ach" => "ach",
                "wire" | "domestic_wire" => "wire",
                "check" => "check",
                "card" => "card",
                "real_time_payment" | "fednow" | "other" => "other",
                _ => return Err(missing("Select a supported payment method")),
            };
            let amount_minor = parse_minor_units(&body.amount, &body.currency)?;
            let mut payment = json!({
                "vendor_id": body.vendor_external_id,
                "bank_account_id": body.account_id,
                "method": method,
                "paid_on": body.tran_date,
                "currency": body.currency,
                "amount_minor": amount_minor,
                "amount": body.amount,
                "applications": [{
                    "bill_id": body.bill_external_id,
                    "amount_minor": amount_minor,
                    "amount": body.amount,
                }],
            });
            if self.capabilities.supports_ap_account
                && let Some(ap) = &body.ap_account_id
            {
                payment["ap_account_id"] = json!(ap);
            }
            self.posted(
                &format!("/v1/payments/{}", body.external_key),
                json!({ "payment": payment }),
                &body.external_key,
            )
            .await
        })
    }

    fn post_credit_adjustment<'a>(&'a self, body: &'a CreditAdjustment) -> Call<'a, Posted> {
        Box::pin(async move {
            if !self.capabilities.supports_credit_adjustment {
                return Err(LedgerError::new(
                    Code::Unsupported,
                    "Vendor credit adjustments are not supported by this ledger",
                ));
            }
            validate_external_key(&body.external_key)?;
            validate_id(&body.bill_external_id, "bill")?;
            if body.credits.is_empty() {
                return Err(missing("At least one credit line is required"));
            }
            let mut credits = Vec::with_capacity(body.credits.len());
            for credit in &body.credits {
                if credit.amount_cents <= 0 {
                    return Err(missing("Credit adjustment amounts must be positive"));
                }
                credits.push(json!({
                    "credit_id": credit.credit_id,
                    "credit_number": credit.credit_number,
                    "amount_minor": credit.amount_cents,
                }));
            }
            let payload = json!({
                "credit_adjustment": {
                    "bill_id": body.bill_external_id,
                    "paid_on": body.paid_on.to_string(),
                    "credits": credits,
                }
            });
            self.posted(
                &format!("/v1/credit-adjustments/{}", body.external_key),
                payload,
                &body.external_key,
            )
            .await
        })
    }

    fn void_bill<'a>(&'a self, external_id: &'a str) -> Call<'a, ()> {
        Box::pin(async move {
            match self.capabilities.supports_void_bill {
                VoidMode::Void => self.void_record("bills", external_id).await,
                VoidMode::Delete | VoidMode::Unsupported => Err(LedgerError::new(
                    Code::Unsupported,
                    "Voiding bills is not supported by this ledger",
                )),
            }
        })
    }

    fn void_payment<'a>(&'a self, external_id: &'a str) -> Call<'a, ()> {
        Box::pin(async move {
            match self.capabilities.supports_void_payment {
                VoidMode::Void => self.void_record("payments", external_id).await,
                VoidMode::Delete | VoidMode::Unsupported => Err(LedgerError::new(
                    Code::Unsupported,
                    "Voiding payments is not supported by this ledger",
                )),
            }
        })
    }

    fn void_credit_adjustment<'a>(&'a self, external_id: &'a str) -> Call<'a, ()> {
        Box::pin(async move {
            if !self.capabilities.supports_credit_adjustment {
                return Err(LedgerError::new(
                    Code::Unsupported,
                    "Vendor credit adjustments are not supported by this ledger",
                ));
            }
            self.void_record("credit-adjustments", external_id).await
        })
    }

    fn set_document_link<'a>(&'a self, bill_external_key: &'a str, url: &'a str) -> Call<'a, ()> {
        Box::pin(async move {
            if !self.capabilities.supports_document_link {
                return Err(LedgerError::new(
                    Code::Unsupported,
                    "Document links are not supported by this ledger",
                ));
            }
            validate_external_key(bill_external_key)?;
            self.write(
                Method::PUT,
                &format!("/v1/bills/{bill_external_key}/document-link"),
                json!({ "document_link": url }),
            )
            .await?;
            Ok(())
        })
    }

    fn set_bank_reference<'a>(
        &'a self,
        payment_external_key: &'a str,
        _payment_external_id: Option<&'a str>,
        reference: &'a str,
    ) -> Call<'a, ()> {
        Box::pin(async move {
            if !self.capabilities.supports_bank_reference {
                return Err(LedgerError::new(
                    Code::Unsupported,
                    "Bank references are not supported by this ledger",
                ));
            }
            validate_external_key(payment_external_key)?;
            self.write(
                Method::PUT,
                &format!("/v1/payments/{payment_external_key}/bank-reference"),
                json!({ "bank_reference": reference }),
            )
            .await?;
            Ok(())
        })
    }

    fn attach_file<'a>(
        &'a self,
        bill_external_id: &'a str,
        name: &'a str,
        bytes: &'a [u8],
    ) -> Call<'a, String> {
        Box::pin(async move {
            if !self.capabilities.supports_file_attachment {
                return Err(LedgerError::new(
                    Code::Unsupported,
                    "File attachments are not supported by this ledger",
                ));
            }
            validate_id(bill_external_id, "bill")?;
            if bytes.is_empty() {
                return Err(missing("Attachment file is empty"));
            }
            if bytes.len() > MAX_ATTACH_BYTES {
                return Err(missing("Attachment exceeds the 20 MiB limit"));
            }
            let safe_name = sanitize_filename(name)?;
            let content_hash = hex::encode(Sha256::digest(bytes));
            let content_type = if safe_name.to_ascii_lowercase().ends_with(".pdf") {
                "application/pdf"
            } else {
                "application/octet-stream"
            };
            let header_filename = HeaderValue::from_str(&percent_encode(safe_name))
                .map_err(|_| missing("Invalid attachment filename"))?;
            let result = http_transport::put_bytes(
                &self.client,
                &self.base,
                &format!(
                    "/v1/bills/{}/attachments/{content_hash}",
                    percent_encode(bill_external_id)
                ),
                content_type,
                &[(ATTACHMENT_FILENAME_HEADER, header_filename)],
                bytes.to_vec(),
                MAX_WRITE_BYTES,
                LABEL,
            )
            .await?;
            parse_record_id(result.pointer("/data/id")).ok_or_else(|| {
                LedgerError::new(
                    Code::Timeout,
                    "Open HTTP Ledger did not return an attachment ID; retry the same request",
                )
            })
        })
    }

    fn catalog<'a>(&'a self) -> Call<'a, Catalog> {
        Box::pin(async move {
            tokio::time::timeout(self.catalog_timeout, async move {
                let remote = self.probe_capabilities().await?;
                let (accounts, _) = self.read_all("/v1/catalog/accounts").await?;
                let (periods, periods_page) = self.read_all("/v1/catalog/periods").await?;
                let (vendors, _) = self.read_all("/v1/catalog/vendors").await?;
                let (segments, segments_page) = self.read_all("/v1/catalog/segments").await?;
                let home_currency = remote.home_currency.or_else(|| {
                    text(&periods_page, "currency").filter(|c| validate_currency(c).is_ok())
                });
                let entity_name = remote
                    .entity_name
                    .or_else(|| text(&periods_page, "entity_name"));
                Ok(Catalog {
                    home_currency,
                    entity_name,
                    accounts: accounts
                        .iter()
                        .map(|row| parse_account(row, LABEL))
                        .collect::<Result<_, _>>()?,
                    periods: periods
                        .iter()
                        .map(|row| parse_period(row, LABEL))
                        .collect::<Result<_, _>>()?,
                    ledger_start_date: match periods_page.get("ledger_start_date") {
                        None | Some(Value::Null) => None,
                        Some(v) => Some(http_transport::date(v, "ledger_start_date", LABEL)?),
                    },
                    vendors: vendors
                        .iter()
                        .map(|row| parse_vendor(row, LABEL))
                        .collect::<Result<_, _>>()?,
                    segments: segments
                        .iter()
                        .map(|row| parse_segment(row, LABEL))
                        .collect::<Result<_, _>>()?,
                    segmentation_enabled: segments_page
                        .get("segmentation_enabled")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                    open_http_features: Some(remote.features),
                })
            })
            .await
            .map_err(|_| {
                LedgerError::new(
                    Code::Timeout,
                    "Open HTTP Ledger catalog sync timed out; try the sync again",
                )
            })?
        })
    }
}

#[derive(Clone, PartialEq, Eq)]
enum CursorId {
    Int(i64),
    Str(String),
}

impl CursorId {
    fn from_row(row: &Value) -> Result<Self, LedgerError> {
        match row.get("id") {
            Some(Value::Number(n)) => n
                .as_i64()
                .map(Self::Int)
                .ok_or_else(|| unreadable(LABEL, "a row with a non-integer numeric id")),
            Some(Value::String(s)) => {
                validate_id(s, "catalog row")
                    .map_err(|_| unreadable(LABEL, "an invalid row id"))?;
                Ok(Self::Str(s.clone()))
            }
            _ => Err(unreadable(LABEL, "a row without an id")),
        }
    }

    fn strictly_after(&self, prev: &Self) -> Result<bool, LedgerError> {
        match (prev, self) {
            (Self::Int(a), Self::Int(b)) => Ok(b > a),
            (Self::Str(a), Self::Str(b)) => Ok(b.as_str() > a.as_str()),
            _ => Err(unreadable(LABEL, "mixed id types in a catalog list")),
        }
    }

    fn as_query(&self) -> String {
        match self {
            Self::Int(n) => n.to_string(),
            Self::Str(s) => s.clone(),
        }
    }
}

fn missing(message: &str) -> LedgerError {
    LedgerError::new(Code::MissingField, message)
}

fn validate_token(token: &str) -> Result<(), LedgerError> {
    if token.is_empty()
        || token.trim() != token
        || token
            .bytes()
            .any(|b| b.is_ascii_control() || b.is_ascii_whitespace())
    {
        return Err(LedgerError::new(
            Code::NeedsAuth,
            "Provide an Open HTTP Ledger API key",
        ));
    }
    Ok(())
}

fn validate_id(value: &str, what: &str) -> Result<(), LedgerError> {
    if value.is_empty()
        || value.len() > MAX_ID_LEN
        || value == "."
        || value == ".."
        || !value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._:-".contains(&b))
    {
        return Err(missing(&format!("Invalid Open HTTP Ledger {what} ID")));
    }
    Ok(())
}

fn parse_record_id(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::String(s) if validate_id(s, "record").is_ok() => Some(s.clone()),
        Value::Number(n) => n.as_i64().filter(|v| *v > 0).map(|v| v.to_string()),
        _ => None,
    }
}

fn validate_currency(value: &str) -> Result<(), LedgerError> {
    if value.len() != 3 || !value.bytes().all(|b| b.is_ascii_uppercase()) {
        return Err(LedgerError::new(
            Code::Currency,
            "Currency must be a 3-letter ISO 4217 code",
        ));
    }
    Ok(())
}

fn sanitize_filename(name: &str) -> Result<&str, LedgerError> {
    let base = name
        .rsplit(['/', '\\'])
        .next()
        .map(str::trim)
        .unwrap_or_default();
    if base.is_empty()
        || base.len() > MAX_ID_LEN
        || base == "."
        || base == ".."
        || base.bytes().any(|b| b.is_ascii_control())
    {
        return Err(missing("Invalid attachment filename"));
    }
    Ok(base)
}

/// Parse a positive decimal amount string into integer minor units matching
/// the currency's ISO 4217 exponent (0, 2, or 3 decimal places). Never uses
/// binary floating point.
fn parse_minor_units(value: &str, currency: &str) -> Result<i64, LedgerError> {
    let exp = currency_exponent(currency) as usize;
    let (whole, fraction) = if exp == 0 {
        if value.contains('.') {
            return Err(missing("Zero-decimal currencies must not include decimals"));
        }
        (value, "")
    } else {
        value
            .split_once('.')
            .ok_or_else(|| missing("Expected a decimal amount matching the currency"))?
    };
    if whole.is_empty()
        || !whole.bytes().all(|b| b.is_ascii_digit())
        || fraction.len() != exp
        || !fraction.bytes().all(|b| b.is_ascii_digit())
    {
        return Err(missing(
            "Open HTTP Ledger requires positive amounts matching the currency's minor units",
        ));
    }
    let scale = 10i64.pow(exp as u32);
    let frac = if exp == 0 {
        0i64
    } else {
        fraction
            .parse::<i64>()
            .map_err(|_| missing("Amount exceeds the supported range"))?
    };
    whole
        .parse::<i64>()
        .ok()
        .and_then(|v| v.checked_mul(scale))
        .and_then(|v| v.checked_add(frac))
        .filter(|v| *v > 0)
        .ok_or_else(|| missing("Amount is zero or exceeds the supported range"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{BillLineBody, CreditLine, ServicePeriod};
    use axum::{
        Json, Router,
        body::Bytes,
        extract::{Path, Query, Request, State},
        http::{HeaderMap, StatusCode},
        routing::{any, get, post, put},
    };
    use chrono::NaiveDate;
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};
    use uuid::Uuid;

    fn sample_bill() -> BillBody {
        BillBody {
            external_key: "payvy:bill:example".into(),
            post_date: None,
            ap_account_id: Some("ap_25".into()),
            service_period: Some(ServicePeriod {
                starts_on: "2026-11-01".into(),
                ends_on: "2026-11-30".into(),
            }),
            vendor_external_id: "vend_38".into(),
            subsidiary_id: "acme-us".into(),
            invoice_number: "ALLIED-123".into(),
            invoice_date: "2026-11-12".into(),
            due_date: Some("2026-11-26".into()),
            memo: "Rental".into(),
            currency: "USD".into(),
            lines: vec![BillLineBody {
                segment_ids: vec!["seg_71".into()],
                account_id: "acct_500".into(),
                amount: "330.01".into(),
                memo: "Container".into(),
                department_id: None,
                class_id: None,
                location_id: None,
            }],
        }
    }

    fn sample_payment() -> PaymentBody {
        PaymentBody {
            external_key: "payvy:payment:example".into(),
            bill_external_id: "bill_81".into(),
            vendor_external_id: "vend_38".into(),
            subsidiary_id: "acme-us".into(),
            account_id: "bank_10".into(),
            ap_account_id: Some("ap_25".into()),
            bank_account_type: Some("bank".into()),
            tran_date: "2026-11-20".into(),
            memo: "ach".into(),
            currency: "USD".into(),
            amount: "330.01".into(),
        }
    }

    #[test]
    fn origins_ids_tokens_and_amounts_fail_closed() {
        for origin in [
            "http://example.com",
            "https://user:secret@example.com",
            "https://example.com/path",
            "https://example.com/?key=secret",
            "https://example.com/#frag",
        ] {
            assert!(
                OpenHttp::new(origin, "acme-us", "tok_123").is_err(),
                "{origin}"
            );
        }
        assert!(OpenHttp::new("https://bridge.example.com", "acme-us", "").is_err());
        assert!(OpenHttp::new("https://bridge.example.com", "acme-us", "tok 123").is_err());
        assert!(OpenHttp::new("https://bridge.example.com", "../etc", "tok_123").is_err());
        assert!(OpenHttp::new("https://bridge.example.com", "a/b", "tok_123").is_err());

        for bad in [
            "-1.00",
            "0.00",
            "1.001",
            "NaN",
            "1e2.00",
            "92233720368547758.08",
        ] {
            assert!(parse_minor_units(bad, "USD").is_err(), "{bad}");
        }
        assert_eq!(parse_minor_units("330.01", "USD").unwrap(), 33001);
        assert_eq!(parse_minor_units("1000", "JPY").unwrap(), 1000);
        assert!(parse_minor_units("1000.00", "JPY").is_err());
        assert_eq!(parse_minor_units("12.345", "KWD").unwrap(), 12345);
        assert!(parse_minor_units("12.34", "KWD").is_err());
        assert_eq!(
            sanitize_filename("/tmp/invoice-42.pdf").unwrap(),
            "invoice-42.pdf"
        );
        assert!(sanitize_filename("..").is_err());
        assert!(sanitize_filename("").is_err());
    }

    type StoredRecords = Arc<Mutex<HashMap<String, (String, Value, String)>>>;
    type StoredAttachments = Arc<Mutex<HashMap<(String, String), (String, Vec<u8>)>>>;

    #[derive(Clone, Default)]
    struct FakeState {
        calls: Arc<Mutex<Vec<(String, String)>>>,
        bills: StoredRecords,
        payments: StoredRecords,
        credits: StoredRecords,
        attachments: StoredAttachments,
        doc_links: Arc<Mutex<Vec<(String, String)>>>,
        bank_refs: Arc<Mutex<Vec<(String, String)>>>,
        features: Arc<Mutex<Value>>,
        protocol_version: Arc<Mutex<u32>>,
        currency: Arc<Mutex<String>>,
    }

    impl FakeState {
        fn full() -> Self {
            Self {
                features: Arc::new(Mutex::new(json!({
                    "ap_account": true,
                    "credit_adjustments": true,
                    "attachments": true,
                    "document_link": true,
                    "bank_reference": true,
                    "void_bill": "void",
                    "void_payment": "void",
                    "max_segments_per_line": 2
                }))),
                protocol_version: Arc::new(Mutex::new(1)),
                currency: Arc::new(Mutex::new("CAD".into())),
                ..Self::default()
            }
        }
    }

    async fn start_fake(state: FakeState) -> (OpenHttp, tokio::task::JoinHandle<()>) {
        let app = Router::new()
            .route(
                "/v1/capabilities",
                get(|State(s): State<FakeState>, headers: HeaderMap| async move {
                    assert_eq!(headers["authorization"], "Bearer secret-bridge-token");
                    assert_eq!(headers["x-ledger-entity-id"], "acme-us");
                    s.calls
                        .lock()
                        .unwrap()
                        .push(("GET".into(), "/v1/capabilities".into()));
                    let version = *s.protocol_version.lock().unwrap();
                    let currency = s.currency.lock().unwrap().clone();
                    let features = s.features.lock().unwrap().clone();
                    Json(json!({
                        "data": {
                            "protocol_version": version,
                            "entity_name": "Acme Bridge Corp",
                            "currency": currency,
                            "features": features,
                        }
                    }))
                }),
            )
            .route(
                "/v1/catalog/{kind}",
                get(
                    |State(s): State<FakeState>,
                     Path(kind): Path<String>,
                     Query(q): Query<HashMap<String, String>>| async move {
                        let after = q.get("after").cloned();
                        s.calls
                            .lock()
                            .unwrap()
                            .push(("GET".into(), format!("/v1/catalog/{kind}?after={after:?}")));
                        let body = match (kind.as_str(), after.as_deref()) {
                            ("accounts", None) => json!({
                                "data": [
                                    { "id": "acct_100", "number": "1000", "name": "Operating", "account_type": "asset", "sub_type": "bank", "active": true },
                                    { "id": "acct_200", "number": "2000", "name": "Accounts Payable", "account_type": "liability", "active": true }
                                ],
                                "page": { "has_more": true }
                            }),
                            ("accounts", Some("acct_200")) => json!({
                                "data": [
                                    { "id": "acct_500", "number": "5000", "name": "Equipment", "account_type": "expense", "active": true, "required_segment_type_ids": ["loc"] }
                                ],
                                "page": { "has_more": false }
                            }),
                            ("periods", None) => json!({
                                "ledger_start_date": "2025-01-01",
                                "data": [
                                    { "id": "2026-10", "name": "Oct 2026", "start_date": "2026-10-01", "end_date": "2026-10-31", "status": "closed" },
                                    { "id": "2026-11", "name": "Nov 2026", "start_date": "2026-11-01", "end_date": "2026-11-30", "status": "open" }
                                ],
                                "page": { "has_more": false }
                            }),
                            ("vendors", None) => json!({
                                "data": [
                                    { "id": "vend_38", "name": "Allied", "email": "ar@allied.test", "archived": false, "default_expense_account_id": "acct_500", "external_source": "ops", "external_id": "ops_vendor_9" },
                                    { "id": "vend_99", "name": "Old Co", "archived": true }
                                ],
                                "page": { "has_more": false }
                            }),
                            ("segments", None) => json!({
                                "segmentation_enabled": true,
                                "data": [
                                    { "id": "seg_71", "name": "Phoenix", "code": "PHX", "active": true, "accepts_postings": true, "segment_type": { "id": "loc", "name": "Location" } }
                                ],
                                "page": { "has_more": false }
                            }),
                            other => panic!("unexpected catalog read {other:?}"),
                        };
                        (StatusCode::OK, Json(body))
                    },
                ),
            )
            .route(
                "/v1/bills/{key}",
                put(
                    |State(s): State<FakeState>, Path(key): Path<String>, Json(body): Json<Value>| async move {
                        s.calls
                            .lock()
                            .unwrap()
                            .push(("PUT".into(), format!("/v1/bills/{key}")));
                        let mut map = s.bills.lock().unwrap();
                        if let Some((id, existing, status)) = map.get(&key) {
                            if existing != &body {
                                return (
                                    StatusCode::CONFLICT,
                                    Json(json!({ "error": { "code": "BODY_MISMATCH", "message": "secret" } })),
                                );
                            }
                            return (
                                StatusCode::OK,
                                Json(json!({ "data": { "id": id, "external_key": key, "status": status } })),
                            );
                        }
                        let id = format!("bill_{}", map.len() + 81);
                        map.insert(key.clone(), (id.clone(), body, "posted".into()));
                        (
                            StatusCode::CREATED,
                            Json(json!({ "data": { "id": id, "external_key": key, "status": "posted" } })),
                        )
                    },
                ),
            )
            .route(
                "/v1/payments/{key}",
                put(
                    |State(s): State<FakeState>, Path(key): Path<String>, Json(body): Json<Value>| async move {
                        s.calls
                            .lock()
                            .unwrap()
                            .push(("PUT".into(), format!("/v1/payments/{key}")));
                        let mut map = s.payments.lock().unwrap();
                        if let Some((id, existing, status)) = map.get(&key) {
                            if existing != &body {
                                return (
                                    StatusCode::CONFLICT,
                                    Json(json!({ "error": { "code": "CONFLICT" } })),
                                );
                            }
                            return (
                                StatusCode::OK,
                                Json(json!({ "data": { "id": id, "external_key": key, "status": status } })),
                            );
                        }
                        let id = format!("pmt_{}", map.len() + 91);
                        map.insert(key.clone(), (id.clone(), body, "confirmed".into()));
                        (
                            StatusCode::CREATED,
                            Json(json!({ "data": { "id": id, "external_key": key, "status": "confirmed" } })),
                        )
                    },
                ),
            )
            .route(
                "/v1/credit-adjustments/{key}",
                put(
                    |State(s): State<FakeState>, Path(key): Path<String>, Json(body): Json<Value>| async move {
                        s.calls
                            .lock()
                            .unwrap()
                            .push(("PUT".into(), format!("/v1/credit-adjustments/{key}")));
                        let mut map = s.credits.lock().unwrap();
                        if let Some((id, existing, status)) = map.get(&key) {
                            if existing != &body {
                                return (
                                    StatusCode::CONFLICT,
                                    Json(json!({ "error": { "code": "CONFLICT" } })),
                                );
                            }
                            return (
                                StatusCode::OK,
                                Json(json!({ "data": { "id": id, "external_key": key, "status": status } })),
                            );
                        }
                        let id = format!("cred_{}", map.len() + 14);
                        map.insert(key.clone(), (id.clone(), body, "posted".into()));
                        (
                            StatusCode::CREATED,
                            Json(json!({ "data": { "id": id, "external_key": key, "status": "posted" } })),
                        )
                    },
                ),
            )
            .route(
                "/v1/{kind}/{id}/void",
                post(
                    |State(s): State<FakeState>, Path((kind, id)): Path<(String, String)>| async move {
                        s.calls
                            .lock()
                            .unwrap()
                            .push(("POST".into(), format!("/v1/{kind}/{id}/void")));
                        let found = match kind.as_str() {
                            "bills" => {
                                let mut map = s.bills.lock().unwrap();
                                map.values_mut().find(|(rid, _, _)| rid == &id).map(|(_, _, st)| {
                                    *st = "void".into();
                                }).is_some()
                            }
                            "payments" => {
                                let mut map = s.payments.lock().unwrap();
                                map.values_mut().find(|(rid, _, _)| rid == &id).map(|(_, _, st)| {
                                    *st = "void".into();
                                }).is_some()
                            }
                            "credit-adjustments" => {
                                let mut map = s.credits.lock().unwrap();
                                map.values_mut().find(|(rid, _, _)| rid == &id).map(|(_, _, st)| {
                                    *st = "void".into();
                                }).is_some()
                            }
                            _ => false,
                        };
                        if !found {
                            return (
                                StatusCode::NOT_FOUND,
                                Json(json!({ "error": { "code": "CONFLICT" } })),
                            );
                        }
                        (
                            StatusCode::OK,
                            Json(json!({ "data": { "id": id, "status": "void" } })),
                        )
                    },
                ),
            )
            .route(
                "/v1/bills/{key}/document-link",
                put(
                    |State(s): State<FakeState>, Path(key): Path<String>, Json(body): Json<Value>| async move {
                        s.doc_links.lock().unwrap().push((
                            key,
                            body["document_link"].as_str().unwrap().to_owned(),
                        ));
                        (StatusCode::OK, Json(json!({ "data": { "ok": true } })))
                    },
                ),
            )
            .route(
                "/v1/payments/{key}/bank-reference",
                put(
                    |State(s): State<FakeState>, Path(key): Path<String>, Json(body): Json<Value>| async move {
                        s.bank_refs.lock().unwrap().push((
                            key,
                            body["bank_reference"].as_str().unwrap().to_owned(),
                        ));
                        (StatusCode::OK, Json(json!({ "data": { "ok": true } })))
                    },
                ),
            )
            .route(
                "/v1/bills/{id}/attachments/{sha256}",
                put(
                    |State(s): State<FakeState>,
                     Path((id, sha256)): Path<(String, String)>,
                     headers: HeaderMap,
                     bytes: Bytes| async move {
                        let actual_hash = hex::encode(Sha256::digest(bytes.as_ref()));
                        if actual_hash != sha256 {
                            return (
                                StatusCode::CONFLICT,
                                Json(json!({ "error": { "code": "CONFLICT" } })),
                            );
                        }
                        let filename = headers["x-attachment-filename"].to_str().unwrap();
                        if filename.ends_with(".pdf") {
                            assert_eq!(headers["content-type"], "application/pdf");
                        }
                        let mut map = s.attachments.lock().unwrap();
                        let key = (id, sha256);
                        if let Some((att_id, _existing)) = map.get(&key) {
                            return (
                                StatusCode::OK,
                                Json(json!({ "data": { "id": att_id } })),
                            );
                        }
                        let att_id = format!("att_{}", map.len() + 1);
                        map.insert(key, (att_id.clone(), bytes.to_vec()));
                        (
                            StatusCode::CREATED,
                            Json(json!({ "data": { "id": att_id } })),
                        )
                    },
                ),
            )
            .with_state(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = OpenHttp::new_local(&origin, "acme-us", "secret-bridge-token").unwrap();
        (client, task)
    }

    #[tokio::test]
    async fn full_lifecycle_capabilities_catalog_posts_followups_and_voids() {
        let state = FakeState::full();
        let (client, task) = start_fake(state.clone()).await;

        let catalog = client.catalog().await.unwrap();
        assert_eq!(catalog.entity_name.as_deref(), Some("Acme Bridge Corp"));
        assert_eq!(catalog.home_currency.as_deref(), Some("CAD"));
        assert_eq!(catalog.accounts.len(), 3);
        assert_eq!(catalog.accounts[2].required_segment_type_ids, vec!["loc"]);
        assert_eq!(catalog.periods.len(), 2);
        assert_eq!(
            catalog.ledger_start_date,
            NaiveDate::from_ymd_opt(2025, 1, 1)
        );
        assert_eq!(catalog.vendors.len(), 2);
        assert!(catalog.vendors[1].archived);
        assert!(catalog.segmentation_enabled);
        assert_eq!(catalog.segments.len(), 1);
        let features = catalog.open_http_features.clone().unwrap();
        assert_eq!(features.max_segments_per_line, Some(2));

        let client = client.with_features(features);
        // Post bill + idempotent replay + conflict on changed body.
        let bill = sample_bill();
        let posted_bill = client.post_bill(&bill).await.unwrap();
        assert_eq!(posted_bill.external_id, "bill_81");
        assert_eq!(
            client.post_bill(&bill).await.unwrap().external_id,
            "bill_81"
        );
        let mut changed = bill.clone();
        changed.memo = "Changed".into();
        let err = client.post_bill(&changed).await.unwrap_err();
        assert_eq!(err.code, Code::Conflict);
        assert!(!err.detail.contains("secret"));

        // Max segments per line (2) enforced locally without sending.
        let mut too_many = bill.clone();
        too_many.lines[0].department_id = Some("seg_1".into());
        too_many.lines[0].class_id = Some("seg_2".into());
        assert_eq!(
            client.post_bill(&too_many).await.unwrap_err().code,
            Code::MissingField
        );

        // Follow-ups: document link & PDF attachments keyed by content hash
        // (same bytes replay the same ID; distinct bytes with the same filename
        // succeed under distinct SHA-256 keys without conflicting).
        client
            .set_document_link(&bill.external_key, "https://app.payvy.example/bills/1")
            .await
            .unwrap();
        assert_eq!(state.doc_links.lock().unwrap().len(), 1);
        let att_id = client
            .attach_file(&posted_bill.external_id, "invoice.pdf", b"%PDF-1.7 test")
            .await
            .unwrap();
        assert_eq!(att_id, "att_1");
        assert_eq!(
            client
                .attach_file(&posted_bill.external_id, "invoice.pdf", b"%PDF-1.7 test")
                .await
                .unwrap(),
            "att_1"
        );
        let second_att = client
            .attach_file(&posted_bill.external_id, "invoice.pdf", b"%PDF-1.7 diff")
            .await
            .unwrap();
        assert_eq!(second_att, "att_2");

        // Payment + bank reference + credit adjustment.
        let payment = sample_payment();
        let posted_pmt = client.post_payment(&payment).await.unwrap();
        assert_eq!(posted_pmt.external_id, "pmt_91");
        client
            .set_bank_reference(
                &payment.external_key,
                Some(&posted_pmt.external_id),
                "ACH-77",
            )
            .await
            .unwrap();
        assert_eq!(state.bank_refs.lock().unwrap()[0].1, "ACH-77");

        let credit = CreditAdjustment {
            external_key: "payvy:bill-credit:example:1".into(),
            bill_external_id: posted_bill.external_id.clone(),
            paid_on: NaiveDate::from_ymd_opt(2026, 11, 20).unwrap(),
            credits: vec![CreditLine {
                credit_id: Uuid::new_v4(),
                credit_number: "CM-1".into(),
                amount_cents: 2000,
            }],
        };
        let posted_credit = client.post_credit_adjustment(&credit).await.unwrap();
        assert_eq!(posted_credit.external_id, "cred_14");
        assert_eq!(
            client
                .post_credit_adjustment(&credit)
                .await
                .unwrap()
                .external_id,
            "cred_14"
        );

        // Idempotent voids (credit + payment + bill, repeated twice each).
        client
            .void_credit_adjustment(&posted_credit.external_id)
            .await
            .unwrap();
        client
            .void_credit_adjustment(&posted_credit.external_id)
            .await
            .unwrap();
        client.void_payment(&posted_pmt.external_id).await.unwrap();
        client.void_payment(&posted_pmt.external_id).await.unwrap();
        client.void_bill(&posted_bill.external_id).await.unwrap();
        client.void_bill(&posted_bill.external_id).await.unwrap();

        // Re-posting an already voided bill is refused as conflict.
        assert_eq!(
            client.post_bill(&bill).await.unwrap_err().code,
            Code::Conflict
        );

        task.abort();
    }

    #[tokio::test]
    async fn disabled_optional_capabilities_return_unsupported_without_network_calls() {
        let state = FakeState::full();
        let (client, task) = start_fake(state.clone()).await;
        let client = client.with_features(OpenHttpFeatures {
            ap_account: false,
            credit_adjustments: false,
            attachments: false,
            document_link: false,
            bank_reference: false,
            void_bill: VoidMode::Unsupported,
            void_payment: VoidMode::Unsupported,
            max_segments_per_line: Some(0),
        });
        assert_eq!(
            client
                .set_document_link("payvy:bill:x", "https://app.payvy.example")
                .await
                .unwrap_err()
                .code,
            Code::Unsupported
        );
        assert_eq!(
            client
                .set_bank_reference("payvy:payment:x", None, "ref")
                .await
                .unwrap_err()
                .code,
            Code::Unsupported
        );
        assert_eq!(
            client
                .attach_file("bill_1", "inv.pdf", b"%PDF")
                .await
                .unwrap_err()
                .code,
            Code::Unsupported
        );
        assert_eq!(
            client
                .post_credit_adjustment(&CreditAdjustment {
                    external_key: "payvy:bill-credit:x:1".into(),
                    bill_external_id: "bill_1".into(),
                    paid_on: NaiveDate::from_ymd_opt(2026, 11, 20).unwrap(),
                    credits: vec![CreditLine {
                        credit_id: Uuid::new_v4(),
                        credit_number: "CM-1".into(),
                        amount_cents: 100,
                    }],
                })
                .await
                .unwrap_err()
                .code,
            Code::Unsupported
        );
        assert_eq!(
            client
                .void_credit_adjustment("cred_1")
                .await
                .unwrap_err()
                .code,
            Code::Unsupported
        );
        assert_eq!(
            client.void_payment("pmt_1").await.unwrap_err().code,
            Code::Unsupported
        );
        assert_eq!(
            client.void_bill("bill_1").await.unwrap_err().code,
            Code::Unsupported
        );
        assert!(state.calls.lock().unwrap().is_empty());
        task.abort();
    }

    #[tokio::test]
    async fn unsupported_protocol_version_and_delete_void_mode_are_refused() {
        let state = FakeState::full();
        *state.protocol_version.lock().unwrap() = 2;
        let (client, task) = start_fake(state).await;
        assert_eq!(
            client.probe_capabilities().await.unwrap_err().code,
            Code::Unsupported
        );
        task.abort();

        // Protocol v1 only defines POST .../void, so "delete" void mode is refused.
        let state = FakeState::full();
        *state.features.lock().unwrap() = json!({
            "void_bill": "delete",
            "void_payment": "void"
        });
        let (client, task) = start_fake(state).await;
        assert_eq!(
            client.probe_capabilities().await.unwrap_err().code,
            Code::Unsupported
        );
        // Even if constructed directly with Delete, void_bill refuses without sending.
        let client = client.with_features(OpenHttpFeatures {
            void_bill: VoidMode::Delete,
            void_payment: VoidMode::Delete,
            ..OpenHttpFeatures::default()
        });
        assert_eq!(
            client.void_bill("bill_1").await.unwrap_err().code,
            Code::Unsupported
        );
        assert_eq!(
            client.void_payment("pmt_1").await.unwrap_err().code,
            Code::Unsupported
        );
        task.abort();
    }

    #[tokio::test]
    async fn pinned_client_connects_directly_to_the_checked_address() {
        let seen_host = Arc::new(Mutex::new(None::<String>));
        let app = Router::new().route(
            "/v1/capabilities",
            get({
                let seen_host = seen_host.clone();
                move |headers: HeaderMap| {
                    let seen_host = seen_host.clone();
                    async move {
                        *seen_host.lock().unwrap() = headers
                            .get("host")
                            .and_then(|v| v.to_str().ok())
                            .map(str::to_owned);
                        Json(json!({
                            "data": { "protocol_version": 1, "entity_name": "Pinned Co" }
                        }))
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        // `.invalid` never resolves via DNS (RFC 2606); succeeding proves reqwest
        // connected directly to the pinned SocketAddr without re-resolving.
        let origin = format!("http://pinned-ledger.invalid:{}", addr.port());
        let client = OpenHttp::new_local_pinned(&origin, "acme-us", "tok", addr).unwrap();
        let caps = client.probe_capabilities().await.unwrap();
        assert_eq!(caps.entity_name.as_deref(), Some("Pinned Co"));
        assert_eq!(
            seen_host.lock().unwrap().as_deref(),
            Some(format!("pinned-ledger.invalid:{}", addr.port()).as_str())
        );
        task.abort();
    }

    #[tokio::test]
    async fn slow_drip_catalog_server_is_cut_off_by_overall_timeout() {
        let app = Router::new().fallback(any(|req: Request| async move {
            if req.uri().path() == "/v1/capabilities" {
                return Json(json!({ "data": { "protocol_version": 1 } }));
            }
            // Simulate a hostile server dripping pages slower than the sync budget.
            tokio::time::sleep(Duration::from_millis(80)).await;
            Json(json!({
                "data": [{ "id": 1, "account_type": "expense", "active": true }],
                "page": { "has_more": false }
            }))
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = OpenHttp::new_local(&origin, "acme-us", "tok")
            .unwrap()
            .with_catalog_timeout(Duration::from_millis(120));
        let started = tokio::time::Instant::now();
        let err = client.catalog().await.unwrap_err();
        assert_eq!(err.code, Code::Timeout);
        assert!(err.detail.contains("timed out"), "{}", err.detail);
        assert!(started.elapsed() < Duration::from_secs(2));
        task.abort();
    }

    #[tokio::test]
    async fn timeout_followed_by_retry_with_same_key_replays_without_duplicate() {
        let attempts = Arc::new(Mutex::new(0usize));
        let stored = Arc::new(Mutex::new(HashMap::<String, String>::new()));
        let app = Router::new().route(
            "/v1/bills/{key}",
            put({
                let attempts = attempts.clone();
                let stored = stored.clone();
                move |Path(key): Path<String>, Json(_body): Json<Value>| {
                    let attempts = attempts.clone();
                    let stored = stored.clone();
                    async move {
                        let mut count = attempts.lock().unwrap();
                        *count += 1;
                        let n = *count;
                        drop(count);
                        // First attempt commits the bill on the ledger side, then
                        // drops/times out before confirming (504 Gateway Timeout).
                        let mut map = stored.lock().unwrap();
                        let id = map
                            .entry(key.clone())
                            .or_insert_with(|| "bill_81".into())
                            .clone();
                        if n == 1 {
                            return (
                                StatusCode::GATEWAY_TIMEOUT,
                                Json(json!({ "error": { "code": "TIMEOUT" } })),
                            );
                        }
                        (
                            StatusCode::OK,
                            Json(json!({
                                "data": { "id": id, "external_key": key, "status": "posted" }
                            })),
                        )
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = OpenHttp::new_local(&origin, "acme-us", "tok").unwrap();
        let bill = sample_bill();

        let err = client.post_bill(&bill).await.unwrap_err();
        assert_eq!(err.code, Code::Timeout);

        let posted = client.post_bill(&bill).await.unwrap();
        assert_eq!(posted.external_id, "bill_81");
        assert_eq!(posted.external_key, bill.external_key);
        assert_eq!(stored.lock().unwrap().len(), 1);
        assert_eq!(*attempts.lock().unwrap(), 2);
        task.abort();
    }

    #[tokio::test]
    async fn catalog_pagination_guards_enforce_strict_ordering_and_type_consistency() {
        // 1. Non-increasing string IDs are refused.
        let app = Router::new().fallback(any(|req: Request| async move {
            if req.uri().path() == "/v1/capabilities" {
                return Json(json!({ "data": { "protocol_version": 1 } }));
            }
            Json(json!({
                "data": [{ "id": "acct_b", "account_type": "expense" }],
                "page": { "has_more": true }
            }))
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = OpenHttp::new_local(&origin, "acme-us", "tok").unwrap();
        let err = client.catalog().await.unwrap_err();
        assert!(err.detail.contains("don't increase"), "{}", err.detail);
        task.abort();

        // 2. Mixed integer and string IDs in one list are refused.
        let app = Router::new().fallback(any(|req: Request| async move {
            if req.uri().path() == "/v1/capabilities" {
                return Json(json!({ "data": { "protocol_version": 1 } }));
            }
            Json(json!({
                "data": [
                    { "id": 1, "account_type": "expense" },
                    { "id": "2", "account_type": "expense" }
                ],
                "page": { "has_more": false }
            }))
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = OpenHttp::new_local(&origin, "acme-us", "tok").unwrap();
        let err = client.catalog().await.unwrap_err();
        assert!(err.detail.contains("mixed id types"), "{}", err.detail);
        task.abort();

        // 3. Page returning more rows than requested limit (> 100) is refused.
        let too_many_rows: Vec<Value> = (1..=101)
            .map(|i| json!({ "id": i, "account_type": "expense", "active": true }))
            .collect();
        let app = Router::new().fallback(any(move |req: Request| {
            let too_many_rows = too_many_rows.clone();
            async move {
                if req.uri().path() == "/v1/capabilities" {
                    return Json(json!({ "data": { "protocol_version": 1 } }));
                }
                Json(json!({
                    "data": too_many_rows,
                    "page": { "has_more": false }
                }))
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = OpenHttp::new_local(&origin, "acme-us", "tok").unwrap();
        let err = client.catalog().await.unwrap_err();
        assert_eq!(err.code, Code::Timeout);
        assert!(
            err.detail.contains("more rows than requested"),
            "{}",
            err.detail
        );
        task.abort();

        // 4. Oversized (> 128 KiB) catalog page is refused as Timeout.
        let big = "x".repeat(MAX_CATALOG_PAGE_BYTES + 1024);
        let app = Router::new().fallback(any(move |req: Request| {
            let big = big.clone();
            async move {
                if req.uri().path() == "/v1/capabilities" {
                    return (
                        StatusCode::OK,
                        r#"{"data":{"protocol_version":1}}"#.to_owned(),
                    );
                }
                (StatusCode::OK, big)
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = OpenHttp::new_local(&origin, "acme-us", "tok").unwrap();
        assert_eq!(client.catalog().await.unwrap_err().code, Code::Timeout);
        task.abort();

        // 5. Exceeding MAX_CATALOG_PAGES (200) is refused.
        let app = Router::new().fallback(any(
            |Query(q): Query<HashMap<String, String>>, req: Request| async move {
                if req.uri().path() == "/v1/capabilities" {
                    return Json(json!({ "data": { "protocol_version": 1 } }));
                }
                let next = q
                    .get("after")
                    .and_then(|s| s.parse::<i64>().ok())
                    .unwrap_or(0)
                    + 1;
                Json(json!({
                    "data": [{ "id": next, "account_type": "expense", "active": true }],
                    "page": { "has_more": true }
                }))
            },
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = OpenHttp::new_local(&origin, "acme-us", "tok").unwrap();
        let err = client.catalog().await.unwrap_err();
        assert!(err.detail.contains("more than 200 pages"), "{}", err.detail);
        task.abort();
    }

    #[tokio::test]
    async fn errors_and_redirects_never_echo_upstream_prose() {
        for (status, code, expected) in [
            (StatusCode::UNAUTHORIZED, "UNAUTHORIZED", Code::NeedsAuth),
            (StatusCode::FORBIDDEN, "NEEDS_AUTH", Code::NeedsAuth),
            (StatusCode::FOUND, "", Code::NeedsAuth),
            (
                StatusCode::TOO_MANY_REQUESTS,
                "RATE_LIMITED",
                Code::Concurrency,
            ),
            (StatusCode::CONFLICT, "PERIOD_CLOSED", Code::PeriodClosed),
            (
                StatusCode::UNPROCESSABLE_ENTITY,
                "UNKNOWN_ACCOUNT",
                Code::UnknownAccount,
            ),
            (
                StatusCode::UNPROCESSABLE_ENTITY,
                "VENDOR_UNLINKED",
                Code::VendorUnlinked,
            ),
            (StatusCode::UNPROCESSABLE_ENTITY, "CURRENCY", Code::Currency),
            (
                StatusCode::CONFLICT,
                "DUPLICATE_INVOICE",
                Code::DuplicateInvoice,
            ),
            (
                StatusCode::UNPROCESSABLE_ENTITY,
                "VALIDATION_ERROR",
                Code::MissingField,
            ),
            (
                StatusCode::NOT_IMPLEMENTED,
                "NOT_SUPPORTED",
                Code::Unsupported,
            ),
            (StatusCode::BAD_GATEWAY, "OOPS", Code::Timeout),
        ] {
            let app = Router::new().fallback(any(move || async move {
                (
                    status,
                    Json(json!({
                        "error": {
                            "code": code,
                            "message": "secret-token BANK_ACCOUNT_999"
                        }
                    })),
                )
            }));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let origin = format!("http://{}", listener.local_addr().unwrap());
            let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let client = OpenHttp::new_local(&origin, "acme-us", "tok").unwrap();
            let err = client.post_bill(&sample_bill()).await.unwrap_err();
            assert_eq!(err.code, expected, "{status} {code}");
            assert!(!err.detail.contains("secret-token"));
            assert!(!err.detail.contains("BANK_ACCOUNT"));
            task.abort();
        }
    }
}
