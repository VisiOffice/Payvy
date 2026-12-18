//! Xero end-to-end Postgres integration tests (#278 + #290 carry-over):
//! - Multi-tenant OAuth 2.0 + PKCE S256 staged connect against a loopback fake Xero server
//! - `ledger.sync` catalog sync (Organisation lock date, Accounts, archived Contacts, TrackingCategories)
//! - Pre-write refusals: lock date (`period_closed`) and currency mismatch (`currency`) with zero Xero writes
//! - Carry-over #1: `duplicate_invoice` collision surfaced clearly in Waiting on you (`inbox.get`)
//! - Bill posting with deterministic `Idempotency-Key` + unclear-answer recovery (zero duplicates)
//! - Payment, CreditNote + Allocation, and full void/delete ordering via `ledger.void`
//! - JIT OAuth refresh-token rotation during `ledger.sync`

mod common;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{delete, get, post, put};
use axum::{Json, Router};
use chrono::Duration;
use common::{TestDb, agent, commit, confirm, person};
use payvy_ledger::XeroOAuth;
use payvy_server::auth::Auth;
use payvy_server::commands::CommandError;
use payvy_server::mailer::Mailer;
use payvy_server::{Bank, secrets::Sealer};
use payvy_store::DEFAULT_ORG;
use serde_json::{Value, json};
use uuid::Uuid;

const TENANT_A: &str = "11111111-2222-3333-4444-555555555555";
const TENANT_B: &str = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
const SUPPLIER_1: &str = "22222222-3333-4444-5555-666666666666";

#[derive(Default)]
struct FakeXeroServerState {
    expected_access: String,
    refresh_count: usize,
    seen_auth_headers: Vec<String>,
    invoices: HashMap<String, Value>,
    payments: HashMap<String, Value>,
    credit_notes: HashMap<String, Value>,
    post_invoice_calls: usize,
    put_payment_calls: usize,
    post_cn_calls: usize,
    fail_after_invoice_create: bool,
    next_invoice_error: Option<(StatusCode, Value)>,
    write_log: Vec<String>,
    next_seq: u128,
}

impl FakeXeroServerState {
    fn next_uuid(&mut self) -> String {
        self.next_seq += 1;
        Uuid::from_u128(0x8888_0000_0000_0000_0000_0000_0000_0000 + self.next_seq)
            .hyphenated()
            .to_string()
    }
}

async fn start_fake_xero(
    state: Arc<Mutex<FakeXeroServerState>>,
) -> (String, tokio::task::JoinHandle<()>) {
    let app = Router::new()
        .route(
            "/connect/token",
            post(
                |State(st): State<Arc<Mutex<FakeXeroServerState>>>, body: String| async move {
                    let mut s = st.lock().unwrap();
                    if body.contains("grant_type=refresh_token") {
                        s.refresh_count += 1;
                        let access = format!("xero-refreshed-access-{}", s.refresh_count);
                        s.expected_access = access.clone();
                        (
                            StatusCode::OK,
                            Json(json!({
                                "access_token": access,
                                "refresh_token": format!("xero-rotated-refresh-{}", s.refresh_count),
                                "expires_in": 1800,
                                "token_type": "Bearer"
                            })),
                        )
                    } else {
                        s.expected_access = "xero-initial-access".into();
                        (
                            StatusCode::OK,
                            Json(json!({
                                "access_token": "xero-initial-access",
                                "refresh_token": "xero-initial-refresh",
                                "expires_in": 1800,
                                "token_type": "Bearer"
                            })),
                        )
                    }
                },
            ),
        )
        .route("/connect/revocation", post(|| async { StatusCode::OK }))
        .route(
            "/connections",
            get(|| async {
                (
                    StatusCode::OK,
                    Json(json!([
                        { "tenantId": TENANT_A, "tenantType": "ORGANISATION", "tenantName": "Alpha Pty Ltd" },
                        { "tenantId": TENANT_B, "tenantType": "ORGANISATION", "tenantName": "Beta Ltd" }
                    ])),
                )
            }),
        )
        .route(
            "/api.xro/2.0/Organisation",
            get(
                |State(st): State<Arc<Mutex<FakeXeroServerState>>>, headers: HeaderMap| async move {
                    let mut s = st.lock().unwrap();
                    let auth = headers
                        .get("authorization")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_owned();
                    s.seen_auth_headers.push(auth.clone());
                    if auth != format!("Bearer {}", s.expected_access) {
                        return (StatusCode::UNAUTHORIZED, Json(json!({})));
                    }
                    let tenant = headers
                        .get("xero-tenant-id")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or(TENANT_A);
                    let (name, cur) = if tenant == TENANT_B {
                        ("Beta Ltd", "GBP")
                    } else {
                        ("Alpha Pty Ltd", "AUD")
                    };
                    (
                        StatusCode::OK,
                        Json(json!({
                            "Organisations": [{
                                "Name": name,
                                "BaseCurrency": cur,
                                "PeriodLockDate": "2026-12-31",
                                "EndOfYearLockDate": "2025-12-31"
                            }]
                        })),
                    )
                },
            ),
        )
        .route(
            "/api.xro/2.0/Accounts",
            get(|| async {
                (
                    StatusCode::OK,
                    Json(json!({
                        "Accounts": [
                            { "AccountID": "a1", "Code": "090", "Name": "AUD Operating", "Type": "BANK", "Status": "ACTIVE", "EnablePaymentsToAccount": true },
                            { "AccountID": "a2", "Code": "805", "Name": "Corp Card", "Type": "CURRLIAB", "Status": "ACTIVE", "EnablePaymentsToAccount": true },
                            { "AccountID": "a3", "Code": "400", "Name": "Equipment Repairs", "Type": "EXPENSE", "Status": "ACTIVE" },
                            { "AccountID": "a4", "Code": "500", "Name": "Hauling COGS", "Type": "DIRECTCOSTS", "Status": "ACTIVE" }
                        ]
                    })),
                )
            }),
        )
        .route(
            "/api.xro/2.0/Contacts",
            get(|Query(params): Query<HashMap<String, String>>| async move {
                let page: usize = params
                    .get("page")
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(1);
                let list = if page == 1 {
                    vec![
                        json!({
                            "ContactID": SUPPLIER_1,
                            "Name": "Allied Waste",
                            "EmailAddress": "ap@allied.test",
                            "ContactStatus": "ACTIVE",
                            "DefaultCurrency": "AUD",
                            "PurchasesDefaultAccountCode": "400"
                        }),
                        json!({
                            "ContactID": "77777777-8888-9999-aaaa-bbbbbbbbbbbb",
                            "Name": "Archived Hauler",
                            "ContactStatus": "ARCHIVED"
                        }),
                    ]
                } else {
                    vec![]
                };
                (StatusCode::OK, Json(json!({ "Contacts": list })))
            }),
        )
        .route(
            "/api.xro/2.0/TrackingCategories",
            get(|| async {
                (
                    StatusCode::OK,
                    Json(json!({
                        "TrackingCategories": [{
                            "TrackingCategoryID": "tc-1",
                            "Name": "Site",
                            "Status": "ACTIVE",
                            "Options": [
                                { "TrackingOptionID": "to-1", "Name": "Sydney Yard", "Status": "ACTIVE" }
                            ]
                        }]
                    })),
                )
            }),
        )
        .route(
            "/api.xro/2.0/Invoices",
            get(|State(st): State<Arc<Mutex<FakeXeroServerState>>>| async move {
                let s = st.lock().unwrap();
                let list: Vec<Value> = s.invoices.values().cloned().collect();
                (StatusCode::OK, Json(json!({ "Invoices": list })))
            })
            .post(
                |State(st): State<Arc<Mutex<FakeXeroServerState>>>,
                 Json(body): Json<Value>| async move {
                    let mut s = st.lock().unwrap();
                    if let Some((code, val)) = s.next_invoice_error.take() {
                        return (code, Json(val));
                    }
                    s.post_invoice_calls += 1;
                    let mut inv = body["Invoices"][0].clone();
                    // Real Xero drops Reference on ACCPAY bills (ACCREC-only per OpenAPI spec).
                    if inv.get("Type").and_then(Value::as_str) == Some("ACCPAY")
                        && let Some(obj) = inv.as_object_mut()
                    {
                        obj.remove("Reference");
                    }
                    let id = s.next_uuid();
                    let total: f64 = inv["LineItems"]
                        .as_array()
                        .map(|ls| {
                            ls.iter()
                                .filter_map(|l| l.get("UnitAmount").and_then(Value::as_f64))
                                .sum()
                        })
                        .unwrap_or(0.0);
                    inv["InvoiceID"] = json!(id);
                    inv["Total"] = json!((total * 100.0).round() / 100.0);
                    inv["DateString"] = inv["Date"].clone();
                    s.write_log.push(format!("create_invoice:{id}"));
                    s.invoices.insert(id, inv.clone());
                    if s.fail_after_invoice_create {
                        s.fail_after_invoice_create = false;
                        return (
                            StatusCode::SERVICE_UNAVAILABLE,
                            Json(json!({ "Message": "transient" })),
                        );
                    }
                    (StatusCode::OK, Json(json!({ "Invoices": [inv] })))
                },
            ),
        )
        .route(
            "/api.xro/2.0/Invoices/{id}",
            get(
                |State(st): State<Arc<Mutex<FakeXeroServerState>>>, Path(id): Path<String>| async move {
                    let s = st.lock().unwrap();
                    match s.invoices.get(&id) {
                        Some(inv) => (StatusCode::OK, Json(json!({ "Invoices": [inv] }))),
                        None => (StatusCode::NOT_FOUND, Json(json!({}))),
                    }
                },
            )
            .post(
                |State(st): State<Arc<Mutex<FakeXeroServerState>>>,
                 Path(id): Path<String>,
                 Json(body): Json<Value>| async move {
                    let mut s = st.lock().unwrap();
                    let updated = {
                        let Some(inv) = s.invoices.get_mut(&id) else {
                            return (StatusCode::NOT_FOUND, Json(json!({})));
                        };
                        if let Some(status) = body["Invoices"][0].get("Status") {
                            inv["Status"] = status.clone();
                        }
                        inv.clone()
                    };
                    s.write_log.push(format!("void_invoice:{id}"));
                    (StatusCode::OK, Json(json!({ "Invoices": [updated] })))
                },
            ),
        )
        .route(
            "/api.xro/2.0/Payments",
            get(|State(st): State<Arc<Mutex<FakeXeroServerState>>>| async move {
                let s = st.lock().unwrap();
                let list: Vec<Value> = s.payments.values().cloned().collect();
                (StatusCode::OK, Json(json!({ "Payments": list })))
            })
            .put(
                |State(st): State<Arc<Mutex<FakeXeroServerState>>>,
                 Json(body): Json<Value>| async move {
                    let mut s = st.lock().unwrap();
                    s.put_payment_calls += 1;
                    let mut pay = body["Payments"][0].clone();
                    let id = s.next_uuid();
                    pay["PaymentID"] = json!(id);
                    pay["Status"] = json!("AUTHORISED");
                    s.write_log.push(format!("create_payment:{id}"));
                    s.payments.insert(id, pay.clone());
                    (StatusCode::OK, Json(json!({ "Payments": [pay] })))
                },
            ),
        )
        .route(
            "/api.xro/2.0/Payments/{id}",
            get(
                |State(st): State<Arc<Mutex<FakeXeroServerState>>>, Path(id): Path<String>| async move {
                    let s = st.lock().unwrap();
                    match s.payments.get(&id) {
                        Some(p) => (StatusCode::OK, Json(json!({ "Payments": [p] }))),
                        None => (StatusCode::NOT_FOUND, Json(json!({}))),
                    }
                },
            )
            .post(
                |State(st): State<Arc<Mutex<FakeXeroServerState>>>,
                 Path(id): Path<String>,
                 Json(body): Json<Value>| async move {
                    let mut s = st.lock().unwrap();
                    let updated = {
                        let Some(p) = s.payments.get_mut(&id) else {
                            return (StatusCode::NOT_FOUND, Json(json!({})));
                        };
                        if let Some(status) = body.get("Status") {
                            p["Status"] = status.clone();
                        }
                        p.clone()
                    };
                    s.write_log.push(format!("delete_payment:{id}"));
                    (StatusCode::OK, Json(json!({ "Payments": [updated] })))
                },
            ),
        )
        .route(
            "/api.xro/2.0/CreditNotes",
            get(|State(st): State<Arc<Mutex<FakeXeroServerState>>>| async move {
                let s = st.lock().unwrap();
                let list: Vec<Value> = s.credit_notes.values().cloned().collect();
                (StatusCode::OK, Json(json!({ "CreditNotes": list })))
            })
            .post(
                |State(st): State<Arc<Mutex<FakeXeroServerState>>>,
                 Json(body): Json<Value>| async move {
                    let mut s = st.lock().unwrap();
                    s.post_cn_calls += 1;
                    let mut cn = body["CreditNotes"][0].clone();
                    // Real Xero drops Reference on ACCPAYCREDIT credit notes (ACCRECCREDIT-only).
                    if cn.get("Type").and_then(Value::as_str) == Some("ACCPAYCREDIT")
                        && let Some(obj) = cn.as_object_mut()
                    {
                        obj.remove("Reference");
                    }
                    let id = s.next_uuid();
                    let total: f64 = cn["LineItems"]
                        .as_array()
                        .map(|ls| {
                            ls.iter()
                                .filter_map(|l| l.get("UnitAmount").and_then(Value::as_f64))
                                .sum()
                        })
                        .unwrap_or(0.0);
                    cn["CreditNoteID"] = json!(id);
                    cn["Total"] = json!((total * 100.0).round() / 100.0);
                    cn["DateString"] = cn["Date"].clone();
                    cn["Allocations"] = json!([]);
                    s.write_log.push(format!("create_creditnote:{id}"));
                    s.credit_notes.insert(id, cn.clone());
                    (StatusCode::OK, Json(json!({ "CreditNotes": [cn] })))
                },
            ),
        )
        .route(
            "/api.xro/2.0/CreditNotes/{id}",
            get(
                |State(st): State<Arc<Mutex<FakeXeroServerState>>>, Path(id): Path<String>| async move {
                    let s = st.lock().unwrap();
                    match s.credit_notes.get(&id) {
                        Some(cn) => (StatusCode::OK, Json(json!({ "CreditNotes": [cn] }))),
                        None => (StatusCode::NOT_FOUND, Json(json!({}))),
                    }
                },
            )
            .post(
                |State(st): State<Arc<Mutex<FakeXeroServerState>>>,
                 Path(id): Path<String>,
                 Json(body): Json<Value>| async move {
                    let mut s = st.lock().unwrap();
                    let updated = {
                        let Some(cn) = s.credit_notes.get_mut(&id) else {
                            return (StatusCode::NOT_FOUND, Json(json!({})));
                        };
                        if let Some(status) = body["CreditNotes"][0].get("Status") {
                            cn["Status"] = status.clone();
                        }
                        cn.clone()
                    };
                    s.write_log.push(format!("void_creditnote:{id}"));
                    (StatusCode::OK, Json(json!({ "CreditNotes": [updated] })))
                },
            ),
        )
        .route(
            "/api.xro/2.0/CreditNotes/{id}/Allocations",
            put(
                |State(st): State<Arc<Mutex<FakeXeroServerState>>>,
                 Path(id): Path<String>,
                 Json(body): Json<Value>| async move {
                    let mut s = st.lock().unwrap();
                    let alloc_id = s.next_uuid();
                    let mut alloc = body["Allocations"][0].clone();
                    alloc["AllocationID"] = json!(alloc_id);
                    let Some(cn) = s.credit_notes.get_mut(&id) else {
                        return (StatusCode::NOT_FOUND, Json(json!({})));
                    };
                    cn["Allocations"]
                        .as_array_mut()
                        .unwrap()
                        .push(alloc.clone());
                    s.write_log.push(format!("allocate_creditnote:{id}:{alloc_id}"));
                    (StatusCode::OK, Json(json!({ "Allocations": [alloc] })))
                },
            ),
        )
        .route(
            "/api.xro/2.0/CreditNotes/{id}/Allocations/{alloc}",
            delete(
                |State(st): State<Arc<Mutex<FakeXeroServerState>>>,
                 Path((id, alloc)): Path<(String, String)>| async move {
                    let mut s = st.lock().unwrap();
                    let Some(cn) = s.credit_notes.get_mut(&id) else {
                        return StatusCode::NOT_FOUND;
                    };
                    if let Some(arr) = cn["Allocations"].as_array_mut() {
                        arr.retain(|a| a["AllocationID"].as_str() != Some(alloc.as_str()));
                    }
                    s.write_log.push(format!("delete_allocation:{id}:{alloc}"));
                    StatusCode::NO_CONTENT
                },
            ),
        )
        .with_state(state);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://{addr}"), handle)
}

fn with_xero(db: &TestDb, xero: XeroOAuth) -> payvy_server::AppState {
    let sealer = Sealer::from_hex(&"8e".repeat(32)).unwrap();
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
        .with_ledger_oauth(xero)
        .with_auth(Auth::new(
            "https://app.payvy.example",
            Mailer::Memory(Arc::new(Mutex::new(Vec::new()))),
        ))
}

async fn connect_xero_tenant(
    state: &payvy_server::AppState,
    ada: &payvy_server::Actor,
    tenant_id: &str,
) -> (Uuid, Value) {
    let started = commit(
        state,
        ada,
        "ledger.authorize",
        json!({ "provider": "xero" }),
    )
    .await
    .unwrap();
    let auth_url = started["result"]["authorize_url"].as_str().unwrap();
    assert!(auth_url.contains("code_challenge_method=S256"));
    let oauth_state = reqwest::Url::parse(auth_url)
        .unwrap()
        .query_pairs()
        .find(|(k, _)| k == "state")
        .map(|(_, v)| v.into_owned())
        .unwrap();
    let completed = commit(
        state,
        ada,
        "ledger.complete_authorization",
        json!({
            "provider": "xero",
            "state": oauth_state,
            "code": "xero-auth-code",
            "realm_id": null,
        }),
    )
    .await
    .unwrap();
    assert_eq!(completed["result"]["status"], "ready", "{completed}");
    let auth_id =
        Uuid::parse_str(completed["result"]["authorization_id"].as_str().unwrap()).unwrap();
    let stage = commit(
        state,
        ada,
        "ledger.authorization",
        json!({ "authorization_id": auth_id }),
    )
    .await
    .unwrap();
    let activated = confirm(
        state,
        ada,
        "ledger.activate",
        json!({
            "authorization_id": auth_id,
            "entity_id": tenant_id,
            "post_when": "approval",
            "replacing_connection_id": null,
        }),
    )
    .await
    .unwrap();
    let conn_id = Uuid::parse_str(activated["result"]["connection_id"].as_str().unwrap()).unwrap();
    (conn_id, stage["result"].clone())
}

#[tokio::test]
async fn xero_multi_tenant_sync_guards_posting_credits_voids_and_duplicate_notice_in_inbox() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let fake_state = Arc::new(Mutex::new(FakeXeroServerState::default()));
    let (origin, handle) = start_fake_xero(fake_state.clone()).await;
    let xero = XeroOAuth::sandbox_at(
        &origin,
        "xero-client-id",
        "xero-client-secret",
        "https://app.payvy.example/settings/ledger",
    )
    .unwrap();
    let state = with_xero(&db, xero);
    let ada = person("ada");
    let claude = agent("claude-ap");

    // 1. Multi-tenant discovery surfaces both Alpha Pty Ltd (AUD) and Beta Ltd (GBP).
    let (_conn_id, stage) = connect_xero_tenant(&state, &ada, TENANT_A).await;
    let entities = stage["entities"].as_array().unwrap();
    assert_eq!(entities.len(), 2);
    assert_eq!(entities[0]["entity_name"], "Alpha Pty Ltd");
    assert_eq!(entities[0]["currency"], "AUD");
    assert_eq!(entities[1]["entity_name"], "Beta Ltd");
    assert_eq!(entities[1]["currency"], "GBP");

    // 2. Routine catalog sync loads Accounts, active+archived Contacts, TrackingCategories, lock date.
    let synced = commit(&state, &claude, "ledger.sync", json!({}))
        .await
        .unwrap();
    assert_eq!(synced["result"]["counts"]["accounts"]["total"], 4);
    assert_eq!(synced["result"]["counts"]["vendors"]["total"], 2);
    assert_eq!(synced["result"]["counts"]["segments"]["total"], 1);
    assert_eq!(synced["result"]["counts"]["periods"]["total"], 1);

    // Create vendor, link to Xero supplier, configure defaults + bank map.
    let vendor = commit(
        &state,
        &claude,
        "vendor.create",
        json!({ "name": "Allied Waste" }),
    )
    .await
    .unwrap();
    let vendor_id = Uuid::parse_str(vendor["result"]["id"].as_str().unwrap()).unwrap();
    commit(
        &state,
        &ada,
        "ledger.link_vendor",
        json!({ "vendor_id": vendor_id, "external_id": SUPPLIER_1 }),
    )
    .await
    .unwrap();
    confirm(
        &state,
        &ada,
        "ledger.configure",
        json!({
            "defaults": { "expense_account_id": "400" },
            "bank_account_map": { "ach": "090", "card": "805" },
        }),
    )
    .await
    .unwrap();

    // 3. Pre-write guards: lock date (2026-12-31) and currency mismatch (USD vs AUD) make ZERO writes.
    let locked_bill = commit(
        &state,
        &claude,
        "bill.create",
        json!({
            "vendor_id": vendor_id,
            "invoice_number": "INV-LOCKED-1",
            "amount_cents": 12_000,
            "currency": "AUD",
            "invoice_date": "2026-12-31",
            "due_date": "2027-01-30",
            "lines": [{ "description": "Locked", "amount_cents": 12_000, "account": "400" }],
        }),
    )
    .await
    .unwrap();
    let locked_bill_id =
        Uuid::parse_str(locked_bill["result"]["bill"]["id"].as_str().unwrap()).unwrap();
    let lock_err = commit(
        &state,
        &ada,
        "ledger.post_bill",
        json!({ "bill_id": locked_bill_id }),
    )
    .await
    .unwrap_err();
    assert!(matches!(
        lock_err,
        CommandError::Ledger {
            code: "period_closed",
            ..
        }
    ));
    assert_eq!(fake_state.lock().unwrap().post_invoice_calls, 0);

    let usd_bill = commit(
        &state,
        &claude,
        "bill.create",
        json!({
            "vendor_id": vendor_id,
            "invoice_number": "INV-USD-1",
            "amount_cents": 12_000,
            "currency": "USD",
            "invoice_date": "2027-01-15",
            "due_date": "2027-02-15",
            "lines": [{ "description": "Wrong currency", "amount_cents": 12_000, "account": "400" }],
        }),
    )
    .await
    .unwrap();
    let usd_bill_id = Uuid::parse_str(usd_bill["result"]["bill"]["id"].as_str().unwrap()).unwrap();
    let cur_err = commit(
        &state,
        &ada,
        "ledger.post_bill",
        json!({ "bill_id": usd_bill_id }),
    )
    .await
    .unwrap_err();
    assert!(matches!(
        cur_err,
        CommandError::Ledger {
            code: "currency",
            ..
        }
    ));
    assert_eq!(fake_state.lock().unwrap().post_invoice_calls, 0);

    // 4. Carry-over #1: Duplicate invoice collision surfaces clearly in Waiting on you (`inbox.get`).
    let bill = commit(
        &state,
        &claude,
        "bill.create",
        json!({
            "vendor_id": vendor_id,
            "invoice_number": "INV-XERO-DUP",
            "amount_cents": 25_000,
            "currency": "AUD",
            "invoice_date": "2027-01-15",
            "due_date": "2027-02-15",
            "lines": [{ "description": "Hauling", "amount_cents": 25_000, "account": "400" }],
        }),
    )
    .await
    .unwrap();
    let bill_id = Uuid::parse_str(bill["result"]["bill"]["id"].as_str().unwrap()).unwrap();

    fake_state.lock().unwrap().next_invoice_error = Some((
        StatusCode::BAD_REQUEST,
        json!({
            "Elements": [{ "ValidationErrors": [{ "Message": "Invoice # must be unique." }] }]
        }),
    ));
    let dup_err = commit(
        &state,
        &ada,
        "ledger.post_bill",
        json!({ "bill_id": bill_id }),
    )
    .await
    .unwrap_err();
    assert!(matches!(
        dup_err,
        CommandError::Ledger {
            code: "duplicate_invoice",
            ..
        }
    ));

    let inbox = commit(&state, &ada, "inbox.get", json!({})).await.unwrap();
    let notices = inbox["result"]["ledger_notices"].as_array().unwrap();
    assert_eq!(
        notices.len(),
        1,
        "duplicate_invoice must appear in Waiting on you"
    );
    assert_eq!(notices[0]["kind"], "duplicate_invoice");
    assert_eq!(notices[0]["bill_id"], bill_id.to_string());
    assert_eq!(notices[0]["provider"], "xero");
    assert_eq!(notices[0]["provider_name"], "Xero");
    assert_eq!(notices[0]["invoice_number"], "INV-XERO-DUP");

    // 5. Once posted (testing 503 unclear-answer recovery too!), the duplicate notice clears.
    fake_state.lock().unwrap().fail_after_invoice_create = true;
    let posted = commit(
        &state,
        &ada,
        "ledger.post_bill",
        json!({ "bill_id": bill_id }),
    )
    .await
    .unwrap();
    assert_eq!(posted["result"]["status"], "posted");
    assert_eq!(fake_state.lock().unwrap().post_invoice_calls, 1);

    let inbox_after = commit(&state, &ada, "inbox.get", json!({})).await.unwrap();
    assert!(
        inbox_after["result"]["ledger_notices"]
            .as_array()
            .unwrap()
            .is_empty(),
        "notice clears once bill posts cleanly"
    );

    // 6. CreditNote + Allocation + outside ACH payment + full void ordering.
    let credit = commit(
        &state,
        &claude,
        "credit.create",
        json!({
            "vendor_id": vendor_id,
            "credit_number": "CN-XERO-1",
            "amount_cents": 5_000,
            "currency": "AUD",
            "credit_date": "2027-01-15",
            "memo": "Short load",
        }),
    )
    .await
    .unwrap();
    let credit_id = Uuid::parse_str(credit["result"]["credit"]["id"].as_str().unwrap()).unwrap();
    commit(
        &state,
        &ada,
        "credit.apply",
        json!({ "bill_id": bill_id, "credit_id": credit_id, "amount_cents": 5_000 }),
    )
    .await
    .unwrap();
    confirm(&state, &ada, "bill.release", json!({ "bill_id": bill_id }))
        .await
        .unwrap();
    confirm(
        &state,
        &ada,
        "bill.mark_paid",
        json!({
            "bill_id": bill_id,
            "method": "ach",
            "paid_on": "2027-01-18",
            "reference": "ACH-XERO-1",
        }),
    )
    .await
    .unwrap();
    for _ in 0..8 {
        if payvy_server::ledger_worker::tick(&state).await.unwrap() == 0 {
            break;
        }
    }
    {
        let s = fake_state.lock().unwrap();
        assert_eq!(s.put_payment_calls, 1);
        assert_eq!(s.post_cn_calls, 1);
    }

    // Void via ledger.void: unlinks allocation + voids CreditNote, deletes Payment, then voids Invoice.
    let voided = confirm(&state, &ada, "ledger.void", json!({ "bill_id": bill_id }))
        .await
        .unwrap();
    assert_eq!(voided["result"]["status"], "voided");
    assert_eq!(voided["result"]["payments_voided"], 1);
    {
        let s = fake_state.lock().unwrap();
        let alloc_del = s
            .write_log
            .iter()
            .position(|l| l.starts_with("delete_allocation:"))
            .expect("delete_allocation");
        let cn_void = s
            .write_log
            .iter()
            .position(|l| l.starts_with("void_creditnote:"))
            .expect("void_creditnote");
        let pay_del = s
            .write_log
            .iter()
            .position(|l| l.starts_with("delete_payment:"))
            .expect("delete_payment");
        let inv_void = s
            .write_log
            .iter()
            .position(|l| l.starts_with("void_invoice:"))
            .expect("void_invoice");
        assert!(alloc_del < cn_void && cn_void < inv_void && pay_del < inv_void);
    }

    handle.abort();
    db.drop().await;
}

#[tokio::test]
async fn xero_sync_rotates_expiring_refresh_token_jit() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let fake_state = Arc::new(Mutex::new(FakeXeroServerState::default()));
    let (origin, handle) = start_fake_xero(fake_state.clone()).await;
    let xero = XeroOAuth::sandbox_at(
        &origin,
        "xero-client-id",
        "xero-client-secret",
        "https://app.payvy.example/settings/ledger",
    )
    .unwrap();
    let state = with_xero(&db, xero);
    let ada = person("ada");
    let claude = agent("claude-ap");

    let _ = connect_xero_tenant(&state, &ada, TENANT_A).await;
    assert_eq!(fake_state.lock().unwrap().refresh_count, 0);

    // Xero access token expires in 30 minutes; advance 29 minutes to enter the 2-minute JIT window.
    *db.clock.lock().unwrap() += Duration::minutes(29);
    fake_state.lock().unwrap().seen_auth_headers.clear();

    let synced = commit(&state, &claude, "ledger.sync", json!({}))
        .await
        .unwrap();
    assert_eq!(synced["result"]["counts"]["accounts"]["total"], 4);
    {
        let s = fake_state.lock().unwrap();
        assert_eq!(s.refresh_count, 1);
        assert!(
            s.seen_auth_headers
                .iter()
                .any(|h| h == "Bearer xero-refreshed-access-1")
        );
    }

    // Confirm no stray rows under other orgs (DEFAULT_ORG is clean).
    let mut tx = state.store.begin(DEFAULT_ORG).await.unwrap();
    let notices = payvy_store::ledger_duplicate_invoice_notices(&mut tx)
        .await
        .unwrap();
    tx.rollback().await.unwrap();
    assert!(notices.is_empty());

    handle.abort();
    db.drop().await;
}
