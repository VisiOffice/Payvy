//! Paying through the customer's bank, against a real database and a fake
//! Mercury that keeps idempotency keys, approval requests and transaction
//! statuses the way the real API does. No real bank is called.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use payvy_server::commands::CommandError;
use payvy_server::secrets::Sealer;
use payvy_server::{Bank, payment_worker};
use serde_json::{Value, json};

mod common;
use common::{TestDb, agent, commit, confirm, person, set_workflow, status, vendor};

const TOKEN: &str = "secret-token:mercury_sandbox_good";
const CHECKING: &str = "acc-checking";
const KING: &str = "rcp-king";
const WEBHOOK_SECRET: &str = "whsec-test-secret";

#[derive(Default)]
struct Bank0 {
    /// idempotency key -> transaction or request id
    keys: HashMap<String, String>,
    transactions: HashMap<String, Value>,
    requests: HashMap<String, Value>,
    /// The next payment gets this answer instead: (status, message, still create it).
    next: Option<(u16, &'static str, bool)>,
    posts: Vec<Value>,
    invites: HashMap<String, Value>,
    invite_posts: Vec<Value>,
    invite_failure: Option<u16>,
    invite_gets: usize,
    /// Registered webhook endpoints, by id: (url, event types).
    webhooks: HashMap<String, (String, Value)>,
    webhook_deletes: Vec<String>,
    refuse_webhooks: bool,
    recipient_posts: Vec<Value>,
    /// The next recipient creation gets this status and echoes the body back.
    recipient_failure: Option<u16>,
    /// Reading a payment request back answers with this status.
    request_lookup_failure: Option<u16>,
    /// The transaction list ignores its `requestId` filter, as a bank may.
    ignore_request_filter: bool,
}

#[derive(Clone, Default)]
struct Fake(Arc<Mutex<Bank0>>);

type Reply = (StatusCode, Json<Value>);

fn authed(h: &HeaderMap) -> bool {
    h.get("authorization").and_then(|v| v.to_str().ok()) == Some(&format!("Bearer {TOKEN}"))
}

fn unauthorized() -> Reply {
    (
        StatusCode::UNAUTHORIZED,
        Json(json!({ "errors": { "message": "invalid token" } })),
    )
}

async fn accounts(h: HeaderMap) -> Reply {
    if !authed(&h) {
        return unauthorized();
    }
    (
        StatusCode::OK,
        Json(json!({ "accounts": [
            { "id": CHECKING, "name": "Ops Checking ••1234", "status": "active", "type": "mercury", "kind": "checking", "availableBalance": 52000.5, "canSendRealTimePayments": true },
            { "id": "acc-savings", "name": "Savings", "status": "active", "type": "mercury", "kind": "savings", "availableBalance": 1.0, "canSendRealTimePayments": false },
            { "id": "acc-old", "name": "Old", "status": "archived", "type": "mercury", "kind": "checking", "availableBalance": 0, "canSendRealTimePayments": false }
        ] })),
    )
}

fn king() -> Value {
    json!({ "id": KING, "name": "King Environmental", "status": "active", "emails": ["ar@kingenv.com"],
            "electronicRoutingInfo": { "accountNumber": "000123456789", "routingNumber": "121000248", "electronicAccountType": "businessChecking" },
            "checkInfo": { "address": { "address1": "PO Box 4410", "city": "Mesa", "region": "AZ", "postalCode": "85201", "country": "US" } } })
}

async fn invite_recipient(State(f): State<Fake>, h: HeaderMap, Json(body): Json<Value>) -> Reply {
    if !authed(&h) {
        return unauthorized();
    }
    let mut b = f.0.lock().unwrap();
    b.invite_posts.push(body.clone());
    let id = format!("invite-{}", b.invite_posts.len());
    let invite = json!({"id": id, "status": "created", "contactEmail": body["contactEmail"],
        "paymentMethods": body["paymentMethods"], "recipientId": null,
        "onboardingUrl": "https://mercury.com/secret-capability", "accountNumber": "000123456789"});
    if let Some(status) = b.invite_failure.take() {
        if status >= 500 {
            b.invites.insert(id, invite);
        }
        return (
            StatusCode::from_u16(status).unwrap(),
            Json(json!({"message": "secret-capability 000123456789"})),
        );
    }
    b.invites.insert(id, invite.clone());
    (StatusCode::CREATED, Json(invite))
}

async fn get_invite(State(f): State<Fake>, h: HeaderMap, Path(id): Path<String>) -> Reply {
    if !authed(&h) {
        return unauthorized();
    }
    let mut b = f.0.lock().unwrap();
    b.invite_gets += 1;
    match b.invites.get(&id) {
        Some(i) => (StatusCode::OK, Json(i.clone())),
        None => (
            StatusCode::NOT_FOUND,
            Json(json!({"message": "secret-capability"})),
        ),
    }
}

async fn recipients(h: HeaderMap) -> Reply {
    if !authed(&h) {
        return unauthorized();
    }
    (
        StatusCode::OK,
        Json(json!({ "recipients": [king()], "page": {} })),
    )
}

async fn recipient(h: HeaderMap, Path(id): Path<String>) -> Reply {
    if !authed(&h) {
        return unauthorized();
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

impl Fake {
    fn pay(&self, account: &str, body: Value, request: bool) -> Reply {
        let mut b = self.0.lock().unwrap();
        b.posts.push(body.clone());
        let key = body["idempotencyKey"].as_str().unwrap().to_owned();
        if let Some(id) = b.keys.get(&key) {
            let existing = b
                .transactions
                .get(id)
                .or(b.requests.get(id))
                .unwrap()
                .clone();
            return (StatusCode::CONFLICT, Json(existing));
        }
        let next = b.next.take();
        if let Some((status, message, false)) = next {
            return (
                StatusCode::from_u16(status).unwrap(),
                Json(json!({ "errors": { "message": message } })),
            );
        }
        let id = format!(
            "{}-{}",
            if request { "req" } else { "txn" },
            b.keys.len() + 1
        );
        let made = if request {
            json!({ "requestId": id, "accountId": account, "recipientId": body["recipientId"],
                    "paymentMethod": body["paymentMethod"], "amount": body["amount"],
                    "status": "pendingApproval", "reviews": [], "requestedByUserId": "u1", "createdAt": "2027-01-15T00:00:00Z" })
        } else {
            json!({ "id": id, "status": "pending", "amount": body["amount"], "counterpartyId": body["recipientId"],
                    "counterpartyName": "King Environmental", "dashboardLink": format!("https://app.mercury.com/transactions/{id}"),
                    "createdAt": "2027-01-15T00:00:00Z", "estimatedDeliveryDate": "2027-01-17T00:00:00Z" })
        };
        b.keys.insert(key, id.clone());
        if request {
            b.requests.insert(id, made.clone());
        } else {
            b.transactions.insert(id, made.clone());
        }
        match next {
            // Made it, but the answer was lost.
            Some((status, message, true)) => (
                StatusCode::from_u16(status).unwrap(),
                Json(json!({ "errors": { "message": message } })),
            ),
            _ => (StatusCode::OK, Json(made)),
        }
    }

    fn set_transaction(&self, id: &str, status: &str) {
        let mut b = self.0.lock().unwrap();
        b.transactions.get_mut(id).unwrap()["status"] = json!(status);
        if status == "failed" {
            b.transactions.get_mut(id).unwrap()["reasonForFailure"] = json!("account closed");
        }
    }

    /// A Mercury admin approves the request; Mercury makes the transaction.
    fn approve(&self, request_id: &str) -> String {
        let mut b = self.0.lock().unwrap();
        let r = b.requests.get_mut(request_id).unwrap();
        r["status"] = json!("approved");
        let amount = r["amount"].clone();
        let id = format!("txn-for-{request_id}");
        b.transactions.insert(
            id.clone(),
            json!({ "id": id, "status": "pending", "amount": amount, "requestId": request_id,
                    "counterpartyId": KING, "counterpartyName": "King Environmental",
                    "createdAt": "2027-01-15T00:00:00Z", "estimatedDeliveryDate": "2027-01-17T00:00:00Z" }),
        );
        id
    }

    fn posts(&self) -> Vec<Value> {
        self.0.lock().unwrap().posts.clone()
    }

    fn fail_next(&self, status: u16, message: &'static str, still_create: bool) {
        self.0.lock().unwrap().next = Some((status, message, still_create));
    }
}

async fn send(
    State(f): State<Fake>,
    h: HeaderMap,
    Path(account): Path<String>,
    Json(body): Json<Value>,
) -> Reply {
    if !authed(&h) {
        return unauthorized();
    }
    f.pay(&account, body, false)
}

async fn request(
    State(f): State<Fake>,
    h: HeaderMap,
    Path(account): Path<String>,
    Json(body): Json<Value>,
) -> Reply {
    if !authed(&h) {
        return unauthorized();
    }
    f.pay(&account, body, true)
}

async fn transaction(State(f): State<Fake>, Path((_, id)): Path<(String, String)>) -> Reply {
    match f.0.lock().unwrap().transactions.get(&id) {
        Some(t) => (StatusCode::OK, Json(t.clone())),
        None => (StatusCode::NOT_FOUND, Json(json!({}))),
    }
}

async fn by_request(
    State(f): State<Fake>,
    Path(_): Path<String>,
    Query(q): Query<HashMap<String, String>>,
) -> Reply {
    let b = f.0.lock().unwrap();
    let wanted = q.get("requestId").map(String::as_str);
    let found: Vec<Value> = b
        .transactions
        .values()
        .filter(|t| {
            b.ignore_request_filter || wanted.is_none() || t["requestId"].as_str() == wanted
        })
        .cloned()
        .collect();
    (StatusCode::OK, Json(json!({ "transactions": found })))
}

async fn get_request(State(f): State<Fake>, Path(id): Path<String>) -> Reply {
    if let Some(status) = f.0.lock().unwrap().request_lookup_failure {
        return (
            StatusCode::from_u16(status).unwrap(),
            Json(
                json!({ "errors": { "message": "You must have a token with access to this endpoint." } }),
            ),
        );
    }
    match f.0.lock().unwrap().requests.get(&id) {
        Some(r) => (StatusCode::OK, Json(r.clone())),
        None => (StatusCode::NOT_FOUND, Json(json!({}))),
    }
}

async fn create_webhook(State(f): State<Fake>, h: HeaderMap, Json(body): Json<Value>) -> Reply {
    if !authed(&h) {
        return unauthorized();
    }
    let mut b = f.0.lock().unwrap();
    if b.refuse_webhooks {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({"errors": {"message": "token can't manage webhooks"}})),
        );
    }
    let id = format!(
        "00000000-0000-0000-0000-00000000000{}",
        b.webhooks.len() + b.webhook_deletes.len() + 1
    );
    b.webhooks.insert(
        id.clone(),
        (
            body["url"].as_str().unwrap().to_owned(),
            body["eventTypes"].clone(),
        ),
    );
    (
        StatusCode::OK,
        Json(
            json!({"id": id, "url": body["url"], "status": "active", "eventTypes": body["eventTypes"],
        "filterPaths": null, "secret": WEBHOOK_SECRET, "createdAt": "2027-01-15T00:00:00Z", "updatedAt": "2027-01-15T00:00:00Z"}),
        ),
    )
}

async fn delete_webhook(State(f): State<Fake>, h: HeaderMap, Path(id): Path<String>) -> StatusCode {
    if !authed(&h) {
        return StatusCode::UNAUTHORIZED;
    }
    let mut b = f.0.lock().unwrap();
    b.webhook_deletes.push(id.clone());
    match b.webhooks.remove(&id) {
        Some(_) => StatusCode::NO_CONTENT,
        None => StatusCode::NOT_FOUND,
    }
}

async fn create_recipient(State(f): State<Fake>, h: HeaderMap, Json(body): Json<Value>) -> Reply {
    if !authed(&h) {
        return unauthorized();
    }
    let mut b = f.0.lock().unwrap();
    b.recipient_posts.push(body.clone());
    if let Some(status) = b.recipient_failure.take() {
        // Mercury may echo what it was sent.
        return (
            StatusCode::from_u16(status).unwrap(),
            Json(
                json!({"errors": {"message": format!("invalid routing number {}", body["electronicRoutingInfo"]["routingNumber"])}}),
            ),
        );
    }
    let mut made = body.clone();
    made["id"] = json!(format!("rcp-new-{}", b.recipient_posts.len()));
    made["status"] = json!("active");
    made["defaultPaymentMethod"] = json!("ach");
    (StatusCode::OK, Json(made))
}

async fn fake_mercury() -> (Fake, String) {
    let fake = Fake::default();
    let app = axum::Router::new()
        .route("/accounts", get(accounts))
        .route("/recipients", get(recipients).post(create_recipient))
        .route("/recipients/invites", post(invite_recipient))
        .route("/recipients/invites/{id}", get(get_invite))
        .route("/recipient/{id}", get(recipient))
        .route(
            "/account/{account}/transactions",
            post(send).get(by_request),
        )
        .route("/account/{account}/request-send-money", post(request))
        .route("/account/{account}/transaction/{id}", get(transaction))
        .route("/request-send-money/{id}", get(get_request))
        .route("/webhooks", post(create_webhook))
        .route("/webhooks/{id}", axum::routing::delete(delete_webhook))
        .with_state(fake.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (fake, format!("http://{addr}"))
}

async fn db() -> Option<(TestDb, Fake)> {
    let mut db = TestDb::new().await?;
    let (fake, base) = fake_mercury().await;
    db.state = db.state.clone().with_bank(Bank {
        ramp: None,
        sealer: Sealer::from_hex(&"5a".repeat(32)).unwrap(),
        mercury_production: base.clone(),
        mercury_sandbox: base.clone(),
        rho_production: base.clone(),
        rho_sandbox: base,
        airwallex: payvy_server::AirwallexConfig::default(),
        webhook_base: Some("https://payvy.test".into()),
        outbound_ips: vec!["203.0.113.7".parse().unwrap()],
    });
    Some((db, fake))
}

async fn connect(db: &TestDb, mode: &str) {
    commit(
        &db.state,
        &person("robert"),
        "bank.connect",
        json!({ "provider": "mercury", "token": TOKEN, "mode": mode, "account_id": CHECKING, "replace": true }),
    )
    .await
    .unwrap();
}

/// King Environmental, paid by ACH to the recipient in Mercury, with bills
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
    let p = commit(
        &db.state,
        &agent("claude-ap"),
        "vendor.propose_payee",
        json!({ "vendor_id": v, "recipient_id": KING, "method": "ach", "reason": "from Mercury" }),
    )
    .await
    .unwrap();
    let id = p["result"]["proposal"]["id"].as_str().unwrap().to_owned();
    commit(
        &db.state,
        &robert,
        "vendor.accept_payee",
        json!({ "proposal_id": id }),
    )
    .await
    .unwrap();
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

async fn release(db: &TestDb, id: &str) -> Value {
    confirm(
        &db.state,
        &person("robert"),
        "bill.release",
        json!({ "bill_id": id }),
    )
    .await
    .unwrap()["result"]
        .clone()
}

/// Lets the payment checker see every payment again, and runs it.
async fn check(db: &TestDb) -> usize {
    db.advance(1);
    payment_worker::tick(&db.state).await.unwrap()
}

#[tokio::test]
async fn connecting_needs_a_person_a_good_token_and_an_account() {
    let Some((db, _)) = db().await else { return };
    let robert = person("robert");

    let e = commit(
        &db.state,
        &agent("claude-ap"),
        "bank.connect",
        json!({ "provider": "mercury", "token": TOKEN }),
    )
    .await
    .unwrap_err();
    assert!(matches!(e, CommandError::PersonOnly(_)), "{e}");

    let e = commit(
        &db.state,
        &robert,
        "bank.connect",
        json!({ "provider": "mercury", "token": "secret-token:wrong" }),
    )
    .await
    .unwrap_err();
    assert!(e.to_string().contains("refused this token"), "{e}");

    // Two active accounts: it asks which, naming them.
    let e = commit(
        &db.state,
        &robert,
        "bank.connect",
        json!({ "provider": "mercury", "token": TOKEN }),
    )
    .await
    .unwrap_err();
    assert!(
        e.to_string().contains("Ops Checking") && !e.to_string().contains("Old"),
        "{e}"
    );

    connect(&db, "direct").await;
    let got = commit(&db.state, &agent("claude-ap"), "bank.get", json!({}))
        .await
        .unwrap();
    assert_eq!(
        got["result"]["connection"]["account_name"],
        "Ops Checking ••1234"
    );
    assert!(!got.to_string().contains("mercury_sandbox_good"));
    // The address to allow on a direct-mode token, as the server was told it.
    assert_eq!(got["result"]["outbound_ips"], json!(["203.0.113.7"]));

    // Recipients show the last four, never the account number.
    let r = commit(
        &db.state,
        &agent("claude-ap"),
        "bank.recipients",
        json!({ "search": "king" }),
    )
    .await
    .unwrap();
    let shown = r["result"].to_string();
    assert!(
        shown.contains("…6789") && !shown.contains("123456789"),
        "{shown}"
    );
    db.drop().await;
}

#[tokio::test]
async fn payees_are_proposed_by_anyone_and_accepted_by_a_person() {
    let Some((db, _)) = db().await else { return };
    connect(&db, "direct").await;
    let robert = person("robert");
    let ap = agent("claude-ap");
    let v = vendor(&db.state, &robert, "King Environmental").await;

    let e = commit(
        &db.state,
        &ap,
        "vendor.propose_payee",
        json!({ "vendor_id": v, "recipient_id": KING, "method": "domestic_wire" }),
    )
    .await
    .unwrap_err();
    assert!(e.to_string().contains("can be paid by ach, check"), "{e}");

    let p = commit(
        &db.state,
        &ap,
        "vendor.propose_payee",
        json!({ "vendor_id": v, "recipient_id": KING, "method": "ach" }),
    )
    .await
    .unwrap();
    let id = p["result"]["proposal"]["id"].as_str().unwrap().to_owned();
    assert_eq!(p["result"]["proposal"]["destination"], "…6789");
    let e = commit(
        &db.state,
        &ap,
        "vendor.accept_payee",
        json!({ "proposal_id": id }),
    )
    .await
    .unwrap_err();
    assert!(matches!(e, CommandError::PersonOnly(_)), "{e}");
    commit(
        &db.state,
        &robert,
        "vendor.accept_payee",
        json!({ "proposal_id": id }),
    )
    .await
    .unwrap();
    let got = commit(&db.state, &ap, "vendor.get", json!({ "vendor_id": v }))
        .await
        .unwrap();
    assert_eq!(got["result"]["payees"][0]["status"], "active");
    db.drop().await;
}

#[tokio::test]
async fn a_direct_release_pays_and_the_bank_says_when_it_went() {
    let Some((db, fake)) = db().await else { return };
    connect(&db, "direct").await;
    let v = king_vendor(&db).await;
    let b = bill(&db, &v).await;

    // The preview shows what will be sent and sends nothing.
    let preview = payvy_server::commands::run(
        &db.state,
        &person("robert"),
        "bill.release",
        json!({ "bill_id": b }),
        payvy_server::commands::Mode::Preview,
    )
    .await
    .unwrap();
    let plan = &preview["result"]["payment_plan"];
    assert_eq!(
        (
            plan["to"].as_str(),
            plan["destination"].as_str(),
            plan["amount_cents"].as_i64()
        ),
        (Some("King Environmental"), Some("…6789"), Some(45_900))
    );
    assert!(fake.posts().is_empty());

    let out = release(&db, &b).await;
    let listed = commit(
        &db.state,
        &person("robert"),
        "bill.list",
        json!({"statuses":["released"]}),
    )
    .await
    .unwrap();
    assert_eq!(listed["result"]["bills"][0]["payment_status"], "pending");
    assert_eq!(listed["result"]["bills"][0]["payment_bank"], "mercury");

    let payment = out["payments"][0].clone();
    assert_eq!(payment["status"], "pending");
    assert_eq!(payment["transaction_id"], "txn-1");
    let sent = fake.posts().remove(0);
    assert_eq!(sent["amount"], 459.0);
    assert_eq!(sent["paymentMethod"], "ach");
    assert_eq!(sent["externalMemo"], "Invoice 189727");
    assert!(sent["idempotencyKey"].as_str().unwrap().ends_with("-1"));

    // While the bank works on it, it can't also be marked paid by hand.
    let e = confirm(
        &db.state,
        &person("robert"),
        "bill.mark_paid",
        json!({ "bill_id": b, "paid_on": "2027-01-16", "method": "check" }),
    )
    .await
    .unwrap_err();
    assert!(matches!(e, CommandError::Conflict(_)), "{e}");

    assert_eq!(check(&db).await, 0);
    fake.set_transaction("txn-1", "sent");
    assert_eq!(check(&db).await, 1);
    let got = get_bill(&db, &b).await;
    assert_eq!(got["bill"]["state"], "paid");
    assert_eq!(got["bill"]["paid_reference"], "txn-1");

    // An ACH return reopens it, waiting for a person to release it again.
    fake.set_transaction("txn-1", "reversed");
    assert_eq!(check(&db).await, 1);
    assert_eq!(
        status(&db.state, &person("robert"), &b).await,
        "awaiting_release"
    );
    let history = get_bill(&db, &b).await["history"].to_string();
    assert!(history.contains("bill.payment_returned"), "{history}");
    db.drop().await;
}

/// Found in real use: a token that could create a payment request but not
/// read it back. The refused lookup was recorded as a failed payment and the
/// bill went back to Ready to pay while the money was on its way.
#[tokio::test]
async fn a_refused_status_lookup_never_fails_the_payment_or_reopens_the_bill() {
    let Some((db, fake)) = db().await else { return };
    connect(&db, "request").await;
    let v = king_vendor(&db).await;
    let b = bill(&db, &v).await;
    release(&db, &b).await;

    for status in [401, 403, 404] {
        fake.0.lock().unwrap().request_lookup_failure = Some(status);
        assert_eq!(check(&db).await, 0, "HTTP {status}");
        let got = get_bill(&db, &b).await;
        assert_eq!(got["payments"][0]["status"], "awaiting_bank_approval");
        assert_eq!(got["payments"][0]["request_id"], "req-1");
        assert_eq!(got["progress"]["status"], "released", "HTTP {status}");
    }

    // Approved in the bank: the transaction is found although the request
    // still can't be read, and the bank's answer marks the bill paid.
    let txn = fake.approve("req-1");
    assert_eq!(check(&db).await, 1);
    assert_eq!(
        get_bill(&db, &b).await["payments"][0]["transaction_id"],
        txn.as_str()
    );
    fake.set_transaction(&txn, "sent");
    assert_eq!(check(&db).await, 1);
    assert_eq!(get_bill(&db, &b).await["bill"]["state"], "paid");
    db.drop().await;
}

#[tokio::test]
async fn in_request_mode_the_payment_waits_for_approval_in_mercury() {
    let Some((db, fake)) = db().await else { return };
    connect(&db, "request").await;
    let v = king_vendor(&db).await;
    let b = bill(&db, &v).await;

    let out = release(&db, &b).await;
    let listed = commit(
        &db.state,
        &person("robert"),
        "bill.list",
        json!({"statuses":["released"]}),
    )
    .await
    .unwrap();
    assert_eq!(
        listed["result"]["bills"][0]["payment_status"],
        "awaiting_bank_approval"
    );
    assert_eq!(listed["result"]["bills"][0]["payment_bank"], "mercury");

    assert_eq!(out["payments"][0]["status"], "awaiting_bank_approval");
    assert_eq!(out["payments"][0]["request_id"], "req-1");
    assert_eq!(check(&db).await, 0);

    let txn = fake.approve("req-1");
    assert_eq!(check(&db).await, 1);
    let got = get_bill(&db, &b).await;
    assert_eq!(got["payments"][0]["status"], "pending");
    assert_eq!(got["payments"][0]["transaction_id"], txn.as_str());

    fake.set_transaction(&txn, "sent");
    assert_eq!(check(&db).await, 1);
    assert_eq!(get_bill(&db, &b).await["bill"]["state"], "paid");
    db.drop().await;
}

#[tokio::test]
async fn a_refused_payment_sends_the_bill_back_and_the_next_try_is_new() {
    let Some((db, fake)) = db().await else { return };
    connect(&db, "direct").await;
    let v = king_vendor(&db).await;
    let b = bill(&db, &v).await;

    fake.fail_next(400, "duplicate payment within 24 hours", false);
    let out = release(&db, &b).await;
    assert_eq!(out["payments"][0]["status"], "failed");
    assert!(
        out["payments"][0]["failure"]
            .as_str()
            .unwrap()
            .contains("duplicate"),
        "{out:#}"
    );
    assert_eq!(
        status(&db.state, &person("robert"), &b).await,
        "awaiting_release"
    );

    let out = release(&db, &b).await;
    assert_eq!(out["payments"][0]["status"], "pending");
    let keys: Vec<String> = fake
        .posts()
        .iter()
        .map(|p| p["idempotencyKey"].as_str().unwrap().to_owned())
        .collect();
    assert!(
        keys[0].ends_with("-1") && keys[1].ends_with("-2"),
        "{keys:?}"
    );
    db.drop().await;
}

#[tokio::test]
async fn a_lost_answer_is_resolved_with_the_same_key() {
    let Some((db, fake)) = db().await else { return };
    connect(&db, "direct").await;
    let v = king_vendor(&db).await;
    let b = bill(&db, &v).await;

    // Mercury made the payment, but the answer never arrived.
    fake.fail_next(502, "bad gateway", true);
    let out = release(&db, &b).await;
    let listed = commit(
        &db.state,
        &person("robert"),
        "bill.list",
        json!({"statuses":["released"]}),
    )
    .await
    .unwrap();
    assert_eq!(listed["result"]["bills"][0]["payment_status"], "submitting");
    assert_eq!(listed["result"]["bills"][0]["payment_bank"], "mercury");

    assert_eq!(out["payments"][0]["status"], "submitting");

    // Asking again with the same key finds it instead of paying twice.
    assert_eq!(check(&db).await, 1);
    let got = get_bill(&db, &b).await;
    assert_eq!(got["payments"][0]["status"], "pending");
    assert_eq!(got["payments"][0]["transaction_id"], "txn-1");
    let posts = fake.posts();
    assert_eq!(posts.len(), 2);
    assert_eq!(posts[0]["idempotencyKey"], posts[1]["idempotencyKey"]);
    assert_eq!(fake.0.lock().unwrap().transactions.len(), 1);
    db.drop().await;
}

#[tokio::test]
async fn without_a_payee_a_release_says_how_to_pay() {
    let Some((db, fake)) = db().await else { return };
    connect(&db, "direct").await;
    let robert = person("robert");
    let v = vendor(&db.state, &robert, "Desert Plumbing").await;
    set_workflow(
        &db.state,
        &robert,
        Some(&v),
        json!([{ "id": "pay", "type": "pay", "release": "manual" }]),
    )
    .await;
    let b = bill(&db, &v).await;
    let e = confirm(&db.state, &robert, "bill.release", json!({ "bill_id": b }))
        .await
        .unwrap_err();
    assert!(e.to_string().contains("vendor.propose_payee"), "{e}");

    let out = confirm(
        &db.state,
        &robert,
        "bill.release",
        json!({ "bill_id": b, "pay_elsewhere": true }),
    )
    .await
    .unwrap();
    assert_eq!(out["result"]["progress"]["status"], "released");
    assert!(
        out["result"]["next"]
            .as_str()
            .unwrap()
            .contains("bill.mark_paid")
    );
    assert!(fake.posts().is_empty());
    db.drop().await;
}

#[tokio::test]
async fn without_a_secrets_key_banks_are_off() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let e = commit(
        &db.state,
        &person("robert"),
        "bank.connect",
        json!({ "provider": "mercury", "token": TOKEN }),
    )
    .await
    .unwrap_err();
    assert!(matches!(e, CommandError::NotConfigured(_)), "{e}");
    db.drop().await;
}

#[tokio::test]
async fn invitation_preview_completion_acceptance_and_payment() {
    let Some((db, fake)) = db().await else { return };
    let who = person("robert");
    connect(&db, "direct").await;
    let v = vendor(&db.state, &who, "King Environmental").await;
    set_workflow(
        &db.state,
        &who,
        Some(&v),
        json!([{ "id":"pay", "type":"pay", "release":"manual" }]),
    )
    .await;
    let input = json!({ "vendor_id": v, "email": "ar@kingenv.com", "method": "ach" });
    let denied = confirm(
        &db.state,
        &agent("bot"),
        "vendor.invite_payee",
        input.clone(),
    )
    .await
    .unwrap_err();
    assert!(matches!(denied, CommandError::PersonOnly(_)));
    assert!(matches!(
        commit(&db.state, &who, "vendor.invite_payee", input.clone())
            .await
            .unwrap_err(),
        CommandError::NeedsConfirmation(_)
    ));
    let preview = payvy_server::commands::run(
        &db.state,
        &who,
        "vendor.invite_payee",
        input.clone(),
        payvy_server::commands::Mode::Preview,
    )
    .await
    .unwrap();
    assert!(fake.0.lock().unwrap().invite_posts.is_empty());
    let detail = commit(&db.state, &who, "vendor.get", json!({"vendor_id": v}))
        .await
        .unwrap();
    assert!(
        detail["result"]["payee_invites"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    let out = payvy_server::commands::run(
        &db.state,
        &who,
        "vendor.invite_payee",
        input.clone(),
        payvy_server::commands::Mode::Commit {
            confirm_token: Some(preview["confirm_token"].as_str().unwrap().into()),
        },
    )
    .await
    .unwrap();
    let id = out["result"]["invite"]["id"].clone();
    assert!(!out.to_string().contains("secret-capability"));
    assert!(!out.to_string().contains("123456789"));
    assert_eq!(fake.0.lock().unwrap().invite_posts.len(), 1);
    assert_eq!(fake.0.lock().unwrap().invite_posts[0]["sendEmail"], true);
    assert!(
        confirm(&db.state, &who, "vendor.invite_payee", input)
            .await
            .is_err()
    );
    let other = db.add_org().await;
    assert!(matches!(
        commit(
            &db.state,
            &payvy_server::Actor::administrator(other, "other"),
            "vendor.refresh_payee_invite",
            json!({"invite_id": id})
        )
        .await
        .unwrap_err(),
        CommandError::NotFound(_)
    ));
    {
        let mut b = fake.0.lock().unwrap();
        let remote = b.invites.get_mut("invite-1").unwrap();
        remote["status"] = json!("completed");
        remote["recipientId"] = json!(KING);
    }
    // A refresh preview does not keep its proposal.
    payvy_server::commands::run(
        &db.state,
        &who,
        "vendor.refresh_payee_invite",
        json!({"invite_id":id}),
        payvy_server::commands::Mode::Preview,
    )
    .await
    .unwrap();
    let detail = commit(&db.state, &who, "vendor.get", json!({"vendor_id":v}))
        .await
        .unwrap();
    assert!(detail["result"]["payees"].as_array().unwrap().is_empty());
    let out = commit(
        &db.state,
        &who,
        "vendor.refresh_payee_invite",
        json!({"invite_id":id}),
    )
    .await
    .unwrap();
    let proposal = out["result"]["invite"]["proposal_id"].clone();
    let audit = commit(&db.state, &who, "event.list", json!({"entity_id":v}))
        .await
        .unwrap();
    for secret in ["000123456789", "121000248", "secret-capability", TOKEN] {
        assert!(!audit.to_string().contains(secret), "audit leaked {secret}");
    }
    assert!(
        commit(
            &db.state,
            &who,
            "vendor.refresh_payee_invite",
            json!({"invite_id":id})
        )
        .await
        .is_err()
    );
    let detail = commit(&db.state, &who, "vendor.get", json!({"vendor_id":v}))
        .await
        .unwrap();
    assert_eq!(detail["result"]["payees"].as_array().unwrap().len(), 1);
    assert_eq!(detail["result"]["payees"][0]["status"], "proposed");
    let bill = common::bill(&db.state, &who, &v, "invited-1", 1000).await;
    assert!(
        confirm(&db.state, &who, "bill.release", json!({"bill_id":bill}))
            .await
            .is_err()
    );
    assert!(
        commit(
            &db.state,
            &agent("bot"),
            "vendor.accept_payee",
            json!({"proposal_id": proposal})
        )
        .await
        .is_err()
    );
    commit(
        &db.state,
        &who,
        "vendor.accept_payee",
        json!({"proposal_id":proposal}),
    )
    .await
    .unwrap();
    confirm(&db.state, &who, "bill.release", json!({"bill_id":bill}))
        .await
        .unwrap();
    assert_eq!(fake.posts().len(), 1);
    db.drop().await;
}

#[tokio::test]
async fn invitation_uncertainty_is_durable_and_recoverable_without_resending() {
    let Some((db, fake)) = db().await else { return };
    let who = person("robert");
    connect(&db, "direct").await;
    let v = vendor(&db.state, &who, "King Environmental").await;
    let input = json!({"vendor_id":v,"email":"ar@kingenv.com","method":"ach"});
    fake.0.lock().unwrap().invite_failure = Some(503);
    let out = confirm(&db.state, &who, "vendor.invite_payee", input.clone())
        .await
        .unwrap();
    assert_eq!(out["result"]["invite"]["status"], "unknown");
    assert!(!out.to_string().contains("secret-capability"));
    let id = out["result"]["invite"]["id"].clone();
    assert!(
        confirm(&db.state, &who, "vendor.invite_payee", input)
            .await
            .is_err()
    );
    let error = commit(
        &db.state,
        &who,
        "vendor.refresh_payee_invite",
        json!({"invite_id":id,"mercury_invite_id":"missing"}),
    )
    .await
    .unwrap_err();
    assert!(!error.to_string().contains("secret-capability"));
    fake.0.lock().unwrap().invites.get_mut("invite-1").unwrap()["contactEmail"] =
        json!("other@example.com");
    assert!(
        commit(
            &db.state,
            &who,
            "vendor.refresh_payee_invite",
            json!({"invite_id":id,"mercury_invite_id":"invite-1"})
        )
        .await
        .is_err()
    );
    fake.0.lock().unwrap().invites.get_mut("invite-1").unwrap()["contactEmail"] =
        json!("ar@kingenv.com");
    let recovered = commit(
        &db.state,
        &who,
        "vendor.refresh_payee_invite",
        json!({"invite_id":id,"mercury_invite_id":"invite-1"}),
    )
    .await
    .unwrap();
    assert_eq!(recovered["result"]["invite"]["status"], "created");
    assert_eq!(fake.0.lock().unwrap().invite_posts.len(), 1);
    // A replacement bank connection cannot resolve the old invitation.
    connect(&db, "direct").await;
    assert!(matches!(
        commit(
            &db.state,
            &who,
            "vendor.refresh_payee_invite",
            json!({"invite_id":id})
        )
        .await
        .unwrap_err(),
        CommandError::Conflict(_)
    ));
    db.drop().await;
}

#[tokio::test]
async fn concurrent_invites_send_once_and_terminal_refusals_can_be_retried() {
    let Some((db, fake)) = db().await else { return };
    let who = person("robert");
    connect(&db, "direct").await;
    let v = vendor(&db.state, &who, "King Environmental").await;
    let input = json!({"vendor_id":v,"email":"ar@kingenv.com","method":"ach"});
    fake.0.lock().unwrap().invite_failure = Some(403);
    let refused = confirm(&db.state, &who, "vendor.invite_payee", input.clone())
        .await
        .unwrap();
    assert_eq!(refused["result"]["invite"]["status"], "failed");
    assert!(!refused.to_string().contains("secret-capability"));
    let (a, b) = tokio::join!(
        confirm(&db.state, &who, "vendor.invite_payee", input.clone()),
        confirm(&db.state, &who, "vendor.invite_payee", input)
    );
    assert_eq!(usize::from(a.is_ok()) + usize::from(b.is_ok()), 1);
    assert_eq!(fake.0.lock().unwrap().invite_posts.len(), 2); // one refusal, one sent
    db.drop().await;
}

#[tokio::test]
async fn invitation_is_not_resent_when_bank_succeeds_but_local_completion_fails() {
    let Some((db, fake)) = db().await else { return };
    let who = person("robert");
    connect(&db, "direct").await;
    let v = vendor(&db.state, &who, "King Environmental").await;
    // Simulate the final database write failing AFTER Mercury has sent email.
    let mut tx = db.state.store.begin(who.org_id).await.unwrap();
    sqlx::query("CREATE FUNCTION fail_invite_update() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'test storage failure'; END $$").execute(&mut *tx).await.unwrap();
    sqlx::query("CREATE TRIGGER fail_invite_update BEFORE UPDATE ON vendor_payee_invites FOR EACH ROW EXECUTE FUNCTION fail_invite_update()").execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    let input = json!({"vendor_id":v,"email":"ar@kingenv.com","method":"ach"});
    let preview = payvy_server::commands::run(
        &db.state,
        &who,
        "vendor.invite_payee",
        input.clone(),
        payvy_server::commands::Mode::Preview,
    )
    .await
    .unwrap();
    let mode = || payvy_server::commands::Mode::Commit {
        confirm_token: Some(preview["confirm_token"].as_str().unwrap().into()),
    };
    assert!(
        payvy_server::commands::run(
            &db.state,
            &who,
            "vendor.invite_payee",
            input.clone(),
            mode()
        )
        .await
        .is_err()
    );
    assert!(matches!(
        payvy_server::commands::run(
            &db.state,
            &who,
            "vendor.invite_payee",
            input.clone(),
            mode()
        )
        .await
        .unwrap_err(),
        CommandError::BadToken(_)
    ));
    assert!(
        confirm(&db.state, &who, "vendor.invite_payee", input)
            .await
            .is_err()
    );
    assert_eq!(fake.0.lock().unwrap().invite_posts.len(), 1);
    let got = commit(&db.state, &who, "vendor.get", json!({"vendor_id":v}))
        .await
        .unwrap();
    assert_eq!(got["result"]["payee_invites"][0]["status"], "unknown");
    db.drop().await;
}

#[tokio::test]
async fn invitation_terminal_states_and_incomplete_onboarding_do_not_propose_payees() {
    let Some((db, fake)) = db().await else { return };
    let who = person("robert");
    connect(&db, "direct").await;
    let v = vendor(&db.state, &who, "King Environmental").await;
    let input = json!({"vendor_id":v,"email":"ar@kingenv.com","method":"ach"});
    for (n, status) in [(1, "expired"), (2, "declined"), (3, "completed")] {
        let out = confirm(&db.state, &who, "vendor.invite_payee", input.clone())
            .await
            .unwrap();
        let id = out["result"]["invite"]["id"].clone();
        fake.0
            .lock()
            .unwrap()
            .invites
            .get_mut(&format!("invite-{n}"))
            .unwrap()["status"] = json!(status);
        let refreshed = commit(
            &db.state,
            &who,
            "vendor.refresh_payee_invite",
            json!({"invite_id":id}),
        )
        .await;
        if status == "completed" {
            assert!(refreshed.is_err());
        } else {
            assert_eq!(refreshed.unwrap()["result"]["invite"]["status"], status);
        }
    }
    let detail = commit(&db.state, &who, "vendor.get", json!({"vendor_id":v}))
        .await
        .unwrap();
    assert!(detail["result"]["payees"].as_array().unwrap().is_empty());
    db.drop().await;
}

#[tokio::test]
async fn the_invitation_checker_proposes_a_payee_once_the_vendor_completes() {
    let Some((db, fake)) = db().await else { return };
    let who = person("robert");
    connect(&db, "direct").await;
    let v = vendor(&db.state, &who, "King Environmental").await;
    let input = json!({"vendor_id":v,"email":"ar@kingenv.com","method":"ach"});
    confirm(&db.state, &who, "vendor.invite_payee", input)
        .await
        .unwrap();
    // Waiting for the vendor: checked, nothing proposed.
    assert_eq!(payment_worker::check_invites(&db.state).await.unwrap(), 0);
    let gets = |f: &Fake| f.0.lock().unwrap().invite_gets;
    assert_eq!(gets(&fake), 1);
    // Checked a moment ago, so not asked again yet.
    payment_worker::check_invites(&db.state).await.unwrap();
    assert_eq!(gets(&fake), 1);
    {
        let mut b = fake.0.lock().unwrap();
        let remote = b.invites.get_mut("invite-1").unwrap();
        remote["status"] = json!("completed");
        remote["recipientId"] = json!(KING);
    }
    db.advance(1);
    assert_eq!(payment_worker::check_invites(&db.state).await.unwrap(), 1);
    let detail = commit(&db.state, &who, "vendor.get", json!({"vendor_id":v}))
        .await
        .unwrap();
    assert_eq!(detail["result"]["payees"].as_array().unwrap().len(), 1);
    assert_eq!(detail["result"]["payees"][0]["status"], "proposed");
    assert_eq!(detail["result"]["payees"][0]["proposed_by"], "bank");
    // Proposed: nothing left to check, and an agent still can't accept it.
    db.advance(1);
    payment_worker::check_invites(&db.state).await.unwrap();
    assert_eq!(gets(&fake), 2);
    let proposal = detail["result"]["payees"][0]["id"].clone();
    assert!(
        commit(
            &db.state,
            &agent("bank"),
            "vendor.accept_payee",
            json!({"proposal_id": proposal})
        )
        .await
        .is_err()
    );
    db.drop().await;
}

#[tokio::test]
async fn only_a_person_recovers_an_invitation_by_its_mercury_id() {
    let Some((db, fake)) = db().await else { return };
    let who = person("robert");
    connect(&db, "direct").await;
    let v = vendor(&db.state, &who, "King Environmental").await;
    fake.0.lock().unwrap().invite_failure = Some(503);
    let id = confirm(
        &db.state,
        &who,
        "vendor.invite_payee",
        json!({"vendor_id":v,"email":"ar@kingenv.com","method":"ach"}),
    )
    .await
    .unwrap()["result"]["invite"]["id"]
        .clone();
    // Uncertain delivery isn't something the checker can resolve.
    payment_worker::check_invites(&db.state).await.unwrap();
    assert_eq!(fake.0.lock().unwrap().invite_gets, 0);
    assert!(matches!(
        commit(
            &db.state,
            &agent("bot"),
            "vendor.refresh_payee_invite",
            json!({"invite_id":id,"mercury_invite_id":"invite-1"})
        )
        .await
        .unwrap_err(),
        CommandError::Forbidden(_)
    ));
    db.drop().await;
}

/// King Environmental with an accepted payee, switched to a workflow that
/// pays automatically.
async fn auto_king(db: &TestDb) -> String {
    let v = king_vendor(db).await;
    set_workflow(
        &db.state,
        &person("robert"),
        Some(&v),
        json!([{ "id": "pay", "type": "pay", "release": "auto" }]),
    )
    .await;
    v
}

#[tokio::test]
async fn an_automatic_pay_step_pays_once_through_mercury() {
    let Some((db, fake)) = db().await else { return };
    connect(&db, "direct").await;
    let v = auto_king(&db).await;
    let b = bill(&db, &v).await;
    assert_eq!(
        status(&db.state, &person("robert"), &b).await,
        "ready_to_pay"
    );

    assert_eq!(payment_worker::auto_pay(&db.state).await.unwrap(), 1);
    let got = get_bill(&db, &b).await;
    assert_eq!(got["bill"]["released_by"], "workflow");
    assert_eq!(got["payments"][0]["status"], "pending");
    assert_eq!(got["payments"][0]["created_by"], "workflow");
    assert_eq!(fake.posts().len(), 1);
    assert_eq!(fake.posts()[0]["amount"], 459.0);
    let events = commit(
        &db.state,
        &person("robert"),
        "event.list",
        json!({"entity_id": b}),
    )
    .await
    .unwrap();
    assert!(events.to_string().contains("bill.auto_released"));

    // Released now, so the next pass sends nothing more.
    assert_eq!(payment_worker::auto_pay(&db.state).await.unwrap(), 0);
    assert_eq!(fake.posts().len(), 1);
    db.drop().await;
}

#[tokio::test]
async fn auto_pay_waits_without_a_payee_and_skips_manual_workflows() {
    let Some((db, fake)) = db().await else { return };
    connect(&db, "direct").await;
    let robert = person("robert");
    // Automatic, but no accepted payee: nothing is sent, nothing breaks.
    let lone = vendor(&db.state, &robert, "Lone Vendor").await;
    set_workflow(
        &db.state,
        &robert,
        Some(&lone),
        json!([{ "id": "pay", "type": "pay", "release": "auto" }]),
    )
    .await;
    let waiting = bill(&db, &lone).await;
    // Manual: waits for a person even with a payee.
    let manual = king_vendor(&db).await;
    let b = common::bill(&db.state, &agent("claude-ap"), &manual, "manual-1", 1_000).await;

    assert_eq!(payment_worker::auto_pay(&db.state).await.unwrap(), 0);
    assert!(fake.posts().is_empty());
    assert_eq!(status(&db.state, &robert, &waiting).await, "ready_to_pay");
    assert_eq!(status(&db.state, &robert, &b).await, "awaiting_release");
    let refused = commit(
        &db.state,
        &agent("bot"),
        "bill.auto_pay",
        json!({"bill_id": b}),
    )
    .await
    .unwrap_err();
    assert!(matches!(refused, CommandError::Conflict(_)));
    db.drop().await;
}

#[tokio::test]
async fn auto_pay_needs_a_mercury_connection() {
    let Some((db, fake)) = db().await else { return };
    let v = vendor(&db.state, &person("robert"), "No Bank Co").await;
    set_workflow(
        &db.state,
        &person("robert"),
        Some(&v),
        json!([{ "id": "pay", "type": "pay", "release": "auto" }]),
    )
    .await;
    let b = bill(&db, &v).await;
    assert_eq!(payment_worker::auto_pay(&db.state).await.unwrap(), 0);
    assert!(fake.posts().is_empty());
    // Paid outside Payvy, as before.
    assert_eq!(
        status(&db.state, &person("robert"), &b).await,
        "ready_to_pay"
    );
    db.drop().await;
}

#[tokio::test]
async fn a_failed_automatic_payment_waits_for_a_person_and_is_not_retried() {
    let Some((db, fake)) = db().await else { return };
    connect(&db, "direct").await;
    let v = auto_king(&db).await;
    let b = bill(&db, &v).await;

    fake.fail_next(400, "duplicate payment within 24 hours", false);
    assert_eq!(payment_worker::auto_pay(&db.state).await.unwrap(), 1);
    let robert = person("robert");
    assert_eq!(status(&db.state, &robert, &b).await, "awaiting_release");
    // It shows up as waiting on a person, and auto-pay leaves it alone.
    let mine = commit(&db.state, &robert, "bill.list", json!({"mine": true}))
        .await
        .unwrap();
    assert!(mine.to_string().contains(&b));
    assert_eq!(payment_worker::auto_pay(&db.state).await.unwrap(), 0);
    assert_eq!(fake.posts().len(), 1);

    // A person releases it; that payment goes.
    let out = release(&db, &b).await;
    assert_eq!(out["payments"][0]["status"], "pending");
    assert_eq!(fake.posts().len(), 2);
    db.drop().await;
}

/// The registered webhook's (url, org, connection).
fn registered(fake: &Fake) -> (String, String, String) {
    let b = fake.0.lock().unwrap();
    assert_eq!(b.webhooks.len(), 1, "{:?}", b.webhooks);
    let url = b.webhooks.values().next().unwrap().0.clone();
    let parts: Vec<&str> = url.rsplitn(3, '/').collect();
    (url.clone(), parts[1].to_owned(), parts[0].to_owned())
}

async fn deliver(db: &TestDb, path: &str, signature: &str, body: &str) -> StatusCode {
    use tower::ServiceExt;
    let req = axum::http::Request::post(path)
        .header("content-type", "application/json")
        .header("mercury-signature", signature)
        .body(axum::body::Body::from(body.to_owned()))
        .unwrap();
    payvy_server::router(db.state.clone())
        .oneshot(req)
        .await
        .unwrap()
        .status()
}

#[tokio::test]
async fn connecting_mercury_registers_a_webhook_and_disconnecting_removes_it() {
    let Some((db, fake)) = db().await else { return };
    connect(&db, "direct").await;
    let (url, org, connection) = registered(&fake);
    assert!(
        url.starts_with("https://payvy.test/webhooks/mercury/"),
        "{url}"
    );
    assert_eq!(
        fake.0.lock().unwrap().webhooks.values().next().unwrap().1,
        json!(["transaction.created", "transaction.updated"])
    );
    let got = commit(&db.state, &person("robert"), "bank.get", json!({}))
        .await
        .unwrap();
    assert_eq!(got["result"]["connection"]["id"], connection.as_str());
    assert!(got["result"]["connection"]["webhook_id"].is_string());
    let events = commit(&db.state, &person("robert"), "event.list", json!({}))
        .await
        .unwrap();
    assert!(!format!("{got}{events}").contains(WEBHOOK_SECRET));
    assert!(!org.is_empty());

    // Replacing the connection swaps the webhook.
    connect(&db, "request").await;
    assert_eq!(fake.0.lock().unwrap().webhook_deletes.len(), 1);
    let (_, _, replacement) = registered(&fake);
    assert_ne!(replacement, connection);

    commit(&db.state, &person("robert"), "bank.disconnect", json!({}))
        .await
        .unwrap();
    {
        let b = fake.0.lock().unwrap();
        assert!(b.webhooks.is_empty());
        assert_eq!(b.webhook_deletes.len(), 2);
    }
    db.drop().await;
}

#[tokio::test]
async fn without_webhook_permission_the_connection_still_works() {
    let Some((db, fake)) = db().await else { return };
    fake.0.lock().unwrap().refuse_webhooks = true;
    let out = commit(
        &db.state,
        &person("robert"),
        "bank.connect",
        json!({ "provider": "mercury", "token": TOKEN, "mode": "direct", "account_id": CHECKING }),
    )
    .await
    .unwrap();
    assert!(out["result"]["connection"]["webhook_id"].is_null());
    assert!(
        out["result"]["payment_updates"]
            .as_str()
            .unwrap()
            .contains("every minute"),
        "{out:#}"
    );
    db.drop().await;
}

#[tokio::test]
async fn a_signed_mercury_event_marks_the_payment_paid_at_once() {
    let Some((db, fake)) = db().await else { return };
    connect(&db, "direct").await;
    let v = king_vendor(&db).await;
    let b = bill(&db, &v).await;
    release(&db, &b).await;
    let (url, org, connection) = registered(&fake);
    let path = url.trim_start_matches("https://payvy.test");
    fake.set_transaction("txn-1", "sent");
    let body = json!({"id": "evt-1", "resourceType": "transaction", "resourceId": "txn-1",
        "operationType": "update", "changedPaths": ["status"], "mergePatch": {"status": "sent"}})
    .to_string();
    let now = (db.state.clock)().timestamp();

    // Forged, stale, or for a connection that doesn't exist: refused, nothing looked at.
    let forged = payvy_server::mercury_webhook::sign("wrong", now, body.as_bytes());
    assert_eq!(
        deliver(&db, path, &forged, &body).await,
        StatusCode::UNAUTHORIZED
    );
    let stale = payvy_server::mercury_webhook::sign(WEBHOOK_SECRET, now - 600, body.as_bytes());
    assert_eq!(
        deliver(&db, path, &stale, &body).await,
        StatusCode::UNAUTHORIZED
    );
    let good = payvy_server::mercury_webhook::sign(WEBHOOK_SECRET, now, body.as_bytes());
    let elsewhere = format!("/webhooks/mercury/{org}/{}", uuid::Uuid::new_v4());
    assert_eq!(
        deliver(&db, &elsewhere, &good, &body).await,
        StatusCode::NOT_FOUND
    );
    assert_eq!(status(&db.state, &person("robert"), &b).await, "released");

    // The real one: Payvy asks Mercury, which says sent.
    assert_eq!(deliver(&db, path, &good, &body).await, StatusCode::OK);
    let mut paid = false;
    for _ in 0..50 {
        if get_bill(&db, &b).await["bill"]["state"] == "paid" {
            paid = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert!(paid, "the bill wasn't marked paid after the webhook");
    // A duplicate delivery changes nothing.
    let org: uuid::Uuid = org.parse().unwrap();
    let connection: uuid::Uuid = connection.parse().unwrap();
    assert_eq!(
        payvy_server::mercury_webhook::refresh(&db.state, org, connection, "txn-1")
            .await
            .unwrap(),
        0
    );
    db.drop().await;
}

fn new_recipient(v: &str) -> Value {
    json!({ "vendor_id": v, "method": "ach", "email": "ar@acme.com",
            "account_number": "000987654321", "routing_number": "121000248",
            "address": { "address1": "1 Main St", "city": "Mesa", "region": "AZ", "postal_code": "85201" } })
}

#[tokio::test]
async fn a_person_enters_bank_details_and_a_person_accepts_the_payee() {
    let Some((db, fake)) = db().await else { return };
    connect(&db, "direct").await;
    let robert = person("robert");
    let v = vendor(&db.state, &robert, "Acme Supply").await;
    let input = new_recipient(&v);

    let denied = confirm(
        &db.state,
        &agent("bot"),
        "vendor.create_recipient",
        input.clone(),
    )
    .await
    .unwrap_err();
    assert!(matches!(denied, CommandError::PersonOnly(_)));
    assert!(matches!(
        commit(&db.state, &robert, "vendor.create_recipient", input.clone())
            .await
            .unwrap_err(),
        CommandError::NeedsConfirmation(_)
    ));
    // Airwallex's schema-driven fields aren't Mercury's.
    let mut airwallex_shaped = input.clone();
    airwallex_shaped["fields"] =
        json!({ "beneficiary.bank_details.account_number": "000987654321" });
    let err = confirm(
        &db.state,
        &robert,
        "vendor.create_recipient",
        airwallex_shaped,
    )
    .await
    .unwrap_err();
    assert!(matches!(err, CommandError::Invalid(_)), "{err:?}");
    assert!(!err.to_string().contains("000987654321"), "{err}");
    let err = commit(
        &db.state,
        &robert,
        "bank.recipient_form",
        json!({ "method": "ach" }),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, CommandError::Invalid(_)), "{err:?}");
    // A mistyped routing number is caught before Mercury.
    let mut bad = input.clone();
    bad["routing_number"] = json!("121000249");
    assert!(matches!(
        confirm(&db.state, &robert, "vendor.create_recipient", bad)
            .await
            .unwrap_err(),
        CommandError::Invalid(_)
    ));
    let preview = payvy_server::commands::run(
        &db.state,
        &robert,
        "vendor.create_recipient",
        input.clone(),
        payvy_server::commands::Mode::Preview,
    )
    .await
    .unwrap();
    assert_eq!(preview["result"]["destination"], "…4321");
    assert!(!preview.to_string().contains("000987654321"));
    assert!(fake.0.lock().unwrap().recipient_posts.is_empty());

    let out = confirm(&db.state, &robert, "vendor.create_recipient", input)
        .await
        .unwrap();
    let sent = fake.0.lock().unwrap().recipient_posts[0].clone();
    assert_eq!(sent["name"], "Acme Supply");
    assert_eq!(sent["emails"], json!(["ar@acme.com"]));
    assert_eq!(
        sent["electronicRoutingInfo"]["accountNumber"],
        "000987654321"
    );
    assert_eq!(
        sent["electronicRoutingInfo"]["electronicAccountType"],
        "businessChecking"
    );
    assert_eq!(
        sent["electronicRoutingInfo"]["address"]["postalCode"],
        "85201"
    );
    assert_eq!(sent["electronicRoutingInfo"]["address"]["country"], "US");
    let proposal = out["result"]["proposal"].clone();
    assert_eq!(proposal["status"], "proposed");
    assert_eq!(proposal["destination"], "…4321");
    assert_eq!(proposal["recipient_id"], "rcp-new-1");
    let events = commit(&db.state, &robert, "event.list", json!({"entity_id": v}))
        .await
        .unwrap();
    for leaked in [out.to_string(), events.to_string()] {
        assert!(!leaked.contains("000987654321") && !leaked.contains("121000248"));
    }
    assert!(events.to_string().contains("vendor.recipient_created"));

    // Still needs a person to accept it.
    assert!(
        commit(
            &db.state,
            &agent("bot"),
            "vendor.accept_payee",
            json!({"proposal_id": proposal["id"]})
        )
        .await
        .is_err()
    );
    commit(
        &db.state,
        &robert,
        "vendor.accept_payee",
        json!({"proposal_id": proposal["id"]}),
    )
    .await
    .unwrap();
    db.drop().await;
}

#[tokio::test]
async fn mercury_refusals_hide_numbers_and_unclear_answers_are_not_retried() {
    let Some((db, fake)) = db().await else { return };
    connect(&db, "direct").await;
    let robert = person("robert");
    let v = vendor(&db.state, &robert, "Acme Supply").await;

    fake.0.lock().unwrap().recipient_failure = Some(400);
    let refused = confirm(
        &db.state,
        &robert,
        "vendor.create_recipient",
        new_recipient(&v),
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(refused.contains("refused"), "{refused}");
    assert!(!refused.contains("121000248"), "{refused}");

    fake.0.lock().unwrap().recipient_failure = Some(503);
    let unclear = confirm(
        &db.state,
        &robert,
        "vendor.create_recipient",
        new_recipient(&v),
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(unclear.contains("vendor.propose_payee"), "{unclear}");
    assert_eq!(fake.0.lock().unwrap().recipient_posts.len(), 2);
    let detail = commit(&db.state, &robert, "vendor.get", json!({"vendor_id": v}))
        .await
        .unwrap();
    assert!(detail["result"]["payees"].as_array().unwrap().is_empty());
    db.drop().await;
}

#[tokio::test]
async fn a_check_recipient_needs_only_the_mailing_address() {
    let Some((db, fake)) = db().await else { return };
    connect(&db, "direct").await;
    let robert = person("robert");
    let v = vendor(&db.state, &robert, "Acme Supply").await;
    let mut input = new_recipient(&v);
    input["method"] = json!("check");
    assert!(
        confirm(&db.state, &robert, "vendor.create_recipient", input.clone())
            .await
            .is_err()
    );
    input.as_object_mut().unwrap().remove("account_number");
    input.as_object_mut().unwrap().remove("routing_number");
    let out = confirm(&db.state, &robert, "vendor.create_recipient", input)
        .await
        .unwrap();
    assert_eq!(
        out["result"]["proposal"]["destination"],
        "check to Mesa, AZ"
    );
    let sent = fake.0.lock().unwrap().recipient_posts[0].clone();
    assert_eq!(sent["checkInfo"]["address"]["city"], "Mesa");
    assert!(sent.get("electronicRoutingInfo").is_none());
    db.drop().await;
}

// ── Hosted plans (docs/hosted.md) ───────────────────────────────────────────

const ORG: uuid::Uuid = payvy_store::DEFAULT_ORG;

#[tokio::test]
async fn a_hosted_company_pays_only_while_its_plan_includes_payments() {
    let Some((mut db, fake)) = db().await else {
        return;
    };
    db.state = common::hosted(&db.state);
    connect(&db, "direct").await;
    let v = king_vendor(&db).await;
    let b = bill(&db, &v).await;
    let robert = person("robert");

    // Provisional: nothing stored, so no payment, not even in a preview.
    let e = payvy_server::commands::run(
        &db.state,
        &robert,
        "bill.release",
        json!({ "bill_id": b }),
        payvy_server::commands::Mode::Preview,
    )
    .await
    .unwrap_err();
    assert!(matches!(e, CommandError::NotEntitled(_)), "{e}");
    assert_eq!(e.code(), "not_entitled");
    assert!(e.to_string().contains("bill.mark_paid"), "{e}");
    let plan = commit(&db.state, &robert, "org.get", json!({}))
        .await
        .unwrap()["result"]["plan"]
        .clone();
    assert_eq!(
        plan,
        json!({ "hosted": true, "provisional": true, "reader": false, "payments": false, "sso": false })
    );

    // A token issued while payments are on is refused once they lapse.
    common::entitle(&db.state, ORG, false, true, 1)
        .await
        .unwrap();
    let preview = payvy_server::commands::run(
        &db.state,
        &robert,
        "bill.release",
        json!({ "bill_id": b }),
        payvy_server::commands::Mode::Preview,
    )
    .await
    .unwrap();
    let token = preview["confirm_token"].as_str().unwrap().to_owned();
    let lapse = common::entitle(&db.state, ORG, false, false, 2)
        .await
        .unwrap();
    assert_eq!(lapse["events"], json!(["entitlement.set"]));
    assert_eq!(lapse["result"]["before"]["payments"], true);
    let e = payvy_server::commands::run(
        &db.state,
        &robert,
        "bill.release",
        json!({ "bill_id": b }),
        payvy_server::commands::Mode::Commit {
            confirm_token: Some(token),
        },
    )
    .await
    .unwrap_err();
    assert!(matches!(e, CommandError::NotEntitled(_)), "{e}");
    assert!(fake.posts().is_empty());
    assert_eq!(status(&db.state, &robert, &b).await, "awaiting_release");

    // A late, older call can't undo the lapse; a retry of it changes nothing.
    let e = common::entitle(&db.state, ORG, false, true, 1)
        .await
        .unwrap_err();
    assert!(matches!(e, CommandError::Conflict(_)), "{e}");
    let again = common::entitle(&db.state, ORG, false, false, 2)
        .await
        .unwrap();
    assert_eq!(again["result"]["changed"], false);
    assert_eq!(again["events"], json!([]));

    // Paying elsewhere and recording it still works during a lapse.
    let other = common::bill(&db.state, &agent("claude-ap"), &v, "189728", 12_000).await;
    confirm(
        &db.state,
        &robert,
        "bill.release",
        json!({ "bill_id": other, "pay_elsewhere": true }),
    )
    .await
    .unwrap();
    confirm(
        &db.state,
        &robert,
        "bill.mark_paid",
        json!({ "bill_id": other, "paid_on": "2027-01-16", "method": "check" }),
    )
    .await
    .unwrap();
    assert_eq!(get_bill(&db, &other).await["bill"]["state"], "paid");

    // Renewed: the release goes to the bank.
    common::entitle(&db.state, ORG, false, true, 3)
        .await
        .unwrap();
    let out = release(&db, &b).await;
    assert_eq!(out["payments"][0]["status"], "pending");
    assert_eq!(fake.posts().len(), 1);

    // The history says who changed the plan and from what.
    let events = commit(
        &db.state,
        &robert,
        "event.list",
        json!({ "entity_id": ORG }),
    )
    .await
    .unwrap()["result"]
        .to_string();
    assert!(
        events.contains("entitlement.set") && events.contains("operator"),
        "{events}"
    );
    db.drop().await;
}

#[tokio::test]
async fn a_lapse_never_strands_a_payment_the_bank_is_working_on() {
    let Some((mut db, fake)) = db().await else {
        return;
    };
    db.state = common::hosted(&db.state);
    common::entitle(&db.state, ORG, false, true, 1)
        .await
        .unwrap();
    connect(&db, "direct").await;
    let v = king_vendor(&db).await;
    let b = bill(&db, &v).await;

    // Sent before the lapse, answer lost: it is resolved with the same key.
    fake.fail_next(502, "bad gateway", true);
    let out = release(&db, &b).await;
    assert_eq!(out["payments"][0]["status"], "submitting");
    common::entitle(&db.state, ORG, false, false, 2)
        .await
        .unwrap();
    assert_eq!(check(&db).await, 1);
    let got = get_bill(&db, &b).await;
    assert_eq!(got["payments"][0]["status"], "pending");
    let posts = fake.posts();
    assert_eq!(posts.len(), 2);
    assert_eq!(posts[0]["idempotencyKey"], posts[1]["idempotencyKey"]);

    // The bank's later answers still land: an ACH return reopens the bill.
    fake.set_transaction("txn-1", "sent");
    assert_eq!(check(&db).await, 1);
    assert_eq!(get_bill(&db, &b).await["bill"]["state"], "paid");
    fake.set_transaction("txn-1", "reversed");
    assert_eq!(check(&db).await, 1);
    assert_eq!(
        status(&db.state, &person("robert"), &b).await,
        "awaiting_release"
    );
    db.drop().await;
}

#[tokio::test]
async fn automatic_payments_wait_while_the_plan_excludes_payments() {
    let Some((mut db, fake)) = db().await else {
        return;
    };
    db.state = common::hosted(&db.state);
    connect(&db, "direct").await;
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

    // The worker skips the company; the bill waits, and isn't sent to a person.
    assert_eq!(payment_worker::auto_pay(&db.state).await.unwrap(), 0);
    let e = commit(
        &db.state,
        &agent("workflow"),
        "bill.auto_pay",
        json!({ "bill_id": b }),
    )
    .await
    .unwrap_err();
    assert!(matches!(e, CommandError::NotEntitled(_)), "{e}");
    assert!(fake.posts().is_empty());
    assert_eq!(
        status(&db.state, &person("robert"), &b).await,
        "ready_to_pay"
    );

    common::entitle(&db.state, ORG, false, true, 1)
        .await
        .unwrap();
    assert_eq!(payment_worker::auto_pay(&db.state).await.unwrap(), 1);
    assert_eq!(fake.posts().len(), 1);
    db.drop().await;
}

#[tokio::test]
async fn self_hosted_has_no_plans() {
    let Some((db, fake)) = db().await else { return };
    connect(&db, "direct").await;
    let v = king_vendor(&db).await;
    let b = bill(&db, &v).await;
    let plan = commit(&db.state, &person("robert"), "org.get", json!({}))
        .await
        .unwrap()["result"]["plan"]
        .clone();
    assert_eq!(
        plan,
        json!({ "hosted": false, "reader": true, "payments": true, "sso": true })
    );
    release(&db, &b).await;
    assert_eq!(fake.posts().len(), 1);
    db.drop().await;
}

async fn recheck(
    db: &TestDb,
    who: &payvy_server::Actor,
    payment: &str,
) -> Result<Value, CommandError> {
    commit(
        &db.state,
        who,
        "payment.recheck",
        json!({ "payment_id": payment }),
    )
    .await
}

/// A payment recorded as failed is never looked at again by the checker; a
/// person asks the bank, and only the bank's answer corrects the record.
#[tokio::test]
async fn a_person_rechecks_a_failed_payment_and_the_banks_answer_corrects_it() {
    let Some((db, fake)) = db().await else { return };
    connect(&db, "direct").await;
    let v = king_vendor(&db).await;
    let b = bill(&db, &v).await;
    let out = release(&db, &b).await;
    let payment = out["payments"][0]["id"].as_str().unwrap().to_owned();
    let robert = person("robert");

    // A live payment isn't rechecked.
    let err = recheck(&db, &robert, &payment).await.unwrap_err();
    assert!(matches!(err, CommandError::Conflict(_)), "{err:?}");

    fake.set_transaction("txn-1", "failed");
    assert_eq!(check(&db).await, 1);
    assert_eq!(get_bill(&db, &b).await["payments"][0]["status"], "failed");
    assert_eq!(status(&db.state, &robert, &b).await, "awaiting_release");
    // Final for the checker.
    fake.set_transaction("txn-1", "sent");
    assert_eq!(check(&db).await, 0);
    assert_eq!(get_bill(&db, &b).await["payments"][0]["status"], "failed");

    // Agents can't; the bank agreeing changes nothing.
    let err = recheck(&db, &agent("claude-ap"), &payment)
        .await
        .unwrap_err();
    assert!(matches!(err, CommandError::PersonOnly(_)), "{err:?}");
    fake.set_transaction("txn-1", "failed");
    let err = recheck(&db, &robert, &payment).await.unwrap_err();
    assert!(format!("{err:?}").contains("still reports"), "{err:?}");
    assert_eq!(get_bill(&db, &b).await["payments"][0]["status"], "failed");

    fake.set_transaction("txn-1", "sent");
    let r = recheck(&db, &robert, &payment).await.unwrap();
    assert_eq!(r["result"]["payment"]["status"], "sent");
    assert_eq!(r["result"]["was"], "failed");
    let got = get_bill(&db, &b).await;
    assert_eq!(got["bill"]["state"], "paid");
    assert_eq!(got["bill"]["paid_reference"], "txn-1");
    assert_eq!(got["payments"].as_array().unwrap().len(), 1);
    db.drop().await;
}

#[tokio::test]
async fn a_recheck_that_cant_read_the_bank_changes_nothing_and_a_live_answer_blocks_a_second_release()
 {
    let Some((db, fake)) = db().await else { return };
    connect(&db, "request").await;
    let v = king_vendor(&db).await;
    let b = bill(&db, &v).await;
    let out = release(&db, &b).await;
    let payment = out["payments"][0]["id"].as_str().unwrap().to_owned();
    let robert = person("robert");

    fake.0.lock().unwrap().requests.get_mut("req-1").unwrap()["status"] = json!("rejected");
    assert_eq!(check(&db).await, 1);
    assert_eq!(get_bill(&db, &b).await["payments"][0]["status"], "rejected");

    // The token can't read the request: nothing changes, and the reason says so.
    fake.0.lock().unwrap().request_lookup_failure = Some(403);
    let err = recheck(&db, &robert, &payment).await.unwrap_err();
    assert!(
        format!("{err:?}").contains("didn't answer the lookup"),
        "{err:?}"
    );
    assert_eq!(get_bill(&db, &b).await["payments"][0]["status"], "rejected");
    fake.0.lock().unwrap().request_lookup_failure = None;

    // The bank now has it approved and on its way: live again, so the bill
    // can't be paid a second time.
    let txn = fake.approve("req-1");
    let r = recheck(&db, &robert, &payment).await.unwrap();
    assert_eq!(r["result"]["payment"]["status"], "pending");
    let posts = fake.posts().len();
    let err = confirm(&db.state, &robert, "bill.release", json!({ "bill_id": b }))
        .await
        .unwrap_err();
    assert!(matches!(err, CommandError::Conflict(_)), "{err:?}");
    assert_eq!(fake.posts().len(), posts);

    fake.set_transaction(&txn, "sent");
    assert_eq!(check(&db).await, 1);
    assert_eq!(get_bill(&db, &b).await["bill"]["state"], "paid");
    db.drop().await;
}

#[tokio::test]
async fn a_recheck_leaves_a_bill_already_marked_paid_and_refuses_what_the_bank_never_made() {
    let Some((db, fake)) = db().await else { return };
    connect(&db, "direct").await;
    let v = king_vendor(&db).await;
    let robert = person("robert");

    // Refused at submission: the bank has nothing to look up.
    let never = bill(&db, &v).await;
    fake.fail_next(400, "duplicate payment within 24 hours", false);
    let out = release(&db, &never).await;
    let err = recheck(&db, &robert, out["payments"][0]["id"].as_str().unwrap())
        .await
        .unwrap_err();
    assert!(format!("{err:?}").contains("never created"), "{err:?}");

    // Recorded as failed, then a person marked the bill paid another way.
    let b = common::bill(&db.state, &agent("claude-ap"), &v, "189728", 51_000).await;
    let out = release(&db, &b).await;
    let payment = out["payments"][0]["id"].as_str().unwrap().to_owned();
    let txn = out["payments"][0]["transaction_id"]
        .as_str()
        .unwrap()
        .to_owned();
    fake.set_transaction(&txn, "failed");
    assert_eq!(check(&db).await, 1);
    confirm(
        &db.state,
        &robert,
        "bill.release",
        json!({ "bill_id": b, "pay_elsewhere": true }),
    )
    .await
    .unwrap();
    confirm(
        &db.state,
        &robert,
        "bill.mark_paid",
        json!({ "bill_id": b, "paid_on": "2027-01-20", "method": "check" }),
    )
    .await
    .unwrap();

    fake.set_transaction(&txn, "sent");
    let r = recheck(&db, &robert, &payment).await.unwrap();
    assert_eq!(r["result"]["payment"]["status"], "sent");
    let got = get_bill(&db, &b).await;
    assert_eq!(got["bill"]["state"], "paid");
    assert_eq!(got["bill"]["paid_method"], "check");
    let paid_events = got["history"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["kind"] == "bill.paid")
        .count();
    assert_eq!(paid_events, 1);
    db.drop().await;
}

impl Fake {
    /// Money sent from the account outside any request, as a person sending
    /// it in the bank does.
    fn sent_directly(&self, id: &str, note: &str, recipient: &str, amount: f64) {
        self.0.lock().unwrap().transactions.insert(
            id.to_owned(),
            json!({ "id": id, "status": "sent", "amount": amount, "note": note,
                    "counterpartyId": recipient, "counterpartyName": "King Environmental",
                    "createdAt": "2027-01-15T00:00:00Z" }),
        );
    }

    fn set_request(&self, id: &str, status: &str) {
        self.0.lock().unwrap().requests.get_mut(id).unwrap()["status"] = json!(status);
    }
}

/// Found in real use: the bank closed the request as cancelled while the
/// money went out as a transaction that doesn't name the request. The
/// transaction carrying the payment's note, recipient and amount is the
/// answer; the closed request is not.
#[tokio::test]
async fn a_cancelled_request_whose_money_went_out_is_paid_not_failed() {
    let Some((db, fake)) = db().await else { return };
    connect(&db, "request").await;
    let v = king_vendor(&db).await;
    let b = bill(&db, &v).await;
    release(&db, &b).await;
    let note = format!("Payvy bill {b}");

    fake.set_request("req-1", "cancelled");
    // Near misses are not the payment: another amount, another recipient,
    // another bill's note.
    fake.sent_directly("txn-a", &note, KING, -458.99);
    fake.sent_directly("txn-b", &note, "rcp-someone-else", -459.0);
    fake.sent_directly(
        "txn-c",
        "Payvy bill 00000000-0000-0000-0000-000000000000",
        KING,
        -459.0,
    );
    fake.sent_directly("txn-real", &note, KING, -459.0);

    assert_eq!(check(&db).await, 1);
    let got = get_bill(&db, &b).await;
    assert_eq!(got["payments"][0]["status"], "sent");
    assert_eq!(got["payments"][0]["transaction_id"], "txn-real");
    assert_eq!(got["payments"][0]["request_id"], "req-1");
    assert_eq!(got["bill"]["state"], "paid");
    db.drop().await;
}

#[tokio::test]
async fn a_payment_wrongly_recorded_as_cancelled_is_corrected_by_a_recheck() {
    let Some((db, fake)) = db().await else { return };
    connect(&db, "request").await;
    let v = king_vendor(&db).await;
    let b = bill(&db, &v).await;
    let out = release(&db, &b).await;
    let payment = out["payments"][0]["id"].as_str().unwrap().to_owned();
    let robert = person("robert");
    let note = format!("Payvy bill {b}");

    // Cancelled with nothing sent really is cancelled.
    fake.set_request("req-1", "cancelled");
    assert_eq!(check(&db).await, 1);
    assert_eq!(
        get_bill(&db, &b).await["payments"][0]["status"],
        "cancelled"
    );
    assert_eq!(status(&db.state, &robert, &b).await, "awaiting_release");
    let err = recheck(&db, &robert, &payment).await.unwrap_err();
    assert!(format!("{err:?}").contains("still reports"), "{err:?}");

    // Two transactions that both fit are never picked between.
    fake.sent_directly("txn-1st", &note, KING, -459.0);
    fake.sent_directly("txn-2nd", &note, KING, -459.0);
    let err = recheck(&db, &robert, &payment).await.unwrap_err();
    assert!(format!("{err:?}").contains("didn't answer"), "{err:?}");
    assert_eq!(
        get_bill(&db, &b).await["payments"][0]["status"],
        "cancelled"
    );
    fake.0.lock().unwrap().transactions.remove("txn-2nd");

    let r = recheck(&db, &robert, &payment).await.unwrap();
    assert_eq!(r["result"]["payment"]["status"], "sent");
    assert_eq!(r["result"]["payment"]["transaction_id"], "txn-1st");
    assert_eq!(get_bill(&db, &b).await["bill"]["state"], "paid");
    db.drop().await;
}

/// A bank that ignores the request filter hands back the account's other
/// transactions; none of them is this payment's.
#[tokio::test]
async fn a_transaction_list_that_ignores_the_filter_never_pays_a_bill_with_someone_elses_money() {
    let Some((db, fake)) = db().await else { return };
    connect(&db, "request").await;
    let v = king_vendor(&db).await;
    let b = bill(&db, &v).await;
    release(&db, &b).await;

    fake.0.lock().unwrap().ignore_request_filter = true;
    fake.sent_directly("txn-unrelated", "rent", "rcp-landlord", -459.0);
    fake.set_request("req-1", "approved");
    check(&db).await;
    let got = get_bill(&db, &b).await;
    assert_eq!(got["payments"][0]["status"], "pending");
    assert_eq!(got["payments"][0]["transaction_id"], json!(null));
    assert_eq!(got["bill"]["state"], "open");

    // Its own transaction, among the others, is found.
    let txn = fake.approve("req-1");
    fake.set_transaction(&txn, "sent");
    assert_eq!(check(&db).await, 1);
    assert_eq!(
        get_bill(&db, &b).await["payments"][0]["transaction_id"],
        txn.as_str()
    );
    assert_eq!(get_bill(&db, &b).await["bill"]["state"], "paid");
    db.drop().await;
}

impl Fake {
    fn complete_invite(&self, id: &str, recipient_id: &str) {
        let mut b = self.0.lock().unwrap();
        let remote = b.invites.get_mut(id).unwrap();
        remote["status"] = json!("completed");
        remote["recipientId"] = json!(recipient_id);
    }
}

async fn add_person(db: &TestDb, actor: &str, roles: &[&str]) -> payvy_server::Actor {
    commit(
        &db.state,
        &person("operator"),
        "person.add",
        json!({
            "email": format!("{actor}@example.com"),
            "name": actor,
            "actor": actor,
            "roles": roles,
        }),
    )
    .await
    .unwrap();
    payvy_server::Actor::person(payvy_store::DEFAULT_ORG, actor)
}

fn recipient_input(vendor_id: &str) -> Value {
    json!({
        "vendor_id": vendor_id,
        "method": "ach",
        "email": "ar@two-person.example",
        "account_number": "000987654321",
        "routing_number": "121000248",
        "address": {
            "address1": "1 Main St",
            "city": "Mesa",
            "region": "AZ",
            "postal_code": "85201",
            "country": "US",
        }
    })
}

async fn last_event_payload(db: &TestDb, kind: &str) -> Value {
    let evs = commit(
        &db.state,
        &person("operator"),
        "event.list",
        json!({ "limit": 50 }),
    )
    .await
    .unwrap();
    evs["result"]["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["kind"] == kind)
        .unwrap_or_else(|| panic!("expected event {kind} in {evs}"))["payload"]
        .clone()
}

/// Two people who can accept: whoever a payee proposal came from (typed bank
/// details, picking a bank recipient, or sending an invitation — even when the
/// bank worker completes it or someone else recovers it) cannot accept it.
/// The other person accepts, and read views report origin/can_accept/accept_refusal.
#[tokio::test]
async fn two_person_payee_rule_covers_create_propose_and_invite() {
    let Some((db, fake)) = db().await else { return };
    connect(&db, "request").await;
    let ann = add_person(&db, "ann", &["admin"]).await;
    let bob = add_person(&db, "bob", &["payment_releaser"]).await;

    // 1. Typed bank details (`vendor.create_recipient`)
    let v1 = vendor(&db.state, &ann, "Typed Details Co").await;
    let made = confirm(
        &db.state,
        &ann,
        "vendor.create_recipient",
        recipient_input(&v1),
    )
    .await
    .unwrap();
    let p1 = made["result"]["proposal"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(made["result"]["proposal"]["origin"], "ann");
    assert_eq!(made["result"]["proposal"]["can_accept"], false);
    assert!(
        made["result"]["proposal"]["accept_refusal"]
            .as_str()
            .unwrap()
            .contains("Waiting for someone else")
    );

    // Read views (`vendor.get` and `inbox.get`) agree for each caller.
    let ann_vendor = commit(&db.state, &ann, "vendor.get", json!({ "vendor_id": v1 }))
        .await
        .unwrap();
    assert_eq!(ann_vendor["result"]["payees"][0]["origin"], "ann");
    assert_eq!(ann_vendor["result"]["payees"][0]["can_accept"], false);
    assert_eq!(ann_vendor["result"]["payees"][0]["sole_approver"], false);
    assert!(
        ann_vendor["result"]["payees"][0]["accept_refusal"]
            .as_str()
            .unwrap()
            .contains("You proposed this payee")
    );
    let bob_vendor = commit(&db.state, &bob, "vendor.get", json!({ "vendor_id": v1 }))
        .await
        .unwrap();
    assert_eq!(bob_vendor["result"]["payees"][0]["origin"], "ann");
    assert_eq!(bob_vendor["result"]["payees"][0]["can_accept"], true);
    assert_eq!(bob_vendor["result"]["payees"][0]["sole_approver"], false);
    assert!(
        bob_vendor["result"]["payees"][0]
            .get("accept_refusal")
            .is_none()
    );

    let ann_inbox = commit(&db.state, &ann, "inbox.get", json!({}))
        .await
        .unwrap();
    assert_eq!(ann_inbox["result"]["count"], 0);
    assert_eq!(
        ann_inbox["result"]["payee_changes"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        ann_inbox["result"]["payee_changes"][0]["proposal"]["can_accept"],
        false
    );
    let bob_inbox = commit(&db.state, &bob, "inbox.get", json!({}))
        .await
        .unwrap();
    assert_eq!(bob_inbox["result"]["count"], 1);
    assert_eq!(
        bob_inbox["result"]["payee_changes"][0]["proposal"]["can_accept"],
        true
    );

    // Ann is refused accepting; Bob accepts and payee becomes active.
    let err = commit(
        &db.state,
        &ann,
        "vendor.accept_payee",
        json!({ "proposal_id": p1 }),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, CommandError::Forbidden(_)), "{err:?}");
    let accepted = commit(
        &db.state,
        &bob,
        "vendor.accept_payee",
        json!({ "proposal_id": p1 }),
    )
    .await
    .unwrap();
    assert_eq!(accepted["result"]["sole_approver"], false);
    assert_eq!(accepted["result"]["payees"][0]["status"], "active");
    let ev = last_event_payload(&db, "vendor.payee_accepted").await;
    assert_eq!(ev["sole_approver"], false);

    // 2. Picking an existing bank recipient (`vendor.propose_payee`)
    let v2 = vendor(&db.state, &ann, "Picked Recipient Co").await;
    let prop = commit(
        &db.state,
        &ann,
        "vendor.propose_payee",
        json!({ "vendor_id": v2, "recipient_id": KING, "method": "ach" }),
    )
    .await
    .unwrap();
    let p2 = prop["result"]["proposal"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let err = commit(
        &db.state,
        &ann,
        "vendor.accept_payee",
        json!({ "proposal_id": p2 }),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, CommandError::Forbidden(_)), "{err:?}");
    let ok = commit(
        &db.state,
        &bob,
        "vendor.accept_payee",
        json!({ "proposal_id": p2 }),
    )
    .await
    .unwrap();
    assert_eq!(ok["result"]["sole_approver"], false);
    assert_eq!(ok["result"]["payees"][0]["status"], "active");

    // 3. Invitation (`vendor.invite_payee`), completed by the background `bank` worker.
    let v3 = vendor(&db.state, &ann, "Invited Vendor Co").await;
    let inv = confirm(
        &db.state,
        &ann,
        "vendor.invite_payee",
        json!({ "vendor_id": v3, "email": "inv@example.com", "method": "ach" }),
    )
    .await
    .unwrap();
    let merc_id = inv["result"]["invite"]["mercury_invite_id"]
        .as_str()
        .unwrap()
        .to_owned();
    fake.complete_invite(&merc_id, KING);
    // Worker runs refresh as agent `bank`, NOT as `ann`.
    assert_eq!(payment_worker::check_invites(&db.state).await.unwrap(), 1);
    let got = commit(&db.state, &ann, "vendor.get", json!({ "vendor_id": v3 }))
        .await
        .unwrap();
    let p3 = got["result"]["payees"][0]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(got["result"]["payees"][0]["proposed_by"], "bank");
    assert_eq!(got["result"]["payees"][0]["origin"], "ann");
    assert_eq!(got["result"]["payees"][0]["can_accept"], false);

    // Ann sent the invite, so Ann is refused even though `bank` created the proposal row.
    let err = commit(
        &db.state,
        &ann,
        "vendor.accept_payee",
        json!({ "proposal_id": p3 }),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, CommandError::Forbidden(_)), "{err:?}");
    let ok = commit(
        &db.state,
        &bob,
        "vendor.accept_payee",
        json!({ "proposal_id": p3 }),
    )
    .await
    .unwrap();
    assert_eq!(ok["result"]["sole_approver"], false);
    assert_eq!(ok["result"]["payees"][0]["status"], "active");

    // 4. Invitation with uncertain delivery, recovered by Bob: origin is still Ann (the inviter).
    let v4 = vendor(&db.state, &ann, "Recovered Invite Co").await;
    fake.0.lock().unwrap().invite_failure = Some(503);
    let unc = confirm(
        &db.state,
        &ann,
        "vendor.invite_payee",
        json!({ "vendor_id": v4, "email": "rec@example.com", "method": "ach" }),
    )
    .await
    .unwrap();
    let invite_id = unc["result"]["invite"]["id"].as_str().unwrap().to_owned();
    let merc_id = format!("invite-{}", fake.0.lock().unwrap().invite_posts.len());
    fake.complete_invite(&merc_id, KING);
    commit(
        &db.state,
        &bob,
        "vendor.refresh_payee_invite",
        json!({ "invite_id": invite_id, "mercury_invite_id": merc_id }),
    )
    .await
    .unwrap();
    let got4 = commit(&db.state, &ann, "vendor.get", json!({ "vendor_id": v4 }))
        .await
        .unwrap();
    let p4 = got4["result"]["payees"][0]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(got4["result"]["payees"][0]["origin"], "ann");
    assert_eq!(got4["result"]["payees"][0]["can_accept"], false);
    assert!(matches!(
        commit(
            &db.state,
            &ann,
            "vendor.accept_payee",
            json!({ "proposal_id": p4 })
        )
        .await,
        Err(CommandError::Forbidden(_))
    ));
    commit(
        &db.state,
        &bob,
        "vendor.accept_payee",
        json!({ "proposal_id": p4 }),
    )
    .await
    .unwrap();

    db.drop().await;
}

/// Sole approver, non-paying coworkers, live role changes after proposal,
/// agent proposals, agent/OAuth refusal, and declining by origin.
#[tokio::test]
async fn two_person_payee_sole_approver_role_changes_agents_and_decline() {
    let Some((db, _fake)) = db().await else {
        return;
    };
    connect(&db, "request").await;
    let ann = add_person(&db, "ann", &["admin"]).await;

    // 1. One person in the company: Ann accepts her own proposal as sole approver.
    let v1 = vendor(&db.state, &ann, "Solo Vendor").await;
    let p1 = confirm(
        &db.state,
        &ann,
        "vendor.create_recipient",
        recipient_input(&v1),
    )
    .await
    .unwrap()["result"]["proposal"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let view = commit(&db.state, &ann, "vendor.get", json!({ "vendor_id": v1 }))
        .await
        .unwrap();
    assert_eq!(view["result"]["payees"][0]["can_accept"], true);
    assert_eq!(view["result"]["payees"][0]["sole_approver"], true);
    let accepted = commit(
        &db.state,
        &ann,
        "vendor.accept_payee",
        json!({ "proposal_id": p1 }),
    )
    .await
    .unwrap();
    assert_eq!(accepted["result"]["sole_approver"], true);
    assert_eq!(accepted["result"]["payees"][0]["status"], "active");
    let ev = last_event_payload(&db, "vendor.payee_accepted").await;
    assert_eq!(ev["sole_approver"], true);

    // 2. Second person is AP clerk only: Ann is still the sole approver.
    let clerk = add_person(&db, "carol", &["ap_clerk"]).await;
    let v2 = vendor(&db.state, &ann, "Clerk Coworker Co").await;
    let p2 = commit(
        &db.state,
        &ann,
        "vendor.propose_payee",
        json!({ "vendor_id": v2, "recipient_id": KING, "method": "ach" }),
    )
    .await
    .unwrap()["result"]["proposal"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let clerk_view = commit(&db.state, &clerk, "vendor.get", json!({ "vendor_id": v2 }))
        .await
        .unwrap();
    assert_eq!(clerk_view["result"]["payees"][0]["can_accept"], false);
    let ok = commit(
        &db.state,
        &ann,
        "vendor.accept_payee",
        json!({ "proposal_id": p2 }),
    )
    .await
    .unwrap();
    assert_eq!(ok["result"]["sole_approver"], true);

    // 3. Carol gains payment_releaser AFTER Ann proposes: Ann is now refused.
    let v3 = vendor(&db.state, &ann, "Role Change Co").await;
    let p3 = commit(
        &db.state,
        &ann,
        "vendor.propose_payee",
        json!({ "vendor_id": v3, "recipient_id": KING, "method": "ach" }),
    )
    .await
    .unwrap()["result"]["proposal"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    commit(
        &db.state,
        &ann,
        "person.set_roles",
        json!({ "actor": "carol", "roles": ["ap_clerk", "payment_releaser"] }),
    )
    .await
    .unwrap();
    assert!(matches!(
        commit(
            &db.state,
            &ann,
            "vendor.accept_payee",
            json!({ "proposal_id": p3 })
        )
        .await,
        Err(CommandError::Forbidden(_))
    ));

    // Carol loses payment_releaser after the proposal: Ann can now accept as sole approver.
    commit(
        &db.state,
        &ann,
        "person.set_roles",
        json!({ "actor": "carol", "roles": ["ap_clerk"] }),
    )
    .await
    .unwrap();
    let ok = commit(
        &db.state,
        &ann,
        "vendor.accept_payee",
        json!({ "proposal_id": p3 }),
    )
    .await
    .unwrap();
    assert_eq!(ok["result"]["sole_approver"], true);

    // 4. Add Dave as payment_releaser, then remove Dave after proposal: Ann can accept.
    let _dave = add_person(&db, "dave", &["payment_releaser"]).await;
    let v4 = vendor(&db.state, &ann, "Removed Coworker Co").await;
    let p4 = commit(
        &db.state,
        &ann,
        "vendor.propose_payee",
        json!({ "vendor_id": v4, "recipient_id": KING, "method": "ach" }),
    )
    .await
    .unwrap()["result"]["proposal"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(matches!(
        commit(
            &db.state,
            &ann,
            "vendor.accept_payee",
            json!({ "proposal_id": p4 })
        )
        .await,
        Err(CommandError::Forbidden(_))
    ));
    commit(&db.state, &ann, "person.remove", json!({ "actor": "dave" }))
        .await
        .unwrap();
    let ok = commit(
        &db.state,
        &ann,
        "vendor.accept_payee",
        json!({ "proposal_id": p4 }),
    )
    .await
    .unwrap();
    assert_eq!(ok["result"]["sole_approver"], true);

    // 5. Proposal from an agent: any permitted person accepts it (`sole_approver: false`),
    //    while neither an agent key nor an OAuth agent connection may accept.
    let _erin = add_person(&db, "erin", &["payment_releaser"]).await;
    let v5 = vendor(&db.state, &ann, "Agent Proposed Co").await;
    let p5 = commit(
        &db.state,
        &agent("claude-ap"),
        "vendor.propose_payee",
        json!({ "vendor_id": v5, "recipient_id": KING, "method": "ach" }),
    )
    .await
    .unwrap()["result"]["proposal"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(matches!(
        commit(
            &db.state,
            &agent("claude-ap"),
            "vendor.accept_payee",
            json!({ "proposal_id": p5 })
        )
        .await,
        Err(CommandError::PersonOnly("vendor.accept_payee"))
    ));
    let oauth_agent = payvy_server::Actor::connection(
        payvy_store::DEFAULT_ORG,
        uuid::Uuid::new_v4(),
        "claude-oauth",
        vec!["read".into(), "prepare".into()],
    );
    assert!(matches!(
        commit(
            &db.state,
            &oauth_agent,
            "vendor.accept_payee",
            json!({ "proposal_id": p5 })
        )
        .await,
        Err(CommandError::PersonOnly("vendor.accept_payee"))
    ));
    let ok = commit(
        &db.state,
        &ann,
        "vendor.accept_payee",
        json!({ "proposal_id": p5 }),
    )
    .await
    .unwrap();
    assert_eq!(ok["result"]["sole_approver"], false);
    assert_eq!(ok["result"]["payees"][0]["status"], "active");

    // 6. Declining by the origin still works even when another person can accept.
    let v6 = vendor(&db.state, &ann, "Declined By Origin Co").await;
    let p6 = commit(
        &db.state,
        &ann,
        "vendor.propose_payee",
        json!({ "vendor_id": v6, "recipient_id": KING, "method": "ach" }),
    )
    .await
    .unwrap()["result"]["proposal"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let declined = commit(
        &db.state,
        &ann,
        "vendor.decline_payee",
        json!({ "proposal_id": p6, "reason": "wrong recipient" }),
    )
    .await
    .unwrap();
    assert!(declined["result"]["payees"].as_array().unwrap().is_empty());

    db.drop().await;
}
