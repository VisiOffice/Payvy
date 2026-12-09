//! Paying through Airwallex, against a real database and a local fake
//! Airwallex that keeps beneficiaries, request ids and transfer statuses the
//! way the real API does. No real Airwallex is called, and no real
//! credential is used.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use payvy_server::commands::CommandError;
use payvy_server::secrets::Sealer;
use payvy_server::{AirwallexConfig, Bank, payment_worker};
use serde_json::{Value, json};

mod common;
use common::{TestDb, agent, commit, confirm, person, set_workflow, status, vendor};

const CLIENT_ID: &str = "fake-client-id-0001";
const API_KEY: &str = "fake-airwallex-api-key-do-not-log";
const NEW_KEY: &str = "fake-airwallex-api-key-the-second";
const ACCOUNT: &str = "000123456789";
const BEN: &str = "ben-king";

/// What the next transfer creation does instead of answering.
#[derive(Clone, Copy)]
enum Next {
    /// Made, but the answer was lost (a 500).
    Lose,
    /// Not made; a 500.
    Fail,
    /// Refused: a 400 that quotes an account number.
    Refuse,
    /// The key may not create transfers.
    Forbid,
}

#[derive(Default)]
struct State0 {
    keys: HashSet<String>,
    logins: usize,
    /// Paths answered 403.
    forbidden: HashSet<&'static str>,
    beneficiaries: HashMap<String, Value>,
    transfers: Vec<Value>,
    creates: Vec<Value>,
    validates: usize,
    next: Option<Next>,
    /// The status a new transfer starts in.
    start: Option<&'static str>,
    /// Airwallex has forgotten request_ids (it remembers them 7 days).
    forgotten: bool,
}

#[derive(Clone, Default)]
struct Fake(Arc<Mutex<State0>>);

type Reply = (StatusCode, Json<Value>);

fn beneficiary(id: &str, name: &str, account: &str, clearing: &str) -> Value {
    json!({
        "id": id,
        "beneficiary": {
            "bank_details": {
                "account_currency": "USD", "account_name": name, "account_number": account,
                "account_routing_type1": "aba", "account_routing_value1": "021000021",
                "bank_country_code": "US", "bank_name": "Test Bank",
                "local_clearing_system": clearing
            },
            "entity_type": "COMPANY", "type": "BANK_ACCOUNT"
        },
        "transfer_methods": ["LOCAL"]
    })
}

impl Fake {
    fn new() -> Self {
        let f = Fake::default();
        {
            let mut s = f.0.lock().unwrap();
            s.keys.insert(API_KEY.into());
            s.keys.insert(NEW_KEY.into());
            s.beneficiaries.insert(
                BEN.into(),
                beneficiary(BEN, "King Environmental", ACCOUNT, "ACH"),
            );
            s.beneficiaries.insert(
                "ben-fast".into(),
                beneficiary("ben-fast", "Fast Pay LLC", "000555666777", "FEDNOW"),
            );
            s.beneficiaries.insert(
                "ben-eur".into(),
                json!({ "id": "ben-eur", "beneficiary": { "bank_details": {
                    "account_currency": "EUR", "account_name": "Euro GmbH", "iban": "DE89370400440532013000",
                    "bank_country_code": "DE", "local_clearing_system": "" } }, "transfer_methods": ["SWIFT"] }),
            );
        }
        f
    }
    fn creates(&self) -> usize {
        self.0.lock().unwrap().creates.len()
    }
    fn transfers(&self) -> Vec<Value> {
        self.0.lock().unwrap().transfers.clone()
    }
    fn set_status(&self, status: &str) {
        let mut s = self.0.lock().unwrap();
        let t = s.transfers.last_mut().unwrap();
        t["status"] = json!(status);
    }
    fn next(&self, n: Next) {
        self.0.lock().unwrap().next = Some(n);
    }
    fn forbid(&self, path: &'static str) {
        self.0.lock().unwrap().forbidden.insert(path);
    }
    fn allow(&self, path: &'static str) {
        self.0.lock().unwrap().forbidden.remove(path);
    }
    fn change_account(&self, id: &str, account: &str) {
        let mut s = self.0.lock().unwrap();
        let name = s.beneficiaries[id]["beneficiary"]["bank_details"]["account_name"]
            .as_str()
            .unwrap()
            .to_owned();
        s.beneficiaries
            .insert(id.into(), beneficiary(id, &name, account, "ACH"));
    }
    /// A transfer someone else made under `request_id`.
    fn plant(&self, request_id: &str, amount: &str) {
        let mut s = self.0.lock().unwrap();
        s.transfers.push(json!({
            "id": "tr-planted", "request_id": request_id, "status": "SENT",
            "beneficiary_id": BEN, "source_currency": "USD", "transfer_currency": "USD",
            "transfer_amount": amount, "created_at": "2027-01-15T00:00:00+0000",
            "updated_at": "2027-01-15T00:00:00+0000"
        }));
    }
    fn authed(&self, h: &HeaderMap, path: &'static str) -> Option<Reply> {
        let ok = h.get("authorization").and_then(|v| v.to_str().ok()) == Some("Bearer tok-ok");
        if !ok {
            return Some((
                StatusCode::UNAUTHORIZED,
                Json(json!({ "code": "unauthorized", "message": "bad token" })),
            ));
        }
        if self.0.lock().unwrap().forbidden.contains(path) {
            return Some((
                StatusCode::FORBIDDEN,
                Json(json!({ "code": "forbidden", "message": "the key lacks this scope" })),
            ));
        }
        None
    }
}

async fn login(State(f): State<Fake>, h: HeaderMap) -> Reply {
    let key = h
        .get("x-api-key")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let id = h
        .get("x-client-id")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let mut s = f.0.lock().unwrap();
    if id != CLIENT_ID || !s.keys.contains(key) {
        // Airwallex's own error text; Payvy must not echo the key either way.
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "code": "credentials_invalid", "message": format!("invalid key {key}") })),
        );
    }
    s.logins += 1;
    (
        StatusCode::CREATED,
        Json(json!({ "token": "tok-ok", "expires_at": "2099-01-01T00:00:00+0000" })),
    )
}

async fn balances(State(f): State<Fake>, h: HeaderMap) -> Reply {
    if let Some(r) = f.authed(&h, "/balances/current") {
        return r;
    }
    (
        StatusCode::OK,
        Json(json!([{ "currency": "USD", "available_amount": 12500.5,
                      "pending_amount": 0, "reserved_amount": 10 }])),
    )
}

async fn financial_transactions(State(f): State<Fake>, h: HeaderMap) -> Reply {
    if let Some(r) = f.authed(&h, "/financial_transactions") {
        return r;
    }
    (
        StatusCode::OK,
        Json(
            json!({ "items": [{ "id": "ft-1", "amount": -459.0, "fee": 0, "currency": "USD",
            "status": "SETTLED", "source_id": "tr-1", "source_type": "PAYOUT",
            "created_at": "2027-01-15T00:00:00+0000" }], "has_more": false }),
        ),
    )
}

async fn beneficiaries(State(f): State<Fake>, h: HeaderMap) -> Reply {
    if let Some(r) = f.authed(&h, "/beneficiaries") {
        return r;
    }
    let s = f.0.lock().unwrap();
    let mut items: Vec<Value> = s.beneficiaries.values().cloned().collect();
    items.sort_by_key(|b| b["id"].as_str().unwrap().to_owned());
    (
        StatusCode::OK,
        Json(json!({ "items": items, "has_more": false })),
    )
}

async fn one_beneficiary(State(f): State<Fake>, h: HeaderMap, Path(id): Path<String>) -> Reply {
    if let Some(r) = f.authed(&h, "/beneficiaries") {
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

async fn validate(State(f): State<Fake>, h: HeaderMap, Json(body): Json<Value>) -> Reply {
    if let Some(r) = f.authed(&h, "/transfers/create") {
        return r;
    }
    f.0.lock().unwrap().validates += 1;
    (
        StatusCode::OK,
        Json(json!({ "fee_amount": 0.5, "fee_currency": "USD",
                     "transfer_amount": body["transfer_amount"] })),
    )
}

async fn create(State(f): State<Fake>, h: HeaderMap, Json(body): Json<Value>) -> Reply {
    if let Some(r) = f.authed(&h, "/transfers/create") {
        return r;
    }
    let mut s = f.0.lock().unwrap();
    s.creates.push(body.clone());
    let request_id = body["request_id"].as_str().unwrap().to_owned();
    if !s.forgotten && s.transfers.iter().any(|t| t["request_id"] == request_id) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "code": "request_id_duplicate", "message": "request_id was used" })),
        );
    }
    match s.next.take() {
        Some(Next::Fail) => (
            StatusCode::BAD_GATEWAY,
            Json(json!({ "code": "unavailable", "message": "try later" })),
        ),
        Some(Next::Refuse) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "code": "invalid_argument",
                             "message": format!("beneficiary account {ACCOUNT} is closed") })),
        ),
        Some(Next::Forbid) => (
            StatusCode::FORBIDDEN,
            Json(json!({ "code": "forbidden", "message": "no transfer permission" })),
        ),
        lose @ (Some(Next::Lose) | None) => {
            let id = format!("tr-{}", s.transfers.len() + 1);
            let t = json!({
                "id": id, "request_id": request_id, "status": s.start.unwrap_or("SENT"),
                "beneficiary_id": body["beneficiary_id"], "source_currency": body["source_currency"],
                "transfer_currency": body["transfer_currency"], "transfer_amount": body["transfer_amount"],
                "created_at": "2027-01-15T00:00:00+0000", "updated_at": "2027-01-15T00:00:00+0000"
            });
            s.transfers.push(t.clone());
            if lose.is_some() {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({ "code": "internal_error", "message": "lost" })),
                );
            }
            (StatusCode::CREATED, Json(t))
        }
    }
}

async fn list_transfers(
    State(f): State<Fake>,
    h: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Reply {
    if let Some(r) = f.authed(&h, "/transfers") {
        return r;
    }
    let s = f.0.lock().unwrap();
    let items: Vec<Value> = s
        .transfers
        .iter()
        .filter(|t| q.get("request_id").is_none_or(|r| t["request_id"] == *r))
        .cloned()
        .collect();
    (StatusCode::OK, Json(json!({ "items": items })))
}

async fn one_transfer(State(f): State<Fake>, h: HeaderMap, Path(id): Path<String>) -> Reply {
    if let Some(r) = f.authed(&h, "/transfers") {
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

async fn fake_airwallex() -> (Fake, String) {
    let fake = Fake::new();
    let app = axum::Router::new()
        .route("/authentication/login", post(login))
        .route("/balances/current", get(balances))
        .route("/financial_transactions", get(financial_transactions))
        .route("/beneficiaries", get(beneficiaries))
        .route("/beneficiaries/{id}", get(one_beneficiary))
        .route("/transfers/validate", post(validate))
        .route("/transfers/create", post(create))
        .route("/transfers", get(list_transfers))
        .route("/transfers/{id}", get(one_transfer))
        .with_state(fake.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (fake, format!("http://{addr}"))
}

async fn db() -> Option<(TestDb, Fake)> {
    let mut db = TestDb::new().await?;
    let (fake, base) = fake_airwallex().await;
    db.state = db.state.clone().with_bank(Bank {
        ramp: None,
        sealer: Sealer::from_hex(&"5a".repeat(32)).unwrap(),
        mercury_production: "http://127.0.0.1:9".into(),
        mercury_sandbox: "http://127.0.0.1:9".into(),
        rho_production: "http://127.0.0.1:9".into(),
        rho_sandbox: "http://127.0.0.1:9".into(),
        airwallex: AirwallexConfig::at(&base),
        webhook_base: None,
        outbound_ips: vec!["203.0.113.7".parse().unwrap()],
    });
    Some((db, fake))
}

async fn connect(db: &TestDb) -> Value {
    commit(
        &db.state,
        &person("robert"),
        "bank.connect",
        json!({ "provider": "airwallex", "client_id": CLIENT_ID, "api_key": API_KEY,
                "environment": "sandbox" }),
    )
    .await
    .unwrap()["result"]
        .clone()
}

async fn propose(
    db: &TestDb,
    v: &str,
    recipient: &str,
    method: &str,
) -> Result<Value, CommandError> {
    commit(
        &db.state,
        &agent("claude-ap"),
        "vendor.propose_payee",
        json!({ "vendor_id": v, "recipient_id": recipient, "method": method }),
    )
    .await
}

async fn accept(db: &TestDb, proposal: &Value) -> Result<Value, CommandError> {
    commit(
        &db.state,
        &person("robert"),
        "vendor.accept_payee",
        json!({ "proposal_id": proposal["result"]["proposal"]["id"] }),
    )
    .await
}

/// King Environmental, paid by ACH to its Airwallex beneficiary, with bills
/// that wait for a manual release.
async fn king_vendor(db: &TestDb) -> String {
    let robert = person("robert");
    let v = vendor(&db.state, &robert, "King Environmental").await;
    set_workflow(
        &db.state,
        &robert,
        Some(&v),
        json!([{ "id": "pay", "type": "pay", "release": "manual" }]),
    )
    .await;
    let p = propose(db, &v, BEN, "ach").await.unwrap();
    accept(db, &p).await.unwrap();
    v
}

async fn bill(db: &TestDb, v: &str) -> String {
    common::bill(&db.state, &agent("claude-ap"), v, "189727", 45_900).await
}

async fn get_bill(db: &TestDb, id: &str) -> Value {
    commit(
        &db.state,
        &person("robert"),
        "bill.get",
        json!({ "bill_id": id }),
    )
    .await
    .unwrap()["result"]
        .clone()
}

async fn release(db: &TestDb, id: &str) -> Result<Value, CommandError> {
    confirm(
        &db.state,
        &person("robert"),
        "bill.release",
        json!({ "bill_id": id }),
    )
    .await
    .map(|r| r["result"].clone())
}

async fn refresh(db: &TestDb, payment: &Value) -> Value {
    commit(
        &db.state,
        &person("robert"),
        "payment.refresh",
        json!({ "payment_id": payment["id"] }),
    )
    .await
    .unwrap()["result"]["payment"]
        .clone()
}

async fn bank_get(db: &TestDb) -> Value {
    commit(&db.state, &person("robert"), "bank.get", json!({}))
        .await
        .unwrap()["result"]
        .clone()
}

async fn inbox(db: &TestDb) -> Value {
    commit(&db.state, &person("robert"), "inbox.get", json!({}))
        .await
        .unwrap()["result"]
        .clone()
}

/// Every event Payvy recorded, as text.
async fn events(db: &TestDb) -> String {
    commit(
        &db.state,
        &person("robert"),
        "event.list",
        json!({ "limit": 500 }),
    )
    .await
    .unwrap()
    .to_string()
}

/// Nothing secret leaks: no API key, client secret, bearer token or
/// account number in what Payvy shows.
fn clean(text: &str) {
    for secret in [API_KEY, NEW_KEY, "tok-ok", ACCOUNT, "000555666777"] {
        assert!(!text.contains(secret), "{secret} leaked: {text}");
    }
}

#[tokio::test]
async fn connecting_checks_the_key_and_records_what_it_can_do() {
    let Some((db, fake)) = db().await else { return };
    let robert = person("robert");

    // A bad key is refused, without echoing it.
    let err = commit(
        &db.state,
        &robert,
        "bank.connect",
        json!({ "provider": "airwallex", "client_id": CLIENT_ID,
                "api_key": "fake-airwallex-api-key-wrong-one", "environment": "sandbox" }),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, CommandError::Invalid(_)), "{err:?}");
    let m = err.to_string();
    assert!(m.contains("Beneficiaries Read"), "{m}");
    assert!(!m.contains("fake-airwallex-api-key-wrong-one"), "{m}");

    // Agents can't connect a bank.
    let err = commit(
        &db.state,
        &agent("claude-ap"),
        "bank.connect",
        json!({ "provider": "airwallex", "client_id": CLIENT_ID, "api_key": API_KEY }),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, CommandError::PersonOnly(_)), "{err:?}");

    // A good key connects as the paying bank.
    let out = connect(&db).await;
    assert_eq!(out["connection"]["provider"], "airwallex");
    assert_eq!(out["connection"]["mode"], "api");
    assert_eq!(out["airwallex"]["can"]["beneficiaries"], true);
    assert_eq!(out["airwallex"]["can"]["transfers"], "unknown");
    assert!(out["warnings"].as_array().unwrap().is_empty(), "{out:#}");
    clean(&out.to_string());
    let got = bank_get(&db).await;
    assert_eq!(got["connection"]["capability"], "pay");
    assert_eq!(got["connection"]["airwallex"]["approval"], "unknown");
    assert!(got["connection"].get("token_sealed").is_none(), "{got:#}");

    // It answers bank.accounts and bank.transactions itself.
    let accounts = commit(&db.state, &robert, "bank.accounts", json!({}))
        .await
        .unwrap();
    assert_eq!(accounts["result"]["provider"], "airwallex");
    assert_eq!(
        accounts["result"]["accounts"][0]["available_cents"],
        1_250_050
    );
    let txns = commit(
        &db.state,
        &robert,
        "bank.transactions",
        json!({ "posted_after": "2027-01-01T00:00:00Z" }),
    )
    .await
    .unwrap();
    assert_eq!(txns["result"]["transactions"][0]["amount_minor"], -45_900);
    let err = commit(
        &db.state,
        &robert,
        "bank.transactions",
        json!({ "search": "King" }),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, CommandError::Invalid(_)), "{err:?}");

    // A key that can't read beneficiaries connects, says so, and can't
    // choose payees.
    fake.forbid("/beneficiaries");
    let out = commit(
        &db.state,
        &robert,
        "bank.connect",
        json!({ "provider": "airwallex", "client_id": CLIENT_ID, "api_key": API_KEY,
                "environment": "sandbox", "replace": true }),
    )
    .await
    .unwrap()["result"]
        .clone();
    assert_eq!(out["airwallex"]["can"]["beneficiaries"], false);
    assert!(
        out["warnings"].to_string().contains("Beneficiaries Read"),
        "{out:#}"
    );
    let err = commit(&db.state, &robert, "bank.recipients", json!({}))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("Beneficiaries Read"), "{err}");

    // Replacing the key keeps the connection and probes again.
    fake.allow("/beneficiaries");
    let before = bank_get(&db).await["connection"]["id"].clone();
    let replaced = confirm(
        &db.state,
        &robert,
        "bank.replace_token",
        json!({ "client_id": CLIENT_ID, "api_key": NEW_KEY }),
    )
    .await
    .unwrap();
    clean(&replaced.to_string());
    let got = bank_get(&db).await;
    assert_eq!(got["connection"]["id"], before);
    assert_eq!(got["connection"]["airwallex"]["can"]["beneficiaries"], true);
    // A Mercury token isn't an Airwallex key.
    let err = confirm(
        &db.state,
        &robert,
        "bank.replace_token",
        json!({ "token": "secret-token:x" }),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, CommandError::Invalid(_)), "{err:?}");

    clean(&events(&db).await);
    db.drop().await;
}

#[tokio::test]
async fn beneficiaries_are_listed_and_proposed_by_their_rail() {
    let Some((db, _fake)) = db().await else {
        return;
    };
    connect(&db).await;
    let robert = person("robert");
    let listed = commit(&db.state, &agent("claude-ap"), "bank.recipients", json!({}))
        .await
        .unwrap();
    clean(&listed.to_string());
    let recipients = listed["result"]["recipients"].as_array().unwrap();
    let king = recipients.iter().find(|r| r["id"] == BEN).unwrap();
    assert_eq!(king["methods"][0]["method"], "ach");
    assert_eq!(king["display"], "USD ACH ••6789");
    assert!(king["fingerprint"].as_str().unwrap().len() == 64);
    let euro = recipients.iter().find(|r| r["id"] == "ben-eur").unwrap();
    assert!(euro["methods"].as_array().unwrap().is_empty());

    let v = vendor(&db.state, &robert, "King Environmental").await;
    // RTP isn't something Airwallex sends.
    let err = propose(&db, &v, BEN, "real_time_payment")
        .await
        .unwrap_err();
    assert!(matches!(err, CommandError::Invalid(_)), "{err:?}");
    assert!(err.to_string().contains("FedNow, not RTP"), "{err}");
    // The rail is the beneficiary's: an ACH beneficiary isn't paid by FedNow.
    let err = propose(&db, &v, BEN, "fednow").await.unwrap_err();
    assert!(err.to_string().contains("isn't set up for fednow"), "{err}");
    let err = propose(&db, &v, "ben-eur", "ach").await.unwrap_err();
    assert!(err.to_string().contains("USD"), "{err}");
    let err = propose(&db, &v, "ben-missing", "ach").await.unwrap_err();
    assert!(matches!(err, CommandError::NotFound(_)), "{err:?}");

    let p = propose(&db, &v, "ben-fast", "fednow").await.unwrap();
    assert_eq!(p["result"]["proposal"]["method"], "fednow");
    assert_eq!(p["result"]["proposal"]["destination"], "USD FEDNOW ••6777");
    assert!(p["result"]["proposal"]["destination_fingerprint"].is_string());
    let accepted = accept(&db, &p).await.unwrap();
    clean(&accepted.to_string());
    clean(&events(&db).await);
    db.drop().await;
}

#[tokio::test]
async fn a_changed_or_missing_beneficiary_blocks_paying_until_accepted_again() {
    let Some((db, fake)) = db().await else { return };
    connect(&db).await;
    let robert = person("robert");
    let v = vendor(&db.state, &robert, "King Environmental").await;

    // Changed between proposal and acceptance: refused.
    let p = propose(&db, &v, BEN, "ach").await.unwrap();
    fake.change_account(BEN, "000999888777");
    let err = accept(&db, &p).await.unwrap_err();
    assert!(matches!(err, CommandError::Conflict(_)), "{err:?}");
    assert!(err.to_string().contains("changed"), "{err}");
    let p = propose(&db, &v, BEN, "ach").await.unwrap();
    accept(&db, &p).await.unwrap();
    set_workflow(
        &db.state,
        &robert,
        Some(&v),
        json!([{ "id": "pay", "type": "pay", "release": "manual" }]),
    )
    .await;
    let b = bill(&db, &v).await;

    // Changed after acceptance: the preview and the release refuse.
    fake.change_account(BEN, "000111222333");
    let err = commands_preview_release(&db, &b).await.unwrap_err();
    assert!(
        err.to_string().contains("changed since they were accepted"),
        "{err}"
    );
    clean(&err.to_string());
    assert_eq!(fake.creates(), 0);
    assert_eq!(status(&db.state, &robert, &b).await, "awaiting_release");

    // Accepted again: paid.
    let p = propose(&db, &v, BEN, "ach").await.unwrap();
    accept(&db, &p).await.unwrap();
    let out = release(&db, &b).await.unwrap();
    assert_eq!(out["payments"][0]["status"], "pending");

    // Gone: refused.
    let b2 = common::bill(&db.state, &agent("claude-ap"), &v, "189728", 1_000).await;
    fake.0.lock().unwrap().beneficiaries.remove(BEN);
    let err = release(&db, &b2).await.unwrap_err();
    assert!(err.to_string().contains("is gone"), "{err}");
    assert_eq!(fake.creates(), 1);
    db.drop().await;
}

async fn commands_preview_release(db: &TestDb, bill: &str) -> Result<Value, CommandError> {
    payvy_server::commands::run(
        &db.state,
        &person("robert"),
        "bill.release",
        json!({ "bill_id": bill }),
        payvy_server::commands::Mode::Preview,
    )
    .await
}

#[tokio::test]
async fn a_release_validates_then_creates_one_transfer_and_follows_it_to_paid_and_returned() {
    let Some((db, fake)) = db().await else { return };
    connect(&db).await;
    let v = king_vendor(&db).await;
    let b = bill(&db, &v).await;

    let preview = commands_preview_release(&db, &b).await.unwrap();
    assert_eq!(
        preview["result"]["payment_plan"]["checked"]["validated"], true,
        "{preview:#}"
    );
    assert_eq!(
        preview["result"]["payment_plan"]["checked"]["fee_cents"],
        50
    );
    assert_eq!(fake.creates(), 0);

    let out = release(&db, &b).await.unwrap();
    let payment = out["payments"][0].clone();
    assert_eq!(payment["status"], "pending");
    assert_eq!(payment["transaction_id"], "tr-1");
    let creates = fake.0.lock().unwrap().creates.clone();
    assert_eq!(creates.len(), 1);
    assert_eq!(creates[0]["request_id"], payment["idempotency_key"]);
    assert_eq!(creates[0]["beneficiary_id"], BEN);
    assert_eq!(creates[0]["source_currency"], "USD");
    assert!(creates[0].get("local_clearing_system").is_none());
    assert_eq!(
        fake.0.lock().unwrap().validates,
        2,
        "preview, and the confirm's preview"
    );
    let got = bank_get(&db).await;
    assert_eq!(
        got["connection"]["airwallex"]["can"]["transfers"],
        "allowed"
    );
    assert_eq!(got["connection"]["airwallex"]["approval"], "off");

    fake.set_status("PAID");
    let p = refresh(&db, &payment).await;
    assert_eq!(p["status"], "sent");
    assert_eq!(get_bill(&db, &b).await["bill"]["state"], "paid");

    // FAILED after PAID is a return: the bill opens again.
    fake.set_status("FAILED");
    assert_eq!(check(&db).await, 1);
    let got = get_bill(&db, &b).await;
    assert_eq!(got["payments"][0]["status"], "returned");
    assert_ne!(got["bill"]["state"], "paid");
    clean(&got.to_string());
    clean(&events(&db).await);
    db.drop().await;
}

/// Lets the payment checker see every payment again, and runs it.
async fn check(db: &TestDb) -> usize {
    db.advance(1);
    payment_worker::tick(&db.state).await.unwrap()
}

#[tokio::test]
async fn a_lost_answer_is_adopted_from_the_duplicate_request_id() {
    let Some((db, fake)) = db().await else { return };
    connect(&db).await;
    let v = king_vendor(&db).await;
    let b = bill(&db, &v).await;

    fake.next(Next::Lose);
    let out = release(&db, &b).await.unwrap();
    let payment = out["payments"][0].clone();
    assert_eq!(payment["status"], "submitting");

    // The resend finds the transfer under its request_id and adopts it
    // without posting again.
    let p = refresh(&db, &payment).await;
    assert_eq!(p["status"], "pending");
    assert_eq!(p["transaction_id"], "tr-1");
    assert_eq!(fake.creates(), 1);
    assert_eq!(fake.transfers().len(), 1);
    db.drop().await;
}

#[tokio::test]
async fn a_transfer_airwallex_no_longer_remembers_the_key_for_is_never_made_twice() {
    let Some((db, fake)) = db().await else { return };
    connect(&db).await;
    let v = king_vendor(&db).await;
    let b = bill(&db, &v).await;

    fake.next(Next::Lose);
    let out = release(&db, &b).await.unwrap();
    let payment = out["payments"][0].clone();
    assert_eq!(payment["status"], "submitting");

    // Past Airwallex's 7 days a repeated request_id would be accepted as
    // new. Payvy looks the key up first, so it still adopts the one transfer.
    fake.0.lock().unwrap().forgotten = true;
    let p = refresh(&db, &payment).await;
    assert_eq!(p["transaction_id"], "tr-1");
    assert_eq!(fake.creates(), 1);
    assert_eq!(fake.transfers().len(), 1);
    db.drop().await;
}

#[tokio::test]
async fn a_different_transfer_under_the_request_id_is_left_for_a_person() {
    let Some((db, fake)) = db().await else { return };
    connect(&db).await;
    let v = king_vendor(&db).await;
    let b = bill(&db, &v).await;
    fake.plant(&format!("payvy-{}-1", b.replace('-', "")), "1.00");

    let out = release(&db, &b).await.unwrap();
    let payment = out["payments"][0].clone();
    assert_eq!(payment["status"], "submitting");
    assert!(payment["transaction_id"].is_null());
    let notices = inbox(&db).await["bank_notices"].clone();
    assert_eq!(notices[0]["kind"], "airwallex_check", "{notices:#}");
    assert_eq!(notices[0]["bank_status"], "request_id_mismatch");
    assert_ne!(get_bill(&db, &b).await["bill"]["state"], "paid");
    db.drop().await;
}

#[tokio::test]
async fn after_a_day_payvy_never_creates_again_and_asks_a_person() {
    let Some((db, fake)) = db().await else { return };
    connect(&db).await;
    let v = king_vendor(&db).await;
    let b = bill(&db, &v).await;

    fake.next(Next::Fail);
    let out = release(&db, &b).await.unwrap();
    assert_eq!(out["payments"][0]["status"], "submitting");
    assert_eq!(fake.creates(), 1);
    assert!(
        inbox(&db).await["bank_notices"]
            .as_array()
            .unwrap()
            .is_empty()
    );

    // A day on: only looked up, never created again.
    check(&db).await;
    assert_eq!(fake.creates(), 1);
    let got = get_bill(&db, &b).await;
    assert_eq!(got["payments"][0]["status"], "submitting");
    let inbox = inbox(&db).await;
    assert_eq!(
        inbox["bank_notices"][0]["kind"], "airwallex_check",
        "{inbox:#}"
    );
    assert!(
        inbox["bank_notices"][0]["message"]
            .as_str()
            .unwrap()
            .contains("Check Airwallex")
    );

    // If it turns up under the request id, it is adopted.
    fake.plant(&format!("payvy-{}-1", b.replace('-', "")), "459.00");
    assert_eq!(check(&db).await, 1);
    assert_eq!(fake.creates(), 1);
    assert_eq!(get_bill(&db, &b).await["payments"][0]["status"], "pending");
    db.drop().await;
}

#[tokio::test]
async fn refusals_fail_the_payment_without_numbers_and_a_permission_refusal_blocks_release() {
    let Some((db, fake)) = db().await else { return };
    connect(&db).await;
    let v = king_vendor(&db).await;
    let b = bill(&db, &v).await;
    let robert = person("robert");

    fake.next(Next::Refuse);
    let out = release(&db, &b).await.unwrap();
    assert_eq!(out["payments"][0]["status"], "failed");
    let failure = out["payments"][0]["failure"].as_str().unwrap();
    assert!(failure.contains("closed"), "{failure}");
    clean(&out.to_string());
    assert_eq!(status(&db.state, &robert, &b).await, "awaiting_release");

    // The key may not create transfers: the payment fails, and later
    // releases say how to fix the key.
    fake.next(Next::Forbid);
    let out = release(&db, &b).await.unwrap();
    assert_eq!(out["payments"][0]["status"], "failed");
    assert!(
        out["payments"][0]["failure"]
            .as_str()
            .unwrap()
            .contains("Transfers Write")
    );
    assert_eq!(
        bank_get(&db).await["connection"]["airwallex"]["can"]["transfers"],
        "refused"
    );
    let err = commands_preview_release(&db, &b).await.unwrap_err();
    assert!(matches!(err, CommandError::Conflict(_)), "{err:?}");
    assert!(err.to_string().contains("Transfers Write"), "{err}");

    // A new key starts unknown again and pays.
    confirm(
        &db.state,
        &robert,
        "bank.replace_token",
        json!({ "client_id": CLIENT_ID, "api_key": NEW_KEY }),
    )
    .await
    .unwrap();
    let out = release(&db, &b).await.unwrap();
    assert_eq!(out["payments"][0]["status"], "pending");
    clean(&events(&db).await);
    db.drop().await;
}

#[tokio::test]
async fn approval_overdue_and_unknown_statuses() {
    let Some((db, fake)) = db().await else { return };
    connect(&db).await;
    let v = king_vendor(&db).await;
    let robert = person("robert");

    // In approval, then rejected: the bill waits for release again.
    fake.0.lock().unwrap().start = Some("IN_APPROVAL");
    let b = bill(&db, &v).await;
    let out = release(&db, &b).await.unwrap();
    let payment = out["payments"][0].clone();
    assert_eq!(payment["status"], "awaiting_bank_approval");
    assert_eq!(
        bank_get(&db).await["connection"]["airwallex"]["approval"],
        "on"
    );
    fake.set_status("APPROVAL_REJECTED");
    assert_eq!(refresh(&db, &payment).await["status"], "rejected");
    assert_eq!(status(&db.state, &robert, &b).await, "awaiting_release");

    // Overdue: still pending, and a person is told the wallet can't fund it.
    fake.0.lock().unwrap().start = None;
    let out = release(&db, &b).await.unwrap();
    let payment = out["payments"][0].clone();
    fake.set_status("OVERDUE");
    assert_eq!(refresh(&db, &payment).await["status"], "pending");
    let notices = inbox(&db).await["bank_notices"].clone();
    assert_eq!(notices[0]["kind"], "airwallex_unfunded", "{notices:#}");
    assert!(
        notices[0]["message"]
            .as_str()
            .unwrap()
            .contains("can't fund")
    );

    // Unknown: nothing changes, and the connection shows it.
    fake.set_status("SOMETHING_NEW");
    let p = refresh(&db, &payment).await;
    assert_eq!(p["status"], "pending");
    assert_eq!(
        bank_get(&db).await["connection"]["airwallex"]["unknown_status"],
        "SOMETHING_NEW"
    );

    // Funded and sent: the notice goes away.
    fake.set_status("SENT");
    refresh(&db, &payment).await;
    assert!(
        inbox(&db).await["bank_notices"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    db.drop().await;
}

#[tokio::test]
async fn fednow_is_capped_and_paid_to_a_fednow_beneficiary() {
    let Some((db, fake)) = db().await else { return };
    connect(&db).await;
    let robert = person("robert");
    let v = vendor(&db.state, &robert, "Fast Pay LLC").await;
    set_workflow(
        &db.state,
        &robert,
        Some(&v),
        json!([{ "id": "pay", "type": "pay", "release": "manual" }]),
    )
    .await;
    let p = propose(&db, &v, "ben-fast", "fednow").await.unwrap();
    accept(&db, &p).await.unwrap();

    let big = common::bill(&db.state, &agent("claude-ap"), &v, "BIG-1", 50_000_001).await;
    let err = release(&db, &big).await.unwrap_err();
    assert!(err.to_string().contains("FedNow sends at most"), "{err}");

    let b = common::bill(&db.state, &agent("claude-ap"), &v, "SMALL-1", 12_345).await;
    let out = release(&db, &b).await.unwrap();
    assert_eq!(out["payments"][0]["status"], "pending");
    assert_eq!(out["payments"][0]["method"], "fednow");
    assert_eq!(fake.transfers()[0]["beneficiary_id"], "ben-fast");
    db.drop().await;
}

#[tokio::test]
async fn an_automatic_pay_step_pays_through_airwallex() {
    let Some((db, fake)) = db().await else { return };
    connect(&db).await;
    let v = king_vendor(&db).await;
    set_workflow(
        &db.state,
        &person("robert"),
        Some(&v),
        json!([{ "id": "pay", "type": "pay", "release": "auto" }]),
    )
    .await;
    let b = bill(&db, &v).await;
    assert_eq!(
        status(&db.state, &person("robert"), &b).await,
        "ready_to_pay"
    );
    assert_eq!(payment_worker::auto_pay(&db.state).await.unwrap(), 1);
    let got = get_bill(&db, &b).await;
    assert_eq!(got["bill"]["released_by"], "workflow");
    assert_eq!(got["payments"][0]["status"], "pending");
    assert_eq!(fake.creates(), 1);
    assert_eq!(payment_worker::auto_pay(&db.state).await.unwrap(), 0);
    assert_eq!(fake.creates(), 1);
    db.drop().await;
}
