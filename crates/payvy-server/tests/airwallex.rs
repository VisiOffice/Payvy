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
    transfer_gets: usize,
    creates: Vec<Value>,
    validates: usize,
    next: Option<Next>,
    /// The status a new transfer starts in.
    start: Option<&'static str>,
    /// Airwallex has forgotten request_ids (it remembers them 7 days).
    forgotten: bool,
    /// Beneficiary forms asked for.
    schemas: usize,
    /// Beneficiary validations, and creations as sent.
    ben_validates: usize,
    ben_creates: Vec<Value>,
    /// What the next beneficiary creation does instead of answering.
    ben_next: Option<Next>,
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
    fn transfer_gets(&self) -> usize {
        self.0.lock().unwrap().transfer_gets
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
    f.0.lock().unwrap().transfer_gets += 1;
    match f.0.lock().unwrap().transfers.iter().find(|t| t["id"] == id) {
        Some(t) => (StatusCode::OK, Json(t.clone())),
        None => (
            StatusCode::NOT_FOUND,
            Json(json!({ "code": "not_found", "message": "no such transfer" })),
        ),
    }
}

/// A form field as Airwallex's form schema gives it.
fn field(path: &str, label: &str, required: bool, pattern: &str) -> Value {
    json!({ "enabled": true, "path": path, "required": required,
            "rule": { "type": "string", "pattern": pattern },
            "field": { "key": path.rsplit('.').next().unwrap(), "label": label, "type": "INPUT",
                       "default": "", "example": "", "description": label } })
}

/// Airwallex's form for a US USD beneficiary by `clearing`: the scenario's
/// own fields, then what a person types.
fn form_for(clearing: &str) -> Value {
    let mut fields = vec![
        json!({ "enabled": true, "path": "beneficiary.entity_type", "required": true,
                "rule": { "pattern": "COMPANY|PERSONAL" },
                "field": { "key": "entity_type", "label": "Recipient account type", "type": "RADIO",
                           "options": [{ "label": "Business", "value": "COMPANY" }, { "label": "Personal", "value": "PERSONAL" }] } }),
        field(
            "beneficiary.bank_details.bank_country_code",
            "Bank country",
            true,
            "US",
        ),
        field(
            "beneficiary.bank_details.account_currency",
            "Account currency",
            true,
            "USD",
        ),
        field("transfer_method", "Transfer methods", true, "LOCAL|SWIFT"),
        field(
            "beneficiary.bank_details.local_clearing_system",
            "Transfer methods",
            false,
            "ACH|FEDWIRE|PAPER_CHECK|FEDNOW",
        ),
        json!({ "enabled": false, "path": "beneficiary.type", "required": true,
                "field": { "key": "type", "label": "Beneficiary type", "type": "RADIO", "default": "BANK_ACCOUNT" } }),
        field(
            "beneficiary.bank_details.account_name",
            "Account name",
            true,
            "^[\\s\\S]{2,200}$",
        ),
        field(
            "beneficiary.address.street_address",
            "Address",
            true,
            "(^(?!\\d+$))^[\\s\\S]{5,200}$",
        ),
        field("beneficiary.address.city", "City", true, "^[\\s\\S]{1,50}$"),
        json!({ "enabled": true, "path": "beneficiary.address.state", "required": true,
                "rule": { "pattern": "US-AZ|US-WA" },
                "field": { "key": "state", "label": "State", "type": "SELECT",
                           "options": [{ "label": "Arizona", "value": "US-AZ" }, { "label": "Washington", "value": "US-WA" }] } }),
        field(
            "beneficiary.address.postcode",
            "ZIP code",
            true,
            "^[0-9]{5}(?:-[0-9]{4})?$",
        ),
        field("nickname", "Nickname", false, ""),
    ];
    if clearing != "PAPER_CHECK" {
        fields.push(json!({ "enabled": false, "path": "beneficiary.bank_details.account_routing_type1",
            "required": true, "rule": { "pattern": "^aba$" },
            "field": { "key": "account_routing_type1", "label": "Routing code type", "type": "INPUT", "default": "aba" } }));
        fields.push(field(
            "beneficiary.bank_details.account_routing_value1",
            "Routing code value",
            true,
            "^[0-9]{9}$",
        ));
        fields.push(field(
            "beneficiary.bank_details.account_number",
            "Account number",
            true,
            "^[0-9]{1,17}$",
        ));
    }
    json!({ "condition": { "local_clearing_system": clearing }, "fields": fields })
}

async fn beneficiary_form(State(f): State<Fake>, h: HeaderMap, Json(body): Json<Value>) -> Reply {
    if let Some(r) = f.authed(&h, "/beneficiaries/write") {
        return r;
    }
    f.0.lock().unwrap().schemas += 1;
    let clearing = body["local_clearing_system"].as_str().unwrap_or("ACH");
    assert_eq!(body["bank_country_code"], "US");
    assert_eq!(body["account_currency"], "USD");
    (StatusCode::OK, Json(form_for(clearing)))
}

fn digits(v: &Value, min: usize, max: usize) -> bool {
    v.as_str()
        .is_some_and(|s| (min..=max).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit()))
}

/// Every field error at once, as Airwallex's validation answers.
fn ben_errors(body: &Value) -> Vec<Value> {
    let b = &body["beneficiary"];
    let d = &b["bank_details"];
    let mut errors = Vec::new();
    for (path, ok) in [
        ("beneficiary.entity_type", b["entity_type"].is_string()),
        (
            "beneficiary.bank_details.bank_country_code",
            d["bank_country_code"] == "US",
        ),
        (
            "beneficiary.bank_details.account_currency",
            d["account_currency"] == "USD",
        ),
        (
            "beneficiary.bank_details.account_name",
            d["account_name"].is_string(),
        ),
        (
            "beneficiary.address.postcode",
            digits(&b["address"]["postcode"], 5, 5),
        ),
    ] {
        if !ok {
            errors.push(json!({ "source": path, "code": "030" }));
        }
    }
    if b["address"]["street_address"]
        .as_str()
        .is_none_or(|s| s.len() < 5)
    {
        errors.push(
            json!({ "source": "beneficiary.address.street_address", "code": "018",
                            "params": { "length_min": 5, "length_max": 200 } }),
        );
    }
    if d["local_clearing_system"] != "PAPER_CHECK" {
        if !digits(&d["account_routing_value1"], 9, 9) {
            errors.push(json!({ "source": "beneficiary.bank_details.account_routing_value1", "code": "030" }));
        }
        if !digits(&d["account_number"], 1, 17) {
            errors.push(
                json!({ "source": "beneficiary.bank_details.account_number", "code": "030" }),
            );
        }
    }
    errors
}

fn invalid(errors: Vec<Value>) -> Reply {
    (
        StatusCode::BAD_REQUEST,
        Json(
            json!({ "code": "validation_failed", "message": "This is not valid.",
                     "details": { "errors": errors } }),
        ),
    )
}

async fn validate_beneficiary(
    State(f): State<Fake>,
    h: HeaderMap,
    Json(body): Json<Value>,
) -> Reply {
    if let Some(r) = f.authed(&h, "/beneficiaries/write") {
        return r;
    }
    f.0.lock().unwrap().ben_validates += 1;
    let errors = ben_errors(&body);
    if !errors.is_empty() {
        return invalid(errors);
    }
    (StatusCode::OK, Json(json!({})))
}

async fn create_beneficiary(State(f): State<Fake>, h: HeaderMap, Json(body): Json<Value>) -> Reply {
    if let Some(r) = f.authed(&h, "/beneficiaries/write") {
        return r;
    }
    let mut s = f.0.lock().unwrap();
    s.ben_creates.push(body.clone());
    let next = s.ben_next.take();
    if matches!(next, Some(Next::Fail)) {
        return (
            StatusCode::BAD_GATEWAY,
            Json(json!({ "code": "unavailable", "message": "try later" })),
        );
    }
    let errors = ben_errors(&body);
    if !errors.is_empty() {
        return invalid(errors);
    }
    let id = format!("ben-new-{}", s.ben_creates.len());
    // Airwallex echoes the whole beneficiary, numbers included.
    let made = json!({ "id": id, "beneficiary": body["beneficiary"],
                       "nickname": body["nickname"], "transfer_methods": body["transfer_methods"],
                       "payer_entity_type": "COMPANY" });
    s.beneficiaries.insert(id, made.clone());
    if matches!(next, Some(Next::Lose)) {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "code": "internal_error", "message": "lost" })),
        );
    }
    (StatusCode::CREATED, Json(made))
}

async fn fake_airwallex() -> (Fake, String) {
    let fake = Fake::new();
    let app = axum::Router::new()
        .route("/authentication/login", post(login))
        .route("/balances/current", get(balances))
        .route("/financial_transactions", get(financial_transactions))
        .route("/beneficiaries", get(beneficiaries))
        .route("/beneficiaries/{id}", get(one_beneficiary))
        .route("/beneficiary_form_schemas/generate", post(beneficiary_form))
        .route("/beneficiaries/validate", post(validate_beneficiary))
        .route("/beneficiaries/create", post(create_beneficiary))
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

// ── Entering a vendor's bank details (#212) ─────────────────────────────────

const TYPED_ACCOUNT: &str = "000987654321";
const TYPED_ROUTING: &str = "121000248";

/// What a person types for a US ACH beneficiary, by the form's paths.
fn typed_fields() -> Value {
    json!({
        "beneficiary.bank_details.account_name": "Acme Supply LLC",
        "beneficiary.bank_details.account_routing_value1": TYPED_ROUTING,
        "beneficiary.bank_details.account_number": TYPED_ACCOUNT,
        "beneficiary.address.street_address": "1 Main Street",
        "beneficiary.address.city": "Mesa",
        "beneficiary.address.state": "US-AZ",
        "beneficiary.address.postcode": "85201",
    })
}

fn typed(v: &str, method: &str, fields: Value) -> Value {
    json!({ "vendor_id": v, "method": method, "entity_type": "company", "fields": fields })
}

/// Neither typed number appears.
fn clean_typed(text: &str) {
    for secret in [TYPED_ACCOUNT, TYPED_ROUTING] {
        assert!(!text.contains(secret), "{secret} leaked: {text}");
    }
    clean(text);
}

async fn preview_typed(db: &TestDb, input: Value) -> Result<Value, CommandError> {
    payvy_server::commands::run(
        &db.state,
        &person("robert"),
        "vendor.create_recipient",
        input,
        payvy_server::commands::Mode::Preview,
    )
    .await
}

async fn recipient_form(db: &TestDb, method: &str) -> Result<Value, CommandError> {
    commit(
        &db.state,
        &person("robert"),
        "bank.recipient_form",
        json!({ "method": method }),
    )
    .await
    .map(|r| r["result"].clone())
}

fn write_ability(got: &Value) -> Value {
    got["connection"]["airwallex"]["can"]["beneficiaries_write"].clone()
}

#[tokio::test]
async fn typed_details_become_a_beneficiary_proposed_by_its_fingerprint() {
    let Some((db, fake)) = db().await else { return };
    connect(&db).await;
    let robert = person("robert");
    let v = vendor(&db.state, &robert, "Acme Supply").await;
    assert_eq!(write_ability(&bank_get(&db).await), "unknown");

    // The form is Airwallex's: what a person types, never what Payvy sets.
    let form = recipient_form(&db, "ach").await.unwrap();
    let fields = form["fields"].as_array().unwrap();
    let paths: Vec<&str> = fields.iter().map(|f| f["path"].as_str().unwrap()).collect();
    for path in [
        "beneficiary.bank_details.account_number",
        "beneficiary.bank_details.account_routing_value1",
        "beneficiary.address.postcode",
    ] {
        assert!(paths.contains(&path), "{path} missing: {paths:?}");
    }
    for fixed in [
        "beneficiary.entity_type",
        "beneficiary.bank_details.local_clearing_system",
        "beneficiary.bank_details.account_routing_type1",
        "transfer_method",
        "beneficiary.type",
    ] {
        assert!(!paths.contains(&fixed), "{fixed} shown: {paths:?}");
    }
    let account = fields
        .iter()
        .find(|f| f["path"] == "beneficiary.bank_details.account_number")
        .unwrap();
    assert_eq!(account["label"], "Account number");
    assert_eq!(account["pattern"], "^[0-9]{1,17}$");
    assert_eq!(account["required"], true);
    let state = fields
        .iter()
        .find(|f| f["path"] == "beneficiary.address.state")
        .unwrap();
    assert_eq!(state["input"], "select");
    assert_eq!(state["options"][0]["value"], "US-AZ");
    recipient_form(&db, "ach").await.unwrap();
    assert_eq!(fake.0.lock().unwrap().schemas, 1, "the form is kept");
    // Airwallex sends FedNow, not RTP.
    let err = recipient_form(&db, "real_time_payment").await.unwrap_err();
    assert!(err.to_string().contains("FedNow, not RTP"), "{err}");

    // Only a person enters bank details.
    let err = confirm(
        &db.state,
        &agent("claude-ap"),
        "vendor.create_recipient",
        typed(&v, "ach", typed_fields()),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, CommandError::PersonOnly(_)), "{err:?}");
    // Mercury's fields aren't Airwallex's.
    let mut mercury_shaped = typed(&v, "ach", typed_fields());
    mercury_shaped["account_number"] = json!(TYPED_ACCOUNT);
    let err = preview_typed(&db, mercury_shaped).await.unwrap_err();
    assert!(matches!(err, CommandError::Invalid(_)), "{err:?}");
    clean_typed(&err.to_string());

    // Missing and unknown fields are named together, before Airwallex.
    let mut fields = typed_fields();
    fields
        .as_object_mut()
        .unwrap()
        .remove("beneficiary.bank_details.account_name");
    fields["beneficiary.bank_details.swift_code"] = json!("CHASUS33");
    fields["beneficiary.bank_details.local_clearing_system"] = json!("FEDWIRE");
    let err = preview_typed(&db, typed(&v, "ach", fields))
        .await
        .unwrap_err();
    let m = err.to_string();
    assert!(matches!(err, CommandError::Invalid(_)), "{err:?}");
    assert!(m.contains("Account name"), "{m}");
    assert!(m.contains("swift_code"), "{m}");
    assert!(m.contains("set by Payvy"), "{m}");
    assert_eq!(fake.0.lock().unwrap().ben_validates, 0);

    // Airwallex's validation: every field it refuses, at once, by label.
    let mut fields = typed_fields();
    fields["beneficiary.bank_details.account_routing_value1"] = json!("12100");
    fields["beneficiary.address.postcode"] = json!("8520");
    fields["beneficiary.address.street_address"] = json!("1 Mn");
    let err = preview_typed(&db, typed(&v, "ach", fields))
        .await
        .unwrap_err();
    let m = err.to_string();
    assert!(matches!(err, CommandError::Invalid(_)), "{err:?}");
    for label in ["Routing code value", "ZIP code", "Address"] {
        assert!(m.contains(label), "{label} not named: {m}");
    }
    assert!(m.contains("5 to 200 characters"), "{m}");
    assert!(m.contains("nothing was created"), "{m}");
    clean_typed(&m);
    assert!(fake.0.lock().unwrap().ben_creates.is_empty());

    // A clean preview validates and creates nothing.
    let preview = preview_typed(&db, typed(&v, "ach", typed_fields()))
        .await
        .unwrap();
    assert_eq!(preview["result"]["destination"], "USD ACH ••4321");
    assert_eq!(preview["result"]["validated"], true);
    assert_eq!(preview["result"]["recipient_name"], "Acme Supply LLC");
    clean_typed(&preview.to_string());
    assert!(fake.0.lock().unwrap().ben_creates.is_empty());

    // Confirmed: created once and proposed with its fingerprint.
    let out = confirm(
        &db.state,
        &robert,
        "vendor.create_recipient",
        typed(&v, "ach", typed_fields()),
    )
    .await
    .unwrap();
    let sent = fake.0.lock().unwrap().ben_creates.clone();
    assert_eq!(sent.len(), 1);
    let d = &sent[0]["beneficiary"]["bank_details"];
    assert_eq!(
        d["account_number"], TYPED_ACCOUNT,
        "passed straight through"
    );
    assert_eq!(d["account_routing_value1"], TYPED_ROUTING);
    assert_eq!(d["account_routing_type1"], "aba", "Airwallex's default");
    assert_eq!(d["local_clearing_system"], "ACH");
    assert_eq!(d["bank_country_code"], "US");
    assert_eq!(d["account_currency"], "USD");
    assert_eq!(sent[0]["beneficiary"]["entity_type"], "COMPANY");
    assert_eq!(sent[0]["transfer_methods"], json!(["LOCAL"]));
    assert_eq!(sent[0]["nickname"], "Acme Supply");
    let proposal = out["result"]["proposal"].clone();
    assert_eq!(proposal["status"], "proposed");
    assert_eq!(proposal["method"], "ach");
    assert_eq!(proposal["destination"], "USD ACH ••4321");
    assert_eq!(out["result"]["recipient_id"], "ben-new-1");
    let fingerprint = proposal["destination_fingerprint"].as_str().unwrap();
    assert_eq!(fingerprint.len(), 64);
    let listed = commit(&db.state, &robert, "bank.recipients", json!({}))
        .await
        .unwrap();
    let made = listed["result"]["recipients"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == "ben-new-1")
        .unwrap()
        .clone();
    assert_eq!(made["fingerprint"], fingerprint);
    assert_eq!(write_ability(&bank_get(&db).await), "allowed");
    let all = events(&db).await;
    assert!(all.contains("vendor.recipient_created"), "{all}");
    assert!(all.contains("vendor.payee_proposed"), "{all}");
    clean_typed(&out.to_string());
    clean_typed(&listed.to_string());
    clean_typed(&all);

    // An agent can't accept it; a person does, and it pays.
    let err = commit(
        &db.state,
        &agent("claude-ap"),
        "vendor.accept_payee",
        json!({ "proposal_id": proposal["id"] }),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, CommandError::PersonOnly(_)), "{err:?}");
    let accepted = commit(
        &db.state,
        &robert,
        "vendor.accept_payee",
        json!({ "proposal_id": proposal["id"] }),
    )
    .await
    .unwrap();
    clean_typed(&accepted.to_string());
    set_workflow(
        &db.state,
        &robert,
        Some(&v),
        json!([{ "id": "pay", "type": "pay", "release": "manual" }]),
    )
    .await;
    let b = bill(&db, &v).await;
    let paid = release(&db, &b).await.unwrap();
    assert_eq!(paid["payments"][0]["status"], "pending");
    assert_eq!(fake.transfers()[0]["beneficiary_id"], "ben-new-1");
    clean_typed(&events(&db).await);
    db.drop().await;
}

#[tokio::test]
async fn the_form_is_asked_for_by_rail_and_refreshed_after_a_month() {
    let Some((db, fake)) = db().await else { return };
    connect(&db).await;
    let robert = person("robert");
    let v = vendor(&db.state, &robert, "Acme Supply").await;
    let schemas = || fake.0.lock().unwrap().schemas;

    recipient_form(&db, "ach").await.unwrap();
    recipient_form(&db, "ach").await.unwrap();
    assert_eq!(schemas(), 1);
    // A check needs no account: Airwallex's form says so.
    let check = recipient_form(&db, "check").await.unwrap();
    assert_eq!(schemas(), 2);
    assert!(
        !check["fields"]
            .to_string()
            .contains("beneficiary.bank_details.account_number")
    );
    let mut fields = typed_fields();
    let f = fields.as_object_mut().unwrap();
    f.remove("beneficiary.bank_details.account_number");
    f.remove("beneficiary.bank_details.account_routing_value1");
    let out = confirm(
        &db.state,
        &robert,
        "vendor.create_recipient",
        typed(&v, "check", fields),
    )
    .await
    .unwrap();
    assert_eq!(out["result"]["proposal"]["method"], "check");
    assert_eq!(out["result"]["proposal"]["destination"], "USD PAPER_CHECK");
    assert_eq!(
        fake.0.lock().unwrap().ben_creates[0]["beneficiary"]["bank_details"]["local_clearing_system"],
        "PAPER_CHECK"
    );
    assert_eq!(schemas(), 2, "the commit used the kept form");

    // A month on, Airwallex is asked again.
    db.advance(31);
    recipient_form(&db, "ach").await.unwrap();
    assert_eq!(schemas(), 3);
    db.drop().await;
}

// ── Webhooks (#211) ─────────────────────────────────────────────────────────

const WEBHOOK_SECRET: &str = "fake-webhook-secret-do-not-log";

async fn set_webhook_secret(db: &TestDb) -> Value {
    commit(
        &db.state,
        &person("robert"),
        "bank.airwallex_webhook_secret",
        json!({ "secret": WEBHOOK_SECRET }),
    )
    .await
    .unwrap()
}

fn now_ms(db: &TestDb) -> i64 {
    db.clock.lock().unwrap().timestamp_millis()
}

fn transfer_event(id: &str, name: &str, transfer: &str, request: &str) -> String {
    json!({
        "id": id, "name": name, "account_id": "acct-fake",
        "data": { "id": transfer, "request_id": request, "status": "PAID" },
        "created_at": "2027-01-20T08:00:00+0000", "version": "2025-06-30"
    })
    .to_string()
}

async fn deliver(
    db: &TestDb,
    connection: &str,
    timestamp_ms: i64,
    signature: &str,
    body: &str,
) -> StatusCode {
    use tower::ServiceExt;
    let req = axum::http::Request::post(format!("/webhooks/airwallex/{connection}"))
        .header("content-type", "application/json")
        .header("x-timestamp", timestamp_ms.to_string())
        .header("x-signature", signature)
        .body(axum::body::Body::from(body.to_owned()))
        .unwrap();
    payvy_server::router(db.state.clone())
        .oneshot(req)
        .await
        .unwrap()
        .status()
}

async fn deliver_signed(db: &TestDb, connection: &str, body: &str) -> StatusCode {
    let ts = now_ms(db);
    let sig = payvy_server::airwallex_webhook::sign(WEBHOOK_SECRET, ts, body.as_bytes());
    deliver(db, connection, ts, &sig, body).await
}

/// Polls the bill until its payment reaches `want` (the webhook refresh
/// runs after the 200, like Mercury's).
async fn wait_payment(db: &TestDb, bill_id: &str, want: &str) {
    for _ in 0..50 {
        let got = get_bill(db, bill_id).await;
        if got["payments"][0]["status"] == want {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    let got = get_bill(db, bill_id).await;
    assert_eq!(got["payments"][0]["status"], want, "{got:#}");
}

#[tokio::test]
async fn webhook_secret_is_person_only_sealed_and_never_shown() {
    let Some((db, _fake)) = db().await else {
        return;
    };
    connect(&db).await;

    // An agent can't set it.
    let err = commit(
        &db.state,
        &agent("claude-ap"),
        "bank.airwallex_webhook_secret",
        json!({ "secret": WEBHOOK_SECRET }),
    )
    .await
    .unwrap_err();
    assert!(matches!(
        err,
        payvy_server::commands::CommandError::PersonOnly(_)
    ));

    let out = set_webhook_secret(&db).await;
    assert_eq!(out["result"]["webhook_status"]["configured"], true);
    assert!(!out.to_string().contains(WEBHOOK_SECRET));

    // The same secret again changes nothing, so it errors; an empty one too.
    let err = commit(
        &db.state,
        &person("robert"),
        "bank.airwallex_webhook_secret",
        json!({ "secret": WEBHOOK_SECRET }),
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("already set"), "{err}");
    assert!(
        commit(
            &db.state,
            &person("robert"),
            "bank.airwallex_webhook_secret",
            json!({ "secret": "  " }),
        )
        .await
        .is_err()
    );

    let got = bank_get(&db).await;
    assert_eq!(
        got["connection"]["airwallex"]["webhook_status"]["configured"],
        true
    );
    assert!(got["connection"]["airwallex"]["webhook_status"]["last_event_at"].is_null());
    clean(&got.to_string());
    assert!(!got.to_string().contains(WEBHOOK_SECRET));
    assert!(!events(&db).await.contains(WEBHOOK_SECRET));
    db.drop().await;
}

#[tokio::test]
async fn an_unclear_create_is_never_retried() {
    let Some((db, fake)) = db().await else { return };
    connect(&db).await;
    let robert = person("robert");
    let v = vendor(&db.state, &robert, "Acme Supply").await;

    // Made, but the answer was lost.
    fake.0.lock().unwrap().ben_next = Some(Next::Lose);
    let err = confirm(
        &db.state,
        &robert,
        "vendor.create_recipient",
        typed(&v, "ach", typed_fields()),
    )
    .await
    .unwrap_err();
    let m = err.to_string();
    assert!(matches!(err, CommandError::Bank(_)), "{err:?}");
    assert!(m.contains("look for it in Airwallex"), "{m}");
    assert!(m.contains("vendor.propose_payee"), "{m}");
    clean_typed(&m);
    assert_eq!(fake.0.lock().unwrap().ben_creates.len(), 1, "sent once");
    let detail = commit(&db.state, &robert, "vendor.get", json!({ "vendor_id": v }))
        .await
        .unwrap();
    assert!(detail["result"]["payees"].as_array().unwrap().is_empty());
    clean_typed(&events(&db).await);

    // It's there: proposed from Airwallex, as the error says.
    let p = propose(&db, &v, "ben-new-1", "ach").await.unwrap();
    assert_eq!(p["result"]["proposal"]["destination"], "USD ACH ••4321");

    // A failure that made nothing is also never sent again by Payvy.
    fake.0.lock().unwrap().ben_next = Some(Next::Fail);
    let err = confirm(
        &db.state,
        &robert,
        "vendor.create_recipient",
        typed(&v, "ach", typed_fields()),
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("vendor.propose_payee"), "{err}");
    assert_eq!(fake.0.lock().unwrap().ben_creates.len(), 2);
    db.drop().await;
}

#[tokio::test]
async fn a_signed_webhook_refreshes_once_and_bad_ones_change_nothing() {
    let Some((db, fake)) = db().await else { return };
    let conn = connect(&db).await;
    let connection = conn["connection"]["id"].as_str().unwrap().to_owned();
    set_webhook_secret(&db).await;
    let v = king_vendor(&db).await;
    let b = bill(&db, &v).await;
    let out = release(&db, &b).await.unwrap();
    let payment = out["payments"][0].clone();
    assert_eq!(payment["status"], "pending");
    let request = payment["idempotency_key"].as_str().unwrap().to_owned();
    let body = transfer_event("evt-1", "payout.transfer.paid", "tr-1", &request);
    fake.set_status("PAID");

    // A bad signature: refused, nothing is asked of Airwallex, nothing moves.
    let ts = now_ms(&db);
    let bad = payvy_server::airwallex_webhook::sign("the-wrong-secret", ts, body.as_bytes());
    assert_eq!(
        deliver(&db, &connection, ts, &bad, &body).await,
        StatusCode::BAD_REQUEST
    );
    // An old timestamp, correctly signed: also refused.
    let old = now_ms(&db) - 10 * 60 * 1000;
    let stale = payvy_server::airwallex_webhook::sign(WEBHOOK_SECRET, old, body.as_bytes());
    assert_eq!(
        deliver(&db, &connection, old, &stale, &body).await,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(fake.transfer_gets(), 0);
    assert_eq!(get_bill(&db, &b).await["payments"][0]["status"], "pending");
    assert!(
        bank_get(&db).await["connection"]["airwallex"]["webhook_status"]["last_event_at"].is_null()
    );

    // The good delivery moves the payment by asking Airwallex, not from
    // the body (the body already said PAID before these refusals).
    assert_eq!(
        deliver_signed(&db, &connection, &body).await,
        StatusCode::OK
    );
    wait_payment(&db, &b, "sent").await;
    assert_eq!(get_bill(&db, &b).await["bill"]["state"], "paid");
    let got = bank_get(&db).await;
    assert!(got["connection"]["airwallex"]["webhook_status"]["last_event_at"].is_string());
    assert!(!got.to_string().contains(WEBHOOK_SECRET));
    assert!(!events(&db).await.contains(WEBHOOK_SECRET));

    // The same event again is accepted but processed once.
    let gets = fake.transfer_gets();
    assert!(gets >= 1);
    assert_eq!(
        deliver_signed(&db, &connection, &body).await,
        StatusCode::OK
    );
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert_eq!(fake.transfer_gets(), gets);

    // An out-of-order, earlier event for the same transfer can't regress it.
    let earlier = transfer_event("evt-2", "payout.transfer.scheduled", "tr-1", &request);
    assert_eq!(
        deliver_signed(&db, &connection, &earlier).await,
        StatusCode::OK
    );
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert_eq!(get_bill(&db, &b).await["payments"][0]["status"], "sent");
    assert_eq!(get_bill(&db, &b).await["bill"]["state"], "paid");

    // A transfer Payvy doesn't know is accepted and ignored.
    let unknown = transfer_event("evt-3", "payout.transfer.paid", "tr-nope", "payvy-nope-1");
    let gets = fake.transfer_gets();
    assert_eq!(
        deliver_signed(&db, &connection, &unknown).await,
        StatusCode::OK
    );
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert_eq!(fake.transfer_gets(), gets);
    db.drop().await;
}

#[tokio::test]
async fn a_key_without_beneficiaries_write_is_refused_clearly() {
    let Some((db, fake)) = db().await else { return };
    connect(&db).await;
    let robert = person("robert");
    let v = vendor(&db.state, &robert, "Acme Supply").await;

    // The form needs Beneficiaries Write: refused, and recorded.
    fake.forbid("/beneficiaries/write");
    let err = recipient_form(&db, "ach").await.unwrap_err();
    assert!(matches!(err, CommandError::Conflict(_)), "{err:?}");
    assert!(err.to_string().contains("Beneficiaries Write"), "{err}");
    assert_eq!(write_ability(&bank_get(&db).await), "refused");

    // Known refused: nothing is sent until the key is replaced.
    fake.allow("/beneficiaries/write");
    let err = preview_typed(&db, typed(&v, "ach", typed_fields()))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("Beneficiaries Write"), "{err}");
    assert_eq!(fake.0.lock().unwrap().schemas, 0);
    assert_eq!(fake.0.lock().unwrap().ben_validates, 0);
    confirm(
        &db.state,
        &robert,
        "bank.replace_token",
        json!({ "client_id": CLIENT_ID, "api_key": NEW_KEY }),
    )
    .await
    .unwrap();
    assert_eq!(write_ability(&bank_get(&db).await), "unknown");

    // Refused at the create itself: the command fails, the refusal stands.
    let preview = preview_typed(&db, typed(&v, "ach", typed_fields()))
        .await
        .unwrap();
    let token = preview["confirm_token"].as_str().unwrap().to_owned();
    fake.forbid("/beneficiaries/write");
    let err = payvy_server::commands::run(
        &db.state,
        &robert,
        "vendor.create_recipient",
        typed(&v, "ach", typed_fields()),
        payvy_server::commands::Mode::Commit {
            confirm_token: Some(token),
        },
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("Beneficiaries Write"), "{err}");
    clean_typed(&err.to_string());
    assert_eq!(write_ability(&bank_get(&db).await), "refused");
    db.drop().await;
}

#[tokio::test]
async fn a_webhook_for_an_unknown_connection_is_refused() {
    let Some((db, _fake)) = db().await else {
        return;
    };
    connect(&db).await;
    set_webhook_secret(&db).await;
    let body = transfer_event("evt-9", "payout.transfer.paid", "tr-1", "payvy-x-1");
    let unknown = uuid::Uuid::new_v4().to_string();
    assert_eq!(
        deliver_signed(&db, &unknown, &body).await,
        StatusCode::BAD_REQUEST
    );
    db.drop().await;
}
