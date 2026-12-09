//! Several paying banks at once (#242): Mercury and Airwallex side by side,
//! against a real database and two small local fakes. No real bank is
//! called, and no real credential is used.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use payvy_server::commands::{CommandError, Mode};
use payvy_server::secrets::Sealer;
use payvy_server::{AirwallexConfig, Bank, payment_worker};
use serde_json::{Value, json};

mod common;
use common::{TestDb, agent, commit, confirm, person, set_workflow, status, vendor};

const TOKEN: &str = "secret-token:mercury_sandbox_good";
const CHECKING: &str = "acc-checking";
const KING: &str = "rcp-king";
const CLIENT_ID: &str = "fake-client-id-0001";
const API_KEY: &str = "fake-airwallex-api-key-do-not-log";
const BEN: &str = "ben-king";

type Reply = (StatusCode, Json<Value>);

// ── A fake Mercury: accounts, one recipient, direct payments ────────────────

#[derive(Default)]
struct Merc0 {
    keys: HashMap<String, String>,
    transactions: HashMap<String, Value>,
    posts: Vec<Value>,
}

#[derive(Clone, Default)]
struct Merc(Arc<Mutex<Merc0>>);

impl Merc {
    fn posts(&self) -> usize {
        self.0.lock().unwrap().posts.len()
    }
}

fn merc_authed(h: &HeaderMap) -> bool {
    h.get("authorization").and_then(|v| v.to_str().ok()) == Some(&format!("Bearer {TOKEN}"))
}

fn merc_refused() -> Reply {
    (
        StatusCode::UNAUTHORIZED,
        Json(json!({ "errors": { "message": "invalid token" } })),
    )
}

fn king() -> Value {
    json!({ "id": KING, "name": "King Environmental", "status": "active", "emails": ["ar@kingenv.com"],
            "electronicRoutingInfo": { "accountNumber": "000123456789", "routingNumber": "121000248", "electronicAccountType": "businessChecking" } })
}

async fn m_accounts(h: HeaderMap) -> Reply {
    if !merc_authed(&h) {
        return merc_refused();
    }
    (
        StatusCode::OK,
        Json(json!({ "accounts": [
            { "id": CHECKING, "name": "Ops Checking ••1234", "status": "active", "type": "mercury", "kind": "checking", "availableBalance": 52000.5, "canSendRealTimePayments": true }
        ] })),
    )
}

async fn m_recipients(h: HeaderMap) -> Reply {
    if !merc_authed(&h) {
        return merc_refused();
    }
    (
        StatusCode::OK,
        Json(json!({ "recipients": [king()], "page": {} })),
    )
}

async fn m_recipient(h: HeaderMap, Path(id): Path<String>) -> Reply {
    if !merc_authed(&h) {
        return merc_refused();
    }
    if id == KING {
        (StatusCode::OK, Json(king()))
    } else {
        (
            StatusCode::NOT_FOUND,
            Json(json!({ "errors": { "message": "not found" } })),
        )
    }
}

async fn m_send(
    State(f): State<Merc>,
    h: HeaderMap,
    Path(_account): Path<String>,
    Json(body): Json<Value>,
) -> Reply {
    if !merc_authed(&h) {
        return merc_refused();
    }
    let mut b = f.0.lock().unwrap();
    b.posts.push(body.clone());
    let key = body["idempotencyKey"].as_str().unwrap().to_owned();
    if let Some(id) = b.keys.get(&key) {
        let existing = b.transactions[id].clone();
        return (StatusCode::CONFLICT, Json(existing));
    }
    let id = format!("txn-{}", b.keys.len() + 1);
    let made = json!({ "id": id, "status": "pending", "amount": body["amount"], "counterpartyId": body["recipientId"],
                       "counterpartyName": "King Environmental",
                       "createdAt": "2027-01-15T00:00:00Z", "estimatedDeliveryDate": "2027-01-17T00:00:00Z" });
    b.keys.insert(key, id.clone());
    b.transactions.insert(id, made.clone());
    (StatusCode::OK, Json(made))
}

async fn m_transaction(State(f): State<Merc>, Path((_, id)): Path<(String, String)>) -> Reply {
    match f.0.lock().unwrap().transactions.get(&id) {
        Some(t) => (StatusCode::OK, Json(t.clone())),
        None => (StatusCode::NOT_FOUND, Json(json!({}))),
    }
}

async fn m_by_request(State(f): State<Merc>, Path(_): Path<String>) -> Reply {
    let b = f.0.lock().unwrap();
    let found: Vec<Value> = b.transactions.values().cloned().collect();
    (StatusCode::OK, Json(json!({ "transactions": found })))
}

// ── A fake Airwallex: login, beneficiaries, transfers ───────────────────────

#[derive(Default)]
struct Aw0 {
    beneficiaries: HashMap<String, Value>,
    transfers: Vec<Value>,
    creates: usize,
}

#[derive(Clone, Default)]
struct Aw(Arc<Mutex<Aw0>>);

impl Aw {
    fn new() -> Self {
        let f = Aw::default();
        f.0.lock().unwrap().beneficiaries.insert(
            BEN.into(),
            json!({
                "id": BEN,
                "beneficiary": {
                    "bank_details": {
                        "account_currency": "USD", "account_name": "King Environmental",
                        "account_number": "000777888999", "account_routing_type1": "aba",
                        "account_routing_value1": "021000021", "bank_country_code": "US",
                        "bank_name": "Test Bank", "local_clearing_system": "ACH"
                    },
                    "entity_type": "COMPANY", "type": "BANK_ACCOUNT"
                },
                "transfer_methods": ["LOCAL"]
            }),
        );
        f
    }
    fn creates(&self) -> usize {
        self.0.lock().unwrap().creates
    }
    fn authed(h: &HeaderMap) -> Option<Reply> {
        (h.get("authorization").and_then(|v| v.to_str().ok()) != Some("Bearer tok-ok")).then(|| {
            (
                StatusCode::UNAUTHORIZED,
                Json(json!({ "code": "unauthorized", "message": "bad token" })),
            )
        })
    }
}

async fn a_login(h: HeaderMap) -> Reply {
    let key = h.get("x-api-key").and_then(|v| v.to_str().ok());
    let id = h.get("x-client-id").and_then(|v| v.to_str().ok());
    if key != Some(API_KEY) || id != Some(CLIENT_ID) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "code": "credentials_invalid", "message": "invalid key" })),
        );
    }
    (
        StatusCode::CREATED,
        Json(json!({ "token": "tok-ok", "expires_at": "2099-01-01T00:00:00+0000" })),
    )
}

async fn a_balances(h: HeaderMap) -> Reply {
    if let Some(r) = Aw::authed(&h) {
        return r;
    }
    (
        StatusCode::OK,
        Json(json!([{ "currency": "USD", "available_amount": 12500.5,
                      "pending_amount": 0, "reserved_amount": 0 }])),
    )
}

async fn a_financial_transactions(h: HeaderMap) -> Reply {
    if let Some(r) = Aw::authed(&h) {
        return r;
    }
    (
        StatusCode::OK,
        Json(json!({ "items": [], "has_more": false })),
    )
}

async fn a_beneficiaries(State(f): State<Aw>, h: HeaderMap) -> Reply {
    if let Some(r) = Aw::authed(&h) {
        return r;
    }
    let items: Vec<Value> =
        f.0.lock()
            .unwrap()
            .beneficiaries
            .values()
            .cloned()
            .collect();
    (
        StatusCode::OK,
        Json(json!({ "items": items, "has_more": false })),
    )
}

async fn a_beneficiary(State(f): State<Aw>, h: HeaderMap, Path(id): Path<String>) -> Reply {
    if let Some(r) = Aw::authed(&h) {
        return r;
    }
    match f.0.lock().unwrap().beneficiaries.get(&id) {
        Some(b) => (StatusCode::OK, Json(b.clone())),
        None => (
            StatusCode::NOT_FOUND,
            Json(json!({ "code": "not_found", "message": "no such beneficiary" })),
        ),
    }
}

async fn a_validate(h: HeaderMap, Json(body): Json<Value>) -> Reply {
    if let Some(r) = Aw::authed(&h) {
        return r;
    }
    (
        StatusCode::OK,
        Json(json!({ "fee_amount": 0.5, "fee_currency": "USD",
                     "transfer_amount": body["transfer_amount"] })),
    )
}

async fn a_create(State(f): State<Aw>, h: HeaderMap, Json(body): Json<Value>) -> Reply {
    if let Some(r) = Aw::authed(&h) {
        return r;
    }
    let mut s = f.0.lock().unwrap();
    s.creates += 1;
    let request_id = body["request_id"].as_str().unwrap().to_owned();
    if s.transfers.iter().any(|t| t["request_id"] == request_id) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "code": "request_id_duplicate", "message": "request_id was used" })),
        );
    }
    let t = json!({
        "id": format!("tr-{}", s.transfers.len() + 1), "request_id": request_id, "status": "SENT",
        "beneficiary_id": body["beneficiary_id"], "source_currency": body["source_currency"],
        "transfer_currency": body["transfer_currency"], "transfer_amount": body["transfer_amount"],
        "created_at": "2027-01-15T00:00:00+0000", "updated_at": "2027-01-15T00:00:00+0000"
    });
    s.transfers.push(t.clone());
    (StatusCode::CREATED, Json(t))
}

async fn a_list_transfers(
    State(f): State<Aw>,
    h: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Reply {
    if let Some(r) = Aw::authed(&h) {
        return r;
    }
    let items: Vec<Value> =
        f.0.lock()
            .unwrap()
            .transfers
            .iter()
            .filter(|t| q.get("request_id").is_none_or(|r| t["request_id"] == *r))
            .cloned()
            .collect();
    (StatusCode::OK, Json(json!({ "items": items })))
}

async fn a_transfer(State(f): State<Aw>, h: HeaderMap, Path(id): Path<String>) -> Reply {
    if let Some(r) = Aw::authed(&h) {
        return r;
    }
    match f.0.lock().unwrap().transfers.iter().find(|t| t["id"] == id) {
        Some(t) => (StatusCode::OK, Json(t.clone())),
        None => (
            StatusCode::NOT_FOUND,
            Json(json!({ "code": "not_found", "message": "no such transfer" })),
        ),
    }
}

async fn serve(app: axum::Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

async fn db() -> Option<(TestDb, Merc, Aw)> {
    let mut db = TestDb::new().await?;
    let merc = Merc::default();
    let m_base = serve(
        axum::Router::new()
            .route("/accounts", get(m_accounts))
            .route("/recipients", get(m_recipients))
            .route("/recipient/{id}", get(m_recipient))
            .route(
                "/account/{account}/transactions",
                post(m_send).get(m_by_request),
            )
            .route("/account/{account}/transaction/{id}", get(m_transaction))
            .with_state(merc.clone()),
    )
    .await;
    let aw = Aw::new();
    let a_base = serve(
        axum::Router::new()
            .route("/authentication/login", post(a_login))
            .route("/balances/current", get(a_balances))
            .route("/financial_transactions", get(a_financial_transactions))
            .route("/beneficiaries", get(a_beneficiaries))
            .route("/beneficiaries/{id}", get(a_beneficiary))
            .route("/transfers/validate", post(a_validate))
            .route("/transfers/create", post(a_create))
            .route("/transfers", get(a_list_transfers))
            .route("/transfers/{id}", get(a_transfer))
            .with_state(aw.clone()),
    )
    .await;
    db.state = db.state.clone().with_bank(Bank {
        ramp: None,
        sealer: Sealer::from_hex(&"5a".repeat(32)).unwrap(),
        mercury_production: m_base.clone(),
        mercury_sandbox: m_base,
        rho_production: "http://127.0.0.1:9".into(),
        rho_sandbox: "http://127.0.0.1:9".into(),
        airwallex: AirwallexConfig::at(&a_base),
        webhook_base: None,
        outbound_ips: vec![],
    });
    Some((db, merc, aw))
}

// ── Helpers ─────────────────────────────────────────────────────────────────

async fn run(db: &TestDb, name: &str, input: Value) -> Result<Value, CommandError> {
    commit(&db.state, &person("robert"), name, input)
        .await
        .map(|r| r["result"].clone())
}

/// Mercury, then Airwallex beside it. Returns (mercury id, airwallex id).
async fn connect_both(db: &TestDb) -> (String, String) {
    let m = run(
        db,
        "bank.connect",
        json!({ "provider": "mercury", "token": TOKEN, "mode": "direct", "account_id": CHECKING,
                "environment": "sandbox" }),
    )
    .await
    .unwrap();
    assert_eq!(m["connection"]["is_default"], true);
    let a = run(
        db,
        "bank.connect",
        json!({ "provider": "airwallex", "client_id": CLIENT_ID, "api_key": API_KEY,
                "environment": "sandbox" }),
    )
    .await
    .unwrap();
    // Added beside Mercury, not replacing it.
    assert_eq!(a["connection"]["is_default"], false);
    assert!(a.get("detaches").is_none(), "{a}");
    (
        m["connection"]["id"].as_str().unwrap().to_owned(),
        a["connection"]["id"].as_str().unwrap().to_owned(),
    )
}

async fn payee(db: &TestDb, v: &str, connection: Option<&str>, recipient: &str) -> Value {
    let mut input = json!({ "vendor_id": v, "recipient_id": recipient, "method": "ach" });
    if let Some(c) = connection {
        input["connection_id"] = json!(c);
    }
    let p = commit(
        &db.state,
        &agent("claude-ap"),
        "vendor.propose_payee",
        input,
    )
    .await
    .unwrap();
    run(
        db,
        "vendor.accept_payee",
        json!({ "proposal_id": p["result"]["proposal"]["id"] }),
    )
    .await
    .unwrap()
}

/// A vendor whose pay step is `release` (manual or auto).
async fn king_vendor(db: &TestDb, name: &str, release: &str) -> String {
    let robert = person("robert");
    let v = vendor(&db.state, &robert, name).await;
    set_workflow(
        &db.state,
        &robert,
        Some(&v),
        json!([{ "id": "pay", "type": "pay", "release": release }]),
    )
    .await;
    v
}

async fn bill(db: &TestDb, v: &str, number: &str) -> String {
    common::bill(&db.state, &agent("claude-ap"), v, number, 45_900).await
}

async fn preview(db: &TestDb, name: &str, input: Value) -> Result<Value, CommandError> {
    payvy_server::commands::run(&db.state, &person("robert"), name, input, Mode::Preview)
        .await
        .map(|r| r["result"].clone())
}

async fn release(db: &TestDb, input: Value) -> Result<Value, CommandError> {
    confirm(&db.state, &person("robert"), "bill.release", input)
        .await
        .map(|r| r["result"].clone())
}

async fn bill_payments(db: &TestDb, id: &str) -> Vec<Value> {
    run(db, "bill.get", json!({ "bill_id": id })).await.unwrap()["payments"]
        .as_array()
        .cloned()
        .unwrap_or_default()
}

async fn set_preferred(db: &TestDb, v: &str, c: Option<&str>) -> Result<Value, CommandError> {
    run(
        db,
        "vendor.set_preferred_bank",
        json!({ "vendor_id": v, "connection_id": c }),
    )
    .await
}

fn conflict(e: Result<Value, CommandError>) -> String {
    match e {
        Err(CommandError::Conflict(m)) => m,
        other => panic!("expected a conflict, got {other:?}"),
    }
}

// ── Tests ───────────────────────────────────────────────────────────────────

#[tokio::test]
async fn two_banks_pay_side_by_side_through_the_preferred_one_unless_a_person_chooses() {
    let Some((db, merc, aw)) = db().await else {
        return;
    };
    let (m, a) = connect_both(&db).await;
    let got = run(&db, "bank.get", json!({})).await.unwrap();
    assert_eq!(got["paying"].as_array().unwrap().len(), 2);
    assert_eq!(got["connection"]["id"], m.as_str());
    assert_eq!(got["paying"][1]["is_default"], false);

    let v = king_vendor(&db, "Vendor 1", "manual").await;
    // No connection named: the default bank (Mercury).
    payee(&db, &v, None, KING).await;
    // Accepting a payee at Airwallex leaves the Mercury payee active.
    payee(&db, &v, Some(&a), BEN).await;
    let vg = run(&db, "vendor.get", json!({ "vendor_id": v }))
        .await
        .unwrap();
    let banks = vg["banks"].as_array().unwrap();
    assert_eq!(banks.len(), 2);
    for b in banks {
        assert_eq!(b["payee"]["status"], "active", "{b}");
    }
    assert_eq!(banks[0]["connection_id"], m.as_str());
    assert_eq!(banks[0]["payee"]["recipient_id"], KING);
    assert_eq!(banks[1]["payee"]["recipient_id"], BEN);
    assert!(vg["preferred_connection_id"].is_null());

    // Without a preference, the default bank pays; the preview offers both.
    let b1 = bill(&db, &v, "A-1").await;
    let p = preview(&db, "bill.release", json!({ "bill_id": b1 }))
        .await
        .unwrap();
    assert_eq!(p["pays_through"]["connection_id"], m.as_str());
    assert_eq!(p["bank_choices"].as_array().unwrap().len(), 2);

    // A preferred bank pays when the vendor has a payee there.
    set_preferred(&db, &v, Some(&a)).await.unwrap();
    assert!(
        set_preferred(&db, &v, Some(&a)).await.is_err(),
        "a no-op is an error"
    );
    let p = preview(&db, "bill.release", json!({ "bill_id": b1 }))
        .await
        .unwrap();
    assert_eq!(p["pays_through"]["connection_id"], a.as_str());
    assert_eq!(p["pays_through"]["is_preferred"], true);
    release(&db, json!({ "bill_id": b1 })).await.unwrap();
    assert_eq!(aw.creates(), 1);
    assert_eq!(merc.posts(), 0);
    assert_eq!(
        bill_payments(&db, &b1).await[0]["connection_id"],
        a.as_str()
    );

    // A person overrides it for one release.
    let b2 = bill(&db, &v, "A-2").await;
    release(&db, json!({ "bill_id": b2, "connection_id": m }))
        .await
        .unwrap();
    assert_eq!(merc.posts(), 1);
    assert_eq!(aw.creates(), 1);
    assert_eq!(
        bill_payments(&db, &b2).await[0]["connection_id"],
        m.as_str()
    );

    // An override needs the vendor's payee at that bank.
    let other = vendor(&db.state, &person("robert"), "Mercury Only Co").await;
    set_workflow(
        &db.state,
        &person("robert"),
        Some(&other),
        json!([{ "id": "pay", "type": "pay", "release": "manual" }]),
    )
    .await;
    payee(&db, &other, Some(&m), KING).await;
    let b3 = bill(&db, &other, "M-1").await;
    let why = conflict(
        preview(
            &db,
            "bill.release",
            json!({ "bill_id": b3, "connection_id": a }),
        )
        .await,
    );
    assert!(why.contains("has no accepted payee at"), "{why}");

    // Only a person sets the preferred bank.
    assert!(
        commit(
            &db.state,
            &agent("claude-ap"),
            "vendor.set_preferred_bank",
            json!({ "vendor_id": v, "connection_id": null }),
        )
        .await
        .is_err()
    );
    db.drop().await;
}

#[tokio::test]
async fn paying_together_goes_through_one_bank_and_never_mixes() {
    let Some((db, merc, aw)) = db().await else {
        return;
    };
    let (m, a) = connect_both(&db).await;
    let v = king_vendor(&db, "Vendor 2", "manual").await;
    payee(&db, &v, None, KING).await;
    payee(&db, &v, Some(&a), BEN).await;
    set_preferred(&db, &v, Some(&a)).await.unwrap();

    let ids = [bill(&db, &v, "T-1").await, bill(&db, &v, "T-2").await];
    let p = preview(&db, "bill.release_together", json!({ "bill_ids": ids }))
        .await
        .unwrap();
    assert_eq!(p["pays_through"]["connection_id"], a.as_str());
    assert_eq!(p["bank_choices"].as_array().unwrap().len(), 2);
    confirm(
        &db.state,
        &person("robert"),
        "bill.release_together",
        json!({ "bill_ids": ids, "connection_id": m }),
    )
    .await
    .unwrap();
    // One Mercury payment for the group, nothing at Airwallex.
    assert_eq!(merc.posts(), 1);
    assert_eq!(aw.creates(), 0);
    for id in &ids {
        assert_eq!(bill_payments(&db, id).await[0]["connection_id"], m.as_str());
    }

    // A vendor paid only through Mercury can't be grouped through Airwallex:
    // refused, naming the bill, rather than split into two payments.
    let other = king_vendor(&db, "Vendor 3", "manual").await;
    payee(&db, &other, Some(&m), KING).await;
    let more = [
        bill(&db, &other, "U-1").await,
        bill(&db, &other, "U-2").await,
    ];
    let why = conflict(
        preview(
            &db,
            "bill.release_together",
            json!({ "bill_ids": more, "connection_id": a }),
        )
        .await,
    );
    assert!(
        why.contains("bill U-") && why.contains("no accepted payee"),
        "{why}"
    );
    db.drop().await;
}

#[tokio::test]
async fn disconnecting_one_bank_leaves_the_other_banks_payees_and_payments_working() {
    let Some((db, merc, aw)) = db().await else {
        return;
    };
    let (m, a) = connect_both(&db).await;
    let v = king_vendor(&db, "Vendor 4", "manual").await;
    payee(&db, &v, None, KING).await;
    payee(&db, &v, Some(&a), BEN).await;
    // A Mercury payment in flight, and an Airwallex one.
    let b1 = bill(&db, &v, "D-1").await;
    release(&db, json!({ "bill_id": b1 })).await.unwrap();
    let b2 = bill(&db, &v, "D-2").await;
    release(&db, json!({ "bill_id": b2, "connection_id": a }))
        .await
        .unwrap();
    set_preferred(&db, &v, Some(&m)).await.unwrap();

    // Several paying banks: disconnecting needs to say which.
    assert!(run(&db, "bank.disconnect", json!({})).await.is_err());
    let out = run(&db, "bank.disconnect", json!({ "connection_id": m }))
        .await
        .unwrap();
    // The one bank left becomes the default; the vendor's preference is
    // cleared with the bank it named.
    assert_eq!(out["default_now"]["connection_id"], a.as_str());
    assert_eq!(out["preferred_cleared_for"][0], v.as_str());
    let got = run(&db, "bank.get", json!({})).await.unwrap();
    assert_eq!(got["connection"]["id"], a.as_str());

    // Airwallex's payee still pays; Mercury's no longer applies.
    let vg = run(&db, "vendor.get", json!({ "vendor_id": v }))
        .await
        .unwrap();
    assert_eq!(vg["banks"].as_array().unwrap().len(), 1);
    assert_eq!(vg["banks"][0]["payee"]["recipient_id"], BEN);
    let b3 = bill(&db, &v, "D-3").await;
    let p = preview(&db, "bill.release", json!({ "bill_id": b3 }))
        .await
        .unwrap();
    assert_eq!(p["pays_through"]["connection_id"], a.as_str());
    assert!(
        release(&db, json!({ "bill_id": b3, "connection_id": m }))
            .await
            .is_err()
    );
    release(&db, json!({ "bill_id": b3 })).await.unwrap();
    assert_eq!(aw.creates(), 2);
    assert_eq!(merc.posts(), 1);

    // Both earlier payments are still followed through their own banks.
    for b in [&b1, &b2] {
        let pay = &bill_payments(&db, b).await[0];
        let refreshed = run(&db, "payment.refresh", json!({ "payment_id": pay["id"] }))
            .await
            .unwrap();
        assert!(refreshed["payment"]["status"].is_string(), "{refreshed}");
    }
    db.drop().await;
}

#[tokio::test]
async fn auto_pay_uses_the_preferred_then_the_default_bank_and_never_switches() {
    let Some((db, merc, aw)) = db().await else {
        return;
    };
    let (m, a) = connect_both(&db).await;
    // The vendor's only payee is at Airwallex; Mercury is the default.
    let v = king_vendor(&db, "Vendor 5", "auto").await;
    payee(&db, &v, Some(&a), BEN).await;
    let b = bill(&db, &v, "P-1").await;
    let got = run(&db, "bill.get", json!({ "bill_id": b })).await.unwrap();
    assert_eq!(got["progress"]["status"], "awaiting_release", "{got}");
    let reason = got["progress"]["reason"].as_str().unwrap_or_default();
    assert!(reason.contains("never switches banks"), "{got}");
    assert_eq!(payment_worker::auto_pay(&db.state).await.unwrap(), 0);
    assert_eq!(aw.creates() + merc.posts(), 0);
    // Run directly, auto-pay refuses rather than switching banks.
    let why = conflict(
        commit(
            &db.state,
            &agent("workflow"),
            "bill.auto_pay",
            json!({ "bill_id": b }),
        )
        .await,
    );
    assert!(
        why.contains("not at its preferred or the default bank"),
        "{why}"
    );

    // Preferring Airwallex lets auto-pay use it.
    set_preferred(&db, &v, Some(&a)).await.unwrap();
    assert_eq!(
        status(&db.state, &person("robert"), &b).await,
        "ready_to_pay"
    );
    assert_eq!(payment_worker::auto_pay(&db.state).await.unwrap(), 1);
    assert_eq!(aw.creates(), 1);
    assert_eq!(merc.posts(), 0);

    // With payees at both and no preference, the default bank pays.
    let w = king_vendor(&db, "Vendor 6", "auto").await;
    payee(&db, &w, Some(&a), BEN).await;
    payee(&db, &w, Some(&m), KING).await;
    let b2 = bill(&db, &w, "P-2").await;
    assert_eq!(payment_worker::auto_pay(&db.state).await.unwrap(), 1);
    assert_eq!(merc.posts(), 1);
    assert_eq!(aw.creates(), 1);
    assert_eq!(
        bill_payments(&db, &b2).await[0]["connection_id"],
        m.as_str()
    );
    db.drop().await;
}

#[tokio::test]
async fn reconnecting_the_same_account_replaces_only_that_connection() {
    let Some((db, _merc, _aw)) = db().await else {
        return;
    };
    let (m, a) = connect_both(&db).await;
    let v = king_vendor(&db, "Vendor 7", "manual").await;
    payee(&db, &v, None, KING).await;
    payee(&db, &v, Some(&a), BEN).await;

    let again = json!({ "provider": "mercury", "token": TOKEN, "mode": "direct",
                        "account_id": CHECKING, "environment": "sandbox" });
    let why = conflict(run(&db, "bank.connect", again.clone()).await);
    assert!(why.contains("already connected"), "{why}");
    let mut replace = again;
    replace["replace"] = json!(true);
    let out = run(&db, "bank.connect", replace).await.unwrap();
    assert_eq!(out["detaches"]["connection_id"], m.as_str());
    assert_eq!(out["detaches"]["accepted_payees"], 1);
    // The replacement keeps being the default; Airwallex is untouched.
    assert_eq!(out["connection"]["is_default"], true);
    let vg = run(&db, "vendor.get", json!({ "vendor_id": v }))
        .await
        .unwrap();
    let banks = vg["banks"].as_array().unwrap();
    assert_eq!(banks.len(), 2);
    assert!(banks[0]["payee"].is_null(), "{vg}");
    assert_eq!(banks[1]["connection_id"], a.as_str());
    assert_eq!(banks[1]["payee"]["recipient_id"], BEN);
    db.drop().await;
}

#[tokio::test]
async fn the_default_bank_is_a_persons_choice() {
    let Some((db, _merc, _aw)) = db().await else {
        return;
    };
    let (m, a) = connect_both(&db).await;
    assert!(
        commit(
            &db.state,
            &agent("claude-ap"),
            "bank.set_default",
            json!({ "connection_id": a }),
        )
        .await
        .is_err()
    );
    let why = conflict(run(&db, "bank.set_default", json!({ "connection_id": m })).await);
    assert!(why.contains("already the default"), "{why}");
    run(&db, "bank.set_default", json!({ "connection_id": a }))
        .await
        .unwrap();
    let got = run(&db, "bank.get", json!({})).await.unwrap();
    assert_eq!(got["connection"]["id"], a.as_str());
    assert_eq!(got["paying"][0]["id"], a.as_str());
    let events = run(&db, "event.list", json!({ "limit": 100 }))
        .await
        .unwrap();
    assert!(events.to_string().contains("bank.default_set"));
    db.drop().await;
}
