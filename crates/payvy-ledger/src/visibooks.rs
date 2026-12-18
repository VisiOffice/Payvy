//! VisiBooks recording transport. No payment rail, credential logging, or redirects.
use crate::{
    BillBody, Capabilities, Catalog, Code, Ledger, LedgerError, PaymentBody, Posted, Provider,
    http_transport::{
        self, CATALOG_PAGE_LIMIT, CATALOG_SYNC_TIMEOUT, MAX_CATALOG_PAGE_BYTES, MAX_CATALOG_PAGES,
        MAX_CATALOG_ROWS_PER_LIST, MAX_WRITE_BYTES, parse_account, parse_period, parse_segment,
        parse_vendor, text, unreadable, validate_external_key as key,
    },
};
use reqwest::{Client, Method, Url, header::HeaderName};
use serde_json::{Value, json};
use std::{future::Future, net::SocketAddr, pin::Pin};

type Call<'a, T> = Pin<Box<dyn Future<Output = Result<T, LedgerError>> + Send + 'a>>;

const LABEL: &str = "VisiBooks";
const ENTITY_HEADER: HeaderName = HeaderName::from_static("x-books-entity-id");

pub struct VisiBooks {
    client: Client,
    base: Url,
    entity: String,
}

impl VisiBooks {
    /// HTTPS origin only. Credentials are installed as a sensitive header and
    /// never exposed through Debug or provider error messages.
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

    /// A loopback origin over plain HTTP, for development and tests
    /// against a local VisiAPI. Refuses anything that isn't loopback.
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

    fn build(
        origin: &str,
        entity: &str,
        token: &str,
        local_test: bool,
        pinned: Option<SocketAddr>,
    ) -> Result<Self, LedgerError> {
        let base = http_transport::parse_origin(origin, local_test, pinned, LABEL)?;
        id(entity)?;
        if !token.starts_with("vk_") || token.trim() != token {
            return Err(LedgerError::new(
                Code::NeedsAuth,
                "Provide a VisiBooks API key",
            ));
        }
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
            entity: entity.into(),
        })
    }

    async fn request(&self, method: Method, path: &str, body: Value) -> Result<Value, LedgerError> {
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

    /// One page of a read. Pages are larger than post answers (up to 100
    /// rows), so the cap is 128 KiB; it is still a cap.
    async fn read(&self, path: &str) -> Result<Value, LedgerError> {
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

    /// Every row of a list, following `page.has_more` with `after=<last id>`.
    /// Ids must strictly increase, pages cannot exceed the requested limit,
    /// and reads are capped at 200 pages and 20,000 rows without cloning pages.
    async fn read_all(&self, path: &str) -> Result<(Vec<Value>, Value), LedgerError> {
        let mut rows = Vec::new();
        let mut first = Value::Null;
        let mut after: Option<i64> = None;
        let joiner = if path.contains('?') { '&' } else { '?' };
        for _ in 0..MAX_CATALOG_PAGES {
            let url = match after {
                Some(id) => format!("{path}{joiner}limit={CATALOG_PAGE_LIMIT}&after={id}"),
                None => format!("{path}{joiner}limit={CATALOG_PAGE_LIMIT}"),
            };
            let mut page = self.read(&url).await?;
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
                let id = row
                    .get("id")
                    .and_then(Value::as_i64)
                    .ok_or_else(|| unreadable(LABEL, "a row without an id"))?;
                if after.is_some_and(|last| id <= last) {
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
        let result = self.request(Method::PUT, path, body).await?;
        if result.pointer("/data/external_id").and_then(Value::as_str) != Some(key) {
            return Err(LedgerError::new(
                Code::Conflict,
                "VisiBooks returned a different external key",
            ));
        }
        let external_id = result
            .pointer("/data/id")
            .and_then(Value::as_i64)
            .filter(|v| *v > 0)
            .ok_or_else(|| {
                LedgerError::new(
                    Code::Timeout,
                    "VisiBooks did not return a record ID; retry the same request",
                )
            })?;
        match result.pointer("/data/status").and_then(Value::as_str) {
            Some("posted" | "matched" | "approved" | "partially_paid" | "closed" | "confirmed") => {
            }
            _ => {
                return Err(LedgerError::new(
                    Code::Conflict,
                    "VisiBooks record is not posted or has been voided",
                ));
            }
        }
        Ok(Posted {
            external_id: external_id.to_string(),
            external_key: key.into(),
        })
    }

    async fn void_record(&self, kind: &str, external_id: &str) -> Result<(), LedgerError> {
        let record_id = id(external_id)?;
        let result = self
            .request(
                Method::POST,
                &format!("/api/v1/books/payvy/{kind}/{record_id}/void"),
                json!({}),
            )
            .await?;
        if result.pointer("/data/id").and_then(Value::as_i64) != Some(record_id)
            || result.pointer("/data/status").and_then(Value::as_str) != Some("void")
        {
            return Err(LedgerError::new(
                Code::Conflict,
                "VisiBooks did not confirm the requested void",
            ));
        }
        Ok(())
    }
}

impl Ledger for VisiBooks {
    fn capabilities(&self) -> Capabilities {
        Provider::Visibooks.capabilities()
    }

    fn post_credit_adjustment<'a>(
        &'a self,
        _body: &'a crate::CreditAdjustment,
    ) -> Call<'a, Posted> {
        Box::pin(async {
            Err(LedgerError::new(
                Code::Unsupported,
                "Vendor credit adjustments are not supported by this ledger",
            ))
        })
    }

    fn post_bill<'a>(&'a self, body: &'a BillBody) -> Call<'a, Posted> {
        Box::pin(async move {
            self.check_entity(&body.subsidiary_id)?;
            key(&body.external_key)?;
            // VisiBooks requires a date; an undated invoice is due on its
            // invoice date for this ledger export, without editing Payvy's bill.
            let due = body.due_date.as_ref().unwrap_or(&body.invoice_date);
            // Posted at payment, the bill carries the payment date.
            let issue = body.post_date.as_ref().unwrap_or(&body.invoice_date);
            let mut lines = Vec::new();
            for line in &body.lines {
                // Configured dimensions must name actual VisiBooks segment IDs.
                // Native bill lines currently carry one segment. Never discard
                // a second dimension or infer a segment from an arbitrary label.
                let segments: Vec<_> = [&line.department_id, &line.class_id, &line.location_id]
                    .into_iter()
                    .flatten()
                    .chain(line.segment_ids.iter())
                    .collect();
                if segments.len() > 1 {
                    return Err(missing(
                        "VisiBooks currently supports one segment per bill line",
                    ));
                }
                let mut value = json!({ "account_id": id(&line.account_id)?, "amount_cents": cents(&line.amount)?, "description": line.memo });
                if let Some(segment) = segments.first() {
                    value["segment_id"] = json!(id(segment)?);
                }
                lines.push(value);
            }
            let mut bill = json!({ "contact_id": id(&body.vendor_external_id)?, "vendor_invoice_number": body.invoice_number,
                "issue_date": issue, "due_date": due, "currency": body.currency, "notes": body.memo, "lines": lines });
            if let Some(period) = &body.service_period {
                bill["service_period"] =
                    json!({ "starts_on": period.starts_on, "ends_on": period.ends_on });
            }
            let request = json!({ "bill": bill });
            self.posted(
                &format!(
                    "/api/v1/books/bills/by_external/payvy/{}",
                    body.external_key
                ),
                request,
                &body.external_key,
            )
            .await
        })
    }

    fn post_payment<'a>(&'a self, body: &'a PaymentBody) -> Call<'a, Posted> {
        Box::pin(async move {
            self.check_entity(&body.subsidiary_id)?;
            key(&body.external_key)?;
            let method = match body.memo.as_str() {
                "ach" => "ach",
                "wire" | "domestic_wire" => "wire",
                "check" => "check",
                "card" => "card",
                "real_time_payment" | "other" => "other",
                _ => return Err(missing("Select a supported payment method")),
            };
            let amount = cents(&body.amount)?;
            let request = json!({ "payment": { "contact_id": id(&body.vendor_external_id)?, "bank_account_id": id(&body.account_id)?,
                "method": method, "paid_on": body.tran_date, "currency": body.currency, "amount_cents": amount,
                "applications": [{ "bill_id": id(&body.bill_external_id)?, "amount_cents": amount }] }});
            self.posted(
                &format!(
                    "/api/v1/books/vendor_payments/by_external/payvy/{}",
                    body.external_key
                ),
                request,
                &body.external_key,
            )
            .await
        })
    }

    fn set_document_link<'a>(&'a self, bill_external_key: &'a str, url: &'a str) -> Call<'a, ()> {
        Box::pin(async move {
            key(bill_external_key)?;
            self.request(
                Method::PUT,
                &format!("/api/v1/books/bills/by_external/payvy/{bill_external_key}/document_link"),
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
            key(payment_external_key)?;
            self.request(
                Method::PUT,
                &format!("/api/v1/books/vendor_payments/by_external/payvy/{payment_external_key}/bank_reference"),
                json!({ "bank_reference": reference }),
            )
            .await?;
            Ok(())
        })
    }

    fn void_credit_adjustment<'a>(&'a self, _external_id: &'a str) -> Call<'a, ()> {
        Box::pin(async {
            Err(LedgerError::new(
                Code::Unsupported,
                "Vendor credit adjustments are not supported by this ledger",
            ))
        })
    }

    fn void_bill<'a>(&'a self, external_id: &'a str) -> Call<'a, ()> {
        Box::pin(self.void_record("bills", external_id))
    }
    fn void_payment<'a>(&'a self, external_id: &'a str) -> Call<'a, ()> {
        Box::pin(self.void_record("vendor_payments", external_id))
    }
    fn attach_file<'a>(
        &'a self,
        _bill: &'a str,
        _name: &'a str,
        _bytes: &'a [u8],
    ) -> Call<'a, String> {
        Box::pin(async { Err(missing("VisiBooks file attachment is not implemented yet")) })
    }

    fn catalog<'a>(&'a self) -> Call<'a, Catalog> {
        Box::pin(async move {
            tokio::time::timeout(CATALOG_SYNC_TIMEOUT, async move {
                let (accounts, _) = self.read_all("/api/v1/books/accounts").await?;
                let (periods, periods_page) = self.read_all("/api/v1/books/periods").await?;
                let (mut vendors, _) = self
                    .read_all("/api/v1/books/contacts?contact_type=vendor")
                    .await?;
                let (both, _) = self
                    .read_all("/api/v1/books/contacts?contact_type=both")
                    .await?;
                vendors.extend(both);
                let (segments, segments_page) = self.read_all("/api/v1/books/segments").await?;
                Ok(Catalog {
                    home_currency: text(&periods_page, "currency"),
                    entity_name: text(&periods_page, "entity_name"),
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
                    open_http_features: None,
                })
            })
            .await
            .map_err(|_| {
                LedgerError::new(
                    Code::Timeout,
                    "VisiBooks catalog sync timed out; try the sync again",
                )
            })?
        })
    }
}

fn missing(message: &str) -> LedgerError {
    LedgerError::new(Code::MissingField, message)
}
fn id(value: &str) -> Result<i64, LedgerError> {
    if value.is_empty() || !value.bytes().all(|c| c.is_ascii_digit()) {
        return Err(missing("VisiBooks IDs must be positive integers"));
    }
    value
        .parse::<i64>()
        .ok()
        .filter(|v| *v > 0)
        .ok_or_else(|| missing("Invalid VisiBooks ID"))
}
fn cents(value: &str) -> Result<i64, LedgerError> {
    let (whole, fraction) = value
        .split_once('.')
        .ok_or_else(|| missing("Expected a two-decimal amount"))?;
    if whole.is_empty()
        || !whole.bytes().all(|b| b.is_ascii_digit())
        || fraction.len() != 2
        || !fraction.bytes().all(|b| b.is_ascii_digit())
    {
        return Err(missing(
            "VisiBooks currently requires positive two-decimal line amounts",
        ));
    }
    whole
        .parse::<i64>()
        .ok()
        .and_then(|v| v.checked_mul(100))
        .and_then(|v| v.checked_add(fraction.parse::<i64>().ok()?))
        .filter(|v| *v > 0)
        .ok_or_else(|| missing("Amount is zero or exceeds the supported range"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::BillLineBody;
    use axum::{Json, Router, extract::State, http::StatusCode, routing::any};
    use chrono::NaiveDate;
    use reqwest::header;
    use std::sync::{Arc, Mutex};

    fn bill() -> BillBody {
        BillBody {
            external_key: "payvy:bill:example".into(),
            post_date: None,
            ap_account_id: None,
            service_period: None,
            vendor_external_id: "38".into(),
            subsidiary_id: "12".into(),
            invoice_number: "ALLIED-123".into(),
            invoice_date: "2026-11-12".into(),
            due_date: Some("2026-11-26".into()),
            memo: "Rental".into(),
            currency: "USD".into(),
            lines: vec![BillLineBody {
                segment_ids: vec![],
                account_id: "500".into(),
                amount: "330.01".into(),
                memo: "Container".into(),
                department_id: None,
                class_id: None,
                location_id: Some("71".into()),
            }],
        }
    }

    async fn mock(
        status: StatusCode,
        response: Value,
    ) -> (
        VisiBooks,
        Arc<Mutex<Vec<Value>>>,
        tokio::task::JoinHandle<()>,
    ) {
        let received = Arc::new(Mutex::new(Vec::<Value>::new()));
        let app = Router::new()
            .fallback(any({
                let response = response.clone();
                move |State(calls): State<Arc<Mutex<Vec<Value>>>>,
                      headers: header::HeaderMap,
                      Json(body): Json<Value>| {
                    let response = response.clone();
                    async move {
                        assert_eq!(headers["authorization"], "Bearer vk_test-only");
                        assert_eq!(headers["x-books-entity-id"], "12");
                        calls.lock().unwrap().push(body);
                        (status, Json(response))
                    }
                }
            }))
            .with_state(received.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (
            VisiBooks::build(&origin, "12", "vk_test-only", true, None).unwrap(),
            received,
            task,
        )
    }

    #[test]
    fn origins_ids_and_amounts_fail_closed() {
        for origin in [
            "http://example.com",
            "https://user:secret@example.com",
            "https://example.com/path",
            "https://example.com/?key=secret",
        ] {
            assert!(VisiBooks::new(origin, "12", "vk_test-only").is_err());
        }
        for amount in [
            "-1.00",
            "0.00",
            "1.001",
            "NaN",
            "92233720368547758.08",
            "1e2.00",
        ] {
            assert!(cents(amount).is_err());
        }
        assert_eq!(cents("92233720368547758.07").unwrap(), i64::MAX);
        assert_eq!(cents("330.01").unwrap(), 33001);
        assert!(key("../../other").is_err());
        assert!(id("38/path").is_err());
    }

    #[tokio::test]
    async fn bill_translation_preserves_cents_and_segment_and_refuses_lost_coding() {
        let (client, calls, task) = mock(
            StatusCode::CREATED,
            json!({"data":{"id":81,"external_id":"payvy:bill:example","status":"posted"}}),
        )
        .await;
        let posted = client.post_bill(&bill()).await.unwrap();
        assert_eq!(posted.external_id, "81");
        assert_eq!(
            calls.lock().unwrap()[0]["bill"]["lines"][0],
            json!({"account_id":500,"amount_cents":33001,"description":"Container","segment_id":71})
        );
        let mut changed = bill();
        changed.lines[0].class_id = Some("72".into());
        assert_eq!(
            client.post_bill(&changed).await.unwrap_err().code,
            Code::MissingField
        );
        changed = bill();
        changed.subsidiary_id = "13".into();
        assert!(client.post_bill(&changed).await.is_err());
        assert_eq!(calls.lock().unwrap().len(), 1);
        task.abort();
    }

    #[tokio::test]
    async fn due_date_uses_the_invoice_date_only_when_absent() {
        let (client, calls, task) = mock(
            StatusCode::CREATED,
            json!({"data":{"id":81,"external_id":"payvy:bill:example","status":"posted"}}),
        )
        .await;
        let explicit = bill();
        client.post_bill(&explicit).await.unwrap();
        let mut undated = explicit.clone();
        undated.due_date = None;
        client.post_bill(&undated).await.unwrap();
        let calls = calls.lock().unwrap();
        assert_eq!(calls[0]["bill"]["due_date"], "2026-11-26");
        assert_eq!(calls[1]["bill"]["due_date"], undated.invoice_date);
        assert!(undated.due_date.is_none());
        task.abort();
    }

    #[tokio::test]
    async fn provider_errors_are_typed_without_echoing_private_response_text() {
        for (status, code, expected) in [
            (401, "UNAUTHORIZED", Code::NeedsAuth),
            (409, "PERIOD_CLOSED", Code::PeriodClosed),
            (422, "UNKNOWN_ACCOUNT", Code::UnknownAccount),
            (409, "BODY_MISMATCH", Code::Conflict),
            (409, "BUSY", Code::Concurrency),
            (502, "oops", Code::Timeout),
        ] {
            let (client, _, task) = mock(
                StatusCode::from_u16(status).unwrap(),
                json!({"error":{"code":code,"message":"vk_secret BANK DETAILS"}}),
            )
            .await;
            let error = client.post_bill(&bill()).await.unwrap_err();
            assert_eq!(error.code, expected);
            assert!(!error.to_string().contains("secret"));
            assert!(!error.to_string().contains("BANK"));
            task.abort();
        }
    }

    #[tokio::test]
    async fn redirects_and_voided_or_wrong_record_responses_are_not_success() {
        for (status, response) in [
            (StatusCode::FOUND, json!({})),
            (
                StatusCode::OK,
                json!({"data":{"id":81,"external_id":"other","status":"posted"}}),
            ),
            (
                StatusCode::OK,
                json!({"data":{"id":81,"external_id":"payvy:bill:example","status":"void"}}),
            ),
        ] {
            let (client, _, task) = mock(status, response).await;
            assert!(client.post_bill(&bill()).await.is_err());
            task.abort();
        }
    }

    #[tokio::test]
    async fn payments_record_one_application_and_void_checks_the_returned_identity() {
        let (client, calls, task) = mock(
            StatusCode::CREATED,
            json!({"data":{"id":91,"external_id":"payvy:payment:example","status":"confirmed"}}),
        )
        .await;
        let payment = PaymentBody {
            external_key: "payvy:payment:example".into(),
            bill_external_id: "81".into(),
            vendor_external_id: "38".into(),
            subsidiary_id: "12".into(),
            account_id: "600".into(),
            ap_account_id: None,
            bank_account_type: Some("bank".into()),
            tran_date: "2026-11-12".into(),
            memo: "ach".into(),
            currency: "USD".into(),
            amount: "330.01".into(),
        };
        for (source, expected) in [
            ("ach", "ach"),
            ("check", "check"),
            ("wire", "wire"),
            ("card", "card"),
            ("domestic_wire", "wire"),
            ("real_time_payment", "other"),
            ("other", "other"),
        ] {
            let mut input = payment.clone();
            input.memo = source.into();
            client.post_payment(&input).await.unwrap();
            assert_eq!(
                calls.lock().unwrap().last().unwrap()["payment"]["method"],
                expected
            );
        }
        let mut unsupported = payment.clone();
        unsupported.memo = "crypto".into();
        assert_eq!(
            client.post_payment(&unsupported).await.unwrap_err().code,
            Code::MissingField
        );
        assert_eq!(calls.lock().unwrap().len(), 7);
        assert_eq!(
            calls.lock().unwrap()[0]["payment"]["applications"],
            json!([{"bill_id":81,"amount_cents":33001}])
        );
        task.abort();
        let (client, _, task) =
            mock(StatusCode::OK, json!({"data":{"id":91,"status":"void"}})).await;
        client.void_payment("91").await.unwrap();
        assert!(client.void_payment("92").await.is_err());
        task.abort();
    }

    /// Run only against the isolated Rails test server prepared by
    /// docs/visibooks-adapter.md. The JSON file contains disposable test keys.
    #[tokio::test]
    #[ignore = "requires the isolated local VisiAPI test server"]
    async fn local_visiapi_contract() {
        let path = std::env::var("PAYVY_VISIBOOKS_TEST_FIXTURE").expect("fixture path");
        let fixture: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        let get = |key: &str| fixture[key].as_str().unwrap();
        let client =
            VisiBooks::build(get("origin"), get("entity"), get("token"), true, None).unwrap();
        for method in [
            "ach",
            "check",
            "wire",
            "card",
            "domestic_wire",
            "real_time_payment",
            "other",
        ] {
            let mut body = bill();
            body.due_date = None;
            body.external_key = format!("payvy:bill:{}", uuid::Uuid::new_v4());
            body.invoice_number = body.external_key.clone();
            body.vendor_external_id = get("vendor").into();
            body.subsidiary_id = get("entity").into();
            body.lines[0].account_id = get("expense").into();
            body.lines[0].location_id = None;
            let posted = client.post_bill(&body).await.unwrap();
            assert_eq!(
                client.post_bill(&body).await.unwrap().external_id,
                posted.external_id
            );
            let mut changed = body.clone();
            changed.memo = "Changed".into();
            assert_eq!(
                client.post_bill(&changed).await.unwrap_err().code,
                Code::Conflict
            );
            let payment = PaymentBody {
                external_key: format!("payvy:payment:{}", uuid::Uuid::new_v4()),
                bill_external_id: posted.external_id.clone(),
                vendor_external_id: body.vendor_external_id.clone(),
                subsidiary_id: body.subsidiary_id.clone(),
                account_id: get("bank").into(),
                ap_account_id: None,
                bank_account_type: Some("bank".into()),
                tran_date: body.invoice_date.clone(),
                memo: method.into(),
                currency: "USD".into(),
                amount: "330.01".into(),
            };
            let paid = client.post_payment(&payment).await.unwrap();
            assert_eq!(
                client.post_payment(&payment).await.unwrap().external_id,
                paid.external_id
            );
            assert_eq!(
                client
                    .void_bill(&posted.external_id)
                    .await
                    .unwrap_err()
                    .code,
                Code::Conflict
            );
            client.void_payment(&paid.external_id).await.unwrap();
            client.void_payment(&paid.external_id).await.unwrap();
            client.void_bill(&posted.external_id).await.unwrap();
            client.void_bill(&posted.external_id).await.unwrap();
        }
    }

    #[tokio::test]
    async fn service_period_and_followup_calls_hit_their_endpoints() {
        let (books, received, task) = mock(
            StatusCode::OK,
            json!({ "data": { "id": 88, "external_id": "payvy:bill:example", "status": "posted" } }),
        )
        .await;
        let mut body = bill();
        body.service_period = Some(crate::ServicePeriod {
            starts_on: "2026-11-01".into(),
            ends_on: "2026-11-30".into(),
        });
        books.post_bill(&body).await.unwrap();
        books
            .set_document_link("payvy:bill:example", "https://app.payvy.com/bills/abc")
            .await
            .unwrap();
        books
            .set_bank_reference("payvy:payment:example", None, "ach-123")
            .await
            .unwrap();
        task.abort();
        let calls = received.lock().unwrap();
        assert_eq!(
            calls[0]["bill"]["service_period"]["starts_on"],
            "2026-11-01"
        );
        assert_eq!(calls[0]["bill"]["service_period"]["ends_on"], "2026-11-30");
        assert_eq!(calls[1]["document_link"], "https://app.payvy.com/bills/abc");
        assert_eq!(calls[2]["bank_reference"], "ach-123");
    }

    /// Paged reads: every page is followed with `after=<last id>`, vendor
    /// and "both" contacts are both read, and the page-level fields
    /// (ledger_start_date, segmentation_enabled) come through.
    #[tokio::test]
    async fn catalog_reads_every_page_of_every_list() {
        use axum::extract::{Query, Request};
        use std::collections::HashMap;
        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let app = Router::new()
            .fallback(any({
                let seen = seen.clone();
                move |Query(q): Query<HashMap<String, String>>, request: Request| {
                    let seen = seen.clone();
                    async move {
                        assert_eq!(request.method(), axum::http::Method::GET);
                        assert_eq!(request.headers()["x-books-entity-id"], "12");
                        let path = request.uri().path().to_owned();
                        seen.lock().unwrap().push(request.uri().to_string());
                        let after = q.get("after").cloned();
                        let body = match (path.as_str(), q.get("contact_type").map(String::as_str), after.as_deref()) {
                            ("/api/v1/books/accounts", _, None) => json!({
                                "data": [{ "id": 1, "number": "5000", "name": "Repairs", "account_type": "expense", "sub_type": null, "active": true, "required_segment_type_ids": [2] }],
                                "page": { "has_more": true } }),
                            ("/api/v1/books/accounts", _, Some("1")) => json!({
                                "data": [{ "id": 4, "number": "1000", "name": "Operating", "account_type": "asset", "sub_type": "bank", "active": true }],
                                "page": { "has_more": false } }),
                            ("/api/v1/books/periods", _, None) => json!({
                                "data": [{ "id": 3, "name": "Jan", "start_date": "2027-01-01", "end_date": "2027-01-31", "status": "locked" }],
                                "page": { "has_more": false }, "ledger_start_date": "2026-01-01" }),
                            ("/api/v1/books/contacts", Some("vendor"), None) => json!({
                                "data": [{ "id": 38, "name": "Allied", "external_source": "quarry", "external_id": "quarry_vendor_9", "archived": false, "default_expense_account_id": 1 }],
                                "page": { "has_more": false } }),
                            ("/api/v1/books/contacts", Some("both"), None) => json!({
                                "data": [{ "id": 40, "name": "Acme", "archived": true }],
                                "page": { "has_more": false } }),
                            ("/api/v1/books/segments", _, None) => json!({
                                "data": [{ "id": 5, "name": "Phoenix", "code": "PHX", "active": true, "accepts_postings": true, "segment_type": { "id": 2, "name": "Location", "code": "LOC" } }],
                                "page": { "has_more": false }, "segmentation_enabled": true }),
                            other => panic!("unexpected read {other:?}"),
                        };
                        (StatusCode::OK, Json(body))
                    }
                }
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let _task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let books = VisiBooks::build(&origin, "12", "vk_test-only", true, None).unwrap();
        let catalog = books.catalog().await.unwrap();
        assert_eq!(catalog.accounts.len(), 2);
        assert_eq!(catalog.accounts[0].required_segment_type_ids, vec!["2"]);
        assert_eq!(catalog.accounts[1].sub_type.as_deref(), Some("bank"));
        assert_eq!(catalog.periods[0].status, "locked");
        assert_eq!(
            catalog.ledger_start_date,
            NaiveDate::from_ymd_opt(2026, 1, 1)
        );
        assert_eq!(catalog.vendors.len(), 2);
        assert_eq!(
            catalog.vendors[0].external_id.as_deref(),
            Some("quarry_vendor_9")
        );
        assert_eq!(
            catalog.vendors[0].default_expense_account_id.as_deref(),
            Some("1")
        );
        assert!(catalog.vendors[1].archived);
        assert!(catalog.segmentation_enabled);
        assert_eq!(catalog.segments[0].type_id, "2");
        let seen = seen.lock().unwrap();
        assert!(
            seen.iter()
                .any(|u| u.ends_with("/api/v1/books/accounts?limit=100&after=1")),
            "{seen:?}"
        );
    }

    /// A server that repeats a page can't make the sync loop.
    #[tokio::test]
    async fn catalog_refuses_ids_that_do_not_increase() {
        let app = Router::new().fallback(any(|| async {
            Json(json!({ "data": [{ "id": 7, "account_type": "expense" }], "page": { "has_more": true } }))
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let _task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let books = VisiBooks::build(&origin, "12", "vk_test-only", true, None).unwrap();
        let e = books.catalog().await.unwrap_err();
        assert!(e.detail.contains("don't increase"), "{}", e.detail);
    }
}
