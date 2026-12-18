//! End-to-end Postgres + loopback HTTP tests for the Open Accounting HTTP
//! Protocol (`open_http`, #274): `ledger.connect`, explicit replacement,
//! `GET /v1/capabilities` discovery during `ledger.sync`, CAD same-currency
//! bill/payment/credit/attachment/document-link/bank-reference posting, and
//! ordered voids.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axum::{
    Json, Router,
    body::Bytes,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
    routing::{get, post, put},
};
use payvy_server::auth::Auth;
use payvy_server::commands::CommandError;
use payvy_server::mailer::Mailer;
use payvy_server::{Bank, secrets::Sealer};
use payvy_store::{self as store, DEFAULT_ORG};
use serde_json::{Value, json};
use uuid::Uuid;

mod common;
use common::{TestDb, commit, confirm, person};

type StoredRecords = Arc<Mutex<HashMap<String, (String, Value, String)>>>;

#[derive(Clone)]
struct FakeOpenHttp {
    expected_entity: String,
    expected_token: String,
    entity_name: String,
    currency: String,
    features: Value,
    calls: Arc<Mutex<Vec<(String, String)>>>,
    bills: StoredRecords,
    payments: StoredRecords,
    credits: StoredRecords,
    attachments: Arc<Mutex<Vec<(String, String, usize)>>>,
    doc_links: Arc<Mutex<Vec<(String, String)>>>,
    bank_refs: Arc<Mutex<Vec<(String, String)>>>,
}

impl FakeOpenHttp {
    fn new(entity: &str, token: &str, entity_name: &str, currency: &str, features: Value) -> Self {
        Self {
            expected_entity: entity.to_owned(),
            expected_token: token.to_owned(),
            entity_name: entity_name.to_owned(),
            currency: currency.to_owned(),
            features,
            calls: Arc::new(Mutex::new(Vec::new())),
            bills: Arc::new(Mutex::new(HashMap::new())),
            payments: Arc::new(Mutex::new(HashMap::new())),
            credits: Arc::new(Mutex::new(HashMap::new())),
            attachments: Arc::new(Mutex::new(Vec::new())),
            doc_links: Arc::new(Mutex::new(Vec::new())),
            bank_refs: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn check_auth(&self, headers: &HeaderMap) {
        assert_eq!(
            headers["authorization"],
            format!("Bearer {}", self.expected_token)
        );
        assert_eq!(headers["x-ledger-entity-id"], self.expected_entity);
    }
}

async fn serve(fake: FakeOpenHttp) -> (String, tokio::task::JoinHandle<()>) {
    let app = Router::new()
        .route(
            "/v1/capabilities",
            get(|State(f): State<FakeOpenHttp>, headers: HeaderMap| async move {
                f.check_auth(&headers);
                f.calls
                    .lock()
                    .unwrap()
                    .push(("GET".into(), "/v1/capabilities".into()));
                Json(json!({
                    "data": {
                        "protocol_version": 1,
                        "entity_name": f.entity_name,
                        "currency": f.currency,
                        "features": f.features,
                    }
                }))
            }),
        )
        .route(
            "/v1/catalog/{kind}",
            get(
                |State(f): State<FakeOpenHttp>,
                 headers: HeaderMap,
                 Path(kind): Path<String>,
                 Query(q): Query<HashMap<String, String>>| async move {
                    f.check_auth(&headers);
                    let after = q.get("after").cloned();
                    let body = match (kind.as_str(), after.as_deref()) {
                        ("accounts", None) => json!({
                            "data": [
                                { "id": "ap_25", "number": "2000", "name": "Accounts Payable", "account_type": "liability", "active": true },
                                { "id": "bank_10", "number": "1000", "name": "Operating CAD", "account_type": "asset", "sub_type": "bank", "active": true }
                            ],
                            "page": { "has_more": true }
                        }),
                        ("accounts", Some("bank_10")) => json!({
                            "data": [
                                { "id": "exp_65", "number": "6500", "name": "Repairs", "account_type": "expense", "active": true }
                            ],
                            "page": { "has_more": false }
                        }),
                        ("periods", None) => json!({
                            "ledger_start_date": "2026-01-01",
                            "data": [
                                { "id": "2026-12", "name": "Dec 2026", "start_date": "2026-12-01", "end_date": "2026-12-31", "status": "closed" },
                                { "id": "2027-01", "name": "Jan 2027", "start_date": "2027-01-01", "end_date": "2027-01-31", "status": "open" }
                            ],
                            "page": { "has_more": false }
                        }),
                        ("vendors", None) => json!({
                            "data": [
                                { "id": "vend_77", "name": "North Star Rentals", "archived": false, "default_expense_account_id": "exp_65" }
                            ],
                            "page": { "has_more": false }
                        }),
                        ("segments", None) => json!({
                            "segmentation_enabled": false,
                            "data": [],
                            "page": { "has_more": false }
                        }),
                        other => panic!("unexpected catalog route {other:?}"),
                    };
                    (StatusCode::OK, Json(body))
                },
            ),
        )
        .route(
            "/v1/bills/{key}",
            put(
                |State(f): State<FakeOpenHttp>,
                 headers: HeaderMap,
                 Path(key): Path<String>,
                 Json(body): Json<Value>| async move {
                    f.check_auth(&headers);
                    f.calls
                        .lock()
                        .unwrap()
                        .push(("PUT".into(), format!("/v1/bills/{key}")));
                    let mut map = f.bills.lock().unwrap();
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
                |State(f): State<FakeOpenHttp>,
                 headers: HeaderMap,
                 Path(key): Path<String>,
                 Json(body): Json<Value>| async move {
                    f.check_auth(&headers);
                    f.calls
                        .lock()
                        .unwrap()
                        .push(("PUT".into(), format!("/v1/payments/{key}")));
                    let mut map = f.payments.lock().unwrap();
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
                |State(f): State<FakeOpenHttp>,
                 headers: HeaderMap,
                 Path(key): Path<String>,
                 Json(body): Json<Value>| async move {
                    f.check_auth(&headers);
                    f.calls
                        .lock()
                        .unwrap()
                        .push(("PUT".into(), format!("/v1/credit-adjustments/{key}")));
                    let mut map = f.credits.lock().unwrap();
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
                |State(f): State<FakeOpenHttp>,
                 headers: HeaderMap,
                 Path((kind, id)): Path<(String, String)>| async move {
                    f.check_auth(&headers);
                    f.calls
                        .lock()
                        .unwrap()
                        .push(("POST".into(), format!("/v1/{kind}/{id}/void")));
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
                |State(f): State<FakeOpenHttp>,
                 headers: HeaderMap,
                 Path(key): Path<String>,
                 Json(body): Json<Value>| async move {
                    f.check_auth(&headers);
                    f.doc_links.lock().unwrap().push((
                        key.clone(),
                        body["document_link"].as_str().unwrap().to_owned(),
                    ));
                    f.calls
                        .lock()
                        .unwrap()
                        .push(("PUT".into(), format!("/v1/bills/{key}/document-link")));
                    Json(json!({ "data": { "ok": true } }))
                },
            ),
        )
        .route(
            "/v1/payments/{key}/bank-reference",
            put(
                |State(f): State<FakeOpenHttp>,
                 headers: HeaderMap,
                 Path(key): Path<String>,
                 Json(body): Json<Value>| async move {
                    f.check_auth(&headers);
                    f.bank_refs.lock().unwrap().push((
                        key.clone(),
                        body["bank_reference"].as_str().unwrap().to_owned(),
                    ));
                    f.calls
                        .lock()
                        .unwrap()
                        .push(("PUT".into(), format!("/v1/payments/{key}/bank-reference")));
                    Json(json!({ "data": { "ok": true } }))
                },
            ),
        )
        .route(
            "/v1/bills/{id}/attachments/{sha256}",
            put(
                |State(f): State<FakeOpenHttp>,
                 headers: HeaderMap,
                 Path((id, sha256)): Path<(String, String)>,
                 bytes: Bytes| async move {
                    f.check_auth(&headers);
                    let filename = headers["x-attachment-filename"]
                        .to_str()
                        .unwrap()
                        .to_owned();
                    f.attachments
                        .lock()
                        .unwrap()
                        .push((id.clone(), filename, bytes.len()));
                    f.calls
                        .lock()
                        .unwrap()
                        .push(("PUT".into(), format!("/v1/bills/{id}/attachments/{sha256}")));
                    (
                        StatusCode::CREATED,
                        Json(json!({ "data": { "id": "att_1" } })),
                    )
                },
            ),
        )
        .with_state(fake);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (origin, task)
}

fn state_for(db: &TestDb) -> payvy_server::AppState {
    let sealer = Sealer::from_hex(&"5a".repeat(32)).unwrap();
    db.state
        .clone()
        .with_bank(Bank {
            sealer,
            ramp: None,
            mercury_production: "https://mercury.invalid".into(),
            mercury_sandbox: "http://127.0.0.1:9".into(),
            rho_production: "https://rho.invalid".into(),
            rho_sandbox: "http://127.0.0.1:9".into(),
            airwallex: payvy_server::AirwallexConfig::default(),
            webhook_base: None,
            outbound_ips: Vec::new(),
        })
        .with_auth(Auth::new(
            "https://app.payvy.example",
            Mailer::Memory(Arc::new(Mutex::new(Vec::new()))),
        ))
}

#[tokio::test]
async fn open_http_connect_sync_post_credit_attach_and_void_end_to_end() {
    let Some(db) = TestDb::with_storage().await else {
        return;
    };
    let fake = FakeOpenHttp::new(
        "acme-ca",
        "oh_super_secret",
        "Acme Canada Inc.",
        "CAD",
        json!({
            "ap_account": true,
            "credit_adjustments": true,
            "attachments": true,
            "document_link": true,
            "bank_reference": true,
            "void_bill": "void",
            "void_payment": "void",
            "max_segments_per_line": 2
        }),
    );
    let (origin, task) = serve(fake.clone()).await;
    let state = state_for(&db);

    // Private IPv4 and IPv6 link-local origins are refused before anything is stored.
    for bad in ["https://192.168.1.20", "https://[fe80::1]"] {
        let err = confirm(
            &state,
            &person("ada"),
            "ledger.connect",
            json!({
                "provider": "open_http",
                "origin": bad,
                "entity": "acme-ca",
                "api_key": "oh_super_secret"
            }),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("private"), "{bad}: {err}");
    }

    // Unresolvable hostname fails closed (DNS lookup error never passes SSRF check).
    let err = confirm(
        &state,
        &person("ada"),
        "ledger.connect",
        json!({
            "provider": "open_http",
            "origin": "https://nonexistent.invalid",
            "entity": "acme-ca",
            "api_key": "oh_super_secret"
        }),
    )
    .await
    .unwrap_err();
    assert!(
        err.to_string().contains("could not be resolved"),
        "lookup failure must fail closed: {err}"
    );

    // Connect Open HTTP Ledger and verify the secret never leaks.
    let connected = confirm(
        &state,
        &person("ada"),
        "ledger.connect",
        json!({
            "provider": "open_http",
            "origin": origin,
            "entity": "acme-ca",
            "api_key": "oh_super_secret",
            "post_when": "approval"
        }),
    )
    .await
    .unwrap();
    assert!(
        !serde_json::to_string(&connected)
            .unwrap()
            .contains("oh_super_secret")
    );
    assert_eq!(connected["result"]["provider"], "open_http");

    // Sync probes GET /v1/capabilities and updates entity_name, currency, and capabilities.
    let synced = commit(&state, &person("ada"), "ledger.sync", json!({}))
        .await
        .unwrap();
    assert_eq!(synced["result"]["counts"]["accounts"]["total"], 3);
    assert_eq!(synced["result"]["counts"]["vendors"]["total"], 1);

    let settings = commit(&state, &person("ada"), "ledger.settings", json!({}))
        .await
        .unwrap();
    assert_eq!(settings["result"]["entity_name"], "Acme Canada Inc.");
    assert_eq!(settings["result"]["currency"], "CAD");
    assert_eq!(
        settings["result"]["capabilities"]["supports_credit_adjustment"],
        true
    );
    assert_eq!(
        settings["result"]["capabilities"]["supports_file_attachment"],
        true
    );
    assert_eq!(
        settings["result"]["capabilities"]["dimension_mode"],
        json!({ "kind": "generic_segments", "max_per_line": 2 })
    );

    // Configure AP account, default expense account, and ACH bank account map.
    confirm(
        &state,
        &person("ada"),
        "ledger.configure",
        json!({
            "ap_account_id": "ap_25",
            "defaults": { "expense_account_id": "exp_65" },
            "bank_account_map": { "ach": "bank_10" }
        }),
    )
    .await
    .unwrap();

    // Create vendor, link to vend_77, set approval workflow, upload a PDF document.
    let vendor_id = Uuid::parse_str(
        commit(
            &state,
            &person("ada"),
            "vendor.create",
            json!({ "name": "North Star Rentals" }),
        )
        .await
        .unwrap()["result"]["id"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    commit(
        &state,
        &person("ada"),
        "ledger.link_vendor",
        json!({ "vendor_id": vendor_id, "external_id": "vend_77" }),
    )
    .await
    .unwrap();
    common::set_workflow(
        &state,
        &person("ada"),
        Some(&vendor_id.to_string()),
        json!([
            { "id": "ok", "type": "approve", "approvers": ["ada"] },
            { "id": "pay", "type": "pay", "release": "manual" }
        ]),
    )
    .await;

    let pdf = format!("%PDF-1.4\n% open-http invoice {}\n%%EOF\n", Uuid::new_v4());
    let doc = commit(
        &state,
        &person("sam"),
        "document.upload",
        json!({
            "filename": "northstar-100.pdf",
            "content_base64": base64::Engine::encode(&base64::engine::general_purpose::STANDARD, pdf.as_bytes()),
        }),
    )
    .await
    .unwrap();
    let doc_id = Uuid::parse_str(doc["result"]["id"].as_str().unwrap()).unwrap();

    // USD bill is refused locally against CAD books with zero HTTP post call.
    let usd_bill = Uuid::parse_str(
        commit(
            &state,
            &person("ada"),
            "bill.create",
            json!({
                "vendor_id": vendor_id,
                "invoice_number": "USD-1",
                "invoice_date": "2027-01-15",
                "amount_cents": 5_000,
                "currency": "USD"
            }),
        )
        .await
        .unwrap()["result"]["bill"]["id"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    let err = commit(
        &state,
        &person("ada"),
        "ledger.post_bill",
        json!({ "bill_id": usd_bill }),
    )
    .await
    .unwrap_err();
    assert!(
        matches!(
            err,
            CommandError::Ledger {
                code: "currency",
                ..
            }
        ),
        "{err}"
    );
    assert!(fake.bills.lock().unwrap().is_empty());

    // CAD bill with attached PDF + credit memo.
    let bill_id = Uuid::parse_str(
        commit(
            &state,
            &person("ada"),
            "bill.create",
            json!({
                "vendor_id": vendor_id,
                "invoice_number": "CAD-100",
                "invoice_date": "2027-01-15",
                "amount_cents": 10_000,
                "currency": "CAD",
                "document_id": doc_id
            }),
        )
        .await
        .unwrap()["result"]["bill"]["id"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    commit(
        &state,
        &person("ada"),
        "bill.approve",
        json!({ "bill_id": bill_id }),
    )
    .await
    .unwrap();
    payvy_server::ledger_worker::tick(&state).await.unwrap();

    // Bill posted with document link and PDF attachment.
    assert_eq!(fake.bills.lock().unwrap().len(), 1);
    assert_eq!(fake.doc_links.lock().unwrap().len(), 1);
    assert_eq!(fake.attachments.lock().unwrap().len(), 1);
    assert_eq!(fake.attachments.lock().unwrap()[0].1, "northstar-100.pdf");

    // Apply a $20 CAD vendor credit memo and pay the remaining $80 CAD via ACH.
    let credit_id = Uuid::parse_str(
        commit(
            &state,
            &person("ada"),
            "credit.create",
            json!({
                "vendor_id": vendor_id,
                "credit_number": "CM-20",
                "credit_date": "2027-01-16",
                "amount_cents": 2_000,
                "currency": "CAD"
            }),
        )
        .await
        .unwrap()["result"]["credit"]["id"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    commit(
        &state,
        &person("ada"),
        "credit.apply",
        json!({ "credit_id": credit_id, "bill_id": bill_id, "amount_cents": 2_000 }),
    )
    .await
    .unwrap();
    confirm(
        &state,
        &person("ada"),
        "bill.release",
        json!({ "bill_id": bill_id }),
    )
    .await
    .unwrap();
    confirm(
        &state,
        &person("ada"),
        "bill.mark_paid",
        json!({
            "bill_id": bill_id,
            "paid_on": "2027-01-20",
            "method": "ach",
            "reference": "EFT-777"
        }),
    )
    .await
    .unwrap();
    for _ in 0..3 {
        payvy_server::ledger_worker::tick(&state).await.unwrap();
    }

    assert_eq!(fake.payments.lock().unwrap().len(), 1);
    assert_eq!(fake.bank_refs.lock().unwrap().len(), 1);
    assert_eq!(fake.bank_refs.lock().unwrap()[0].1, "EFT-777");
    assert_eq!(fake.credits.lock().unwrap().len(), 1);

    // Voiding the bill voids credit adjustment and payment before voiding the bill.
    fake.calls.lock().unwrap().clear();
    confirm(
        &state,
        &person("ada"),
        "ledger.void",
        json!({ "bill_id": bill_id }),
    )
    .await
    .unwrap();
    let void_paths: Vec<String> = fake
        .calls
        .lock()
        .unwrap()
        .iter()
        .map(|(_, p)| p.clone())
        .collect();
    let bill_void_idx = void_paths
        .iter()
        .position(|p| p == "/v1/bills/bill_81/void")
        .expect("bill voided");
    let pmt_void_idx = void_paths
        .iter()
        .position(|p| p == "/v1/payments/pmt_91/void")
        .expect("payment voided");
    let cred_void_idx = void_paths
        .iter()
        .position(|p| p == "/v1/credit-adjustments/cred_14/void")
        .expect("credit voided");
    assert!(pmt_void_idx < bill_void_idx, "{void_paths:?}");
    assert!(cred_void_idx < bill_void_idx, "{void_paths:?}");

    task.abort();
    db.drop().await;
}

#[tokio::test]
async fn replacing_connection_id_and_minimal_remote_capabilities_are_enforced() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let fake = FakeOpenHttp::new(
        "minimal-1",
        "tok_min",
        "Minimal Bridge",
        "USD",
        json!({
            "ap_account": false,
            "credit_adjustments": false,
            "attachments": false,
            "document_link": false,
            "bank_reference": false,
            "void_bill": "void",
            "void_payment": "void",
            "max_segments_per_line": 1
        }),
    );
    let (origin, task) = serve(fake.clone()).await;
    let state = state_for(&db);

    // Connect VisiBooks first.
    let vb = confirm(
        &state,
        &person("ada"),
        "ledger.connect",
        json!({
            "origin": "https://93.184.216.34",
            "entity": "12",
            "api_key": "vk_initial"
        }),
    )
    .await
    .unwrap();
    let vb_id = vb["result"]["connection_id"].as_str().unwrap().to_owned();

    // Switching providers without replacing_connection_id is refused.
    let err = confirm(
        &state,
        &person("ada"),
        "ledger.connect",
        json!({
            "provider": "open_http",
            "origin": origin,
            "entity": "minimal-1",
            "api_key": "tok_min"
        }),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, CommandError::Conflict(_)), "{err}");

    // Wrong replacing_connection_id is also refused.
    let err = confirm(
        &state,
        &person("ada"),
        "ledger.connect",
        json!({
            "provider": "open_http",
            "origin": origin,
            "entity": "minimal-1",
            "api_key": "tok_min",
            "replacing_connection_id": Uuid::new_v4()
        }),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, CommandError::Conflict(_)), "{err}");

    // Exact replacing_connection_id replaces VisiBooks cleanly.
    let replaced = confirm(
        &state,
        &person("ada"),
        "ledger.connect",
        json!({
            "provider": "open_http",
            "origin": origin,
            "entity": "minimal-1",
            "api_key": "tok_min",
            "replacing_connection_id": vb_id
        }),
    )
    .await
    .unwrap();
    assert_eq!(replaced["result"]["provider"], "open_http");
    assert_ne!(replaced["result"]["connection_id"], vb_id);

    // Sync discovers the minimal capabilities and reflects them in settings.
    commit(&state, &person("ada"), "ledger.sync", json!({}))
        .await
        .unwrap();
    let settings = commit(&state, &person("ada"), "ledger.settings", json!({}))
        .await
        .unwrap();
    assert_eq!(
        settings["result"]["capabilities"]["supports_ap_account"],
        false
    );
    assert_eq!(
        settings["result"]["capabilities"]["supports_credit_adjustment"],
        false
    );
    assert_eq!(
        settings["result"]["capabilities"]["supports_document_link"],
        false
    );
    assert_eq!(
        settings["result"]["capabilities"]["supports_file_attachment"],
        false
    );
    assert_eq!(
        settings["result"]["capabilities"]["supports_bank_reference"],
        false
    );

    // Posting a bill skips document_link and attachment follow-ups.
    confirm(
        &state,
        &person("ada"),
        "ledger.configure",
        json!({ "defaults": { "expense_account_id": "exp_65" } }),
    )
    .await
    .unwrap();
    let vendor_id = Uuid::parse_str(
        commit(
            &state,
            &person("ada"),
            "vendor.create",
            json!({ "name": "North Star Rentals" }),
        )
        .await
        .unwrap()["result"]["id"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    commit(
        &state,
        &person("ada"),
        "ledger.link_vendor",
        json!({ "vendor_id": vendor_id, "external_id": "vend_77" }),
    )
    .await
    .unwrap();
    let bill_id = Uuid::parse_str(
        commit(
            &state,
            &person("ada"),
            "bill.create",
            json!({
                "vendor_id": vendor_id,
                "invoice_number": "MIN-1",
                "invoice_date": "2027-01-15",
                "amount_cents": 4_000,
                "currency": "USD"
            }),
        )
        .await
        .unwrap()["result"]["bill"]["id"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    let posted = commit(
        &state,
        &person("ada"),
        "ledger.post_bill",
        json!({ "bill_id": bill_id }),
    )
    .await
    .unwrap();
    assert_eq!(posted["result"]["document_link"], "skipped");
    assert_eq!(posted["result"]["file_attachment"], "skipped");
    assert!(fake.doc_links.lock().unwrap().is_empty());
    assert!(fake.attachments.lock().unwrap().is_empty());

    // Confirm old VisiBooks row was disabled.
    let mut tx = state.store.begin(DEFAULT_ORG).await.unwrap();
    let old = store::ledger_connection_by_id(&mut tx, Uuid::parse_str(&vb_id).unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(old.status, "disabled");
    tx.rollback().await.unwrap();

    task.abort();
    db.drop().await;
}
