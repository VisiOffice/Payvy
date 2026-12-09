//! Paying several bills to one vendor as one payment, against the same
//! fake Mercury as tests/payments.rs.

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
use uuid::Uuid;

mod common;
use common::{TestDb, agent, commit, confirm, person, set_workflow, vendor};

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
    /// How many times a transaction was read back.
    transaction_gets: usize,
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
    f.0.lock().unwrap().transaction_gets += 1;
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

async fn bill_n(db: &TestDb, v: &str, number: &str, cents: i64) -> String {
    common::bill(&db.state, &agent("claude-ap"), v, number, cents).await
}

async fn together(db: &TestDb, ids: &[String]) -> Result<Value, CommandError> {
    confirm(
        &db.state,
        &person("robert"),
        "bill.release_together",
        json!({ "bill_ids": ids }),
    )
    .await
}

/// Three bills, one bank payment for the sum; when the bank says sent,
/// all three are paid with the same transaction id, and one group
/// remittance is queued.
#[tokio::test]
async fn three_bills_one_payment_paid_together() {
    let Some((db, fake)) = db().await else { return };
    connect(&db, "direct").await;
    commit(
        &db.state,
        &person("robert"),
        "remittance.configure",
        json!({ "enabled": true }),
    )
    .await
    .unwrap();
    let v = king_vendor(&db).await;
    commit(
        &db.state,
        &person("robert"),
        "vendor.set_remittance_email",
        json!({ "vendor_id": v, "email": "ar@king.example" }),
    )
    .await
    .unwrap();
    let b1 = bill_n(&db, &v, "T-1", 10_000).await;
    let b2 = bill_n(&db, &v, "T-2", 20_000).await;
    let b3 = bill_n(&db, &v, "T-3", 30_000).await;

    let out = together(&db, &[b1.clone(), b2.clone(), b3.clone()])
        .await
        .unwrap();
    let group_id = out["result"]["group"]["id"].as_str().unwrap().to_owned();
    assert_eq!(out["result"]["payment"]["amount_cents"], 60_000);
    assert_eq!(out["result"]["bills"].as_array().unwrap().len(), 3);

    // The bank got exactly one payment, for the total, under a group key.
    let posts = fake.posts();
    assert_eq!(posts.len(), 1);
    assert_eq!(posts[0]["amount"], 600.0);
    assert!(
        posts[0]["idempotencyKey"]
            .as_str()
            .unwrap()
            .starts_with("payvy-together-")
    );
    assert_eq!(posts[0]["note"], format!("Payvy payment group {group_id}"));

    // Three member rows share the group; amounts sum to the total.
    let mut member_sum = 0;
    for b in [&b1, &b2, &b3] {
        let got = get_bill(&db, b).await;
        assert_eq!(got["payments"][0]["group_id"], group_id.as_str());
        assert!(!got["bill"]["released_at"].is_null());
        member_sum += got["payments"][0]["amount_cents"].as_i64().unwrap();
        assert_eq!(got["group"]["total_cents"], 60_000);
        assert_eq!(got["group"]["bills"].as_array().unwrap().len(), 3);
    }
    assert_eq!(member_sum, 60_000);

    // The bank says sent: all three paid, same transaction id.
    fake.set_transaction("txn-1", "sent");
    let member = get_bill(&db, &b1).await["payments"][0]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    commit(
        &db.state,
        &person("robert"),
        "payment.refresh",
        json!({ "payment_id": member }),
    )
    .await
    .unwrap();
    for b in [&b1, &b2, &b3] {
        let got = get_bill(&db, b).await;
        assert_eq!(got["bill"]["state"], "paid");
        assert_eq!(got["bill"]["paid_reference"], "txn-1");
        let paid: Vec<_> = got["history"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e["kind"] == "bill.paid")
            .collect();
        assert_eq!(paid.len(), 1);
        assert_eq!(paid[0]["payload"]["group_id"], group_id.as_str());
    }
    // One remittance for the group, listing all three invoices; every
    // bill in the group shows that same one.
    let mut ids = std::collections::HashSet::new();
    for b in [&b1, &b2, &b3] {
        let r = commit(
            &db.state,
            &person("robert"),
            "remittance.list",
            json!({ "bill_id": b }),
        )
        .await
        .unwrap();
        let list = r["result"]["remittances"].as_array().unwrap().clone();
        assert_eq!(list.len(), 1, "bill {b}");
        ids.insert(list[0]["id"].as_str().unwrap().to_owned());
    }
    assert_eq!(ids.len(), 1);
    db.drop().await;
}

/// Two bills of the same amount go as one payment for double.
#[tokio::test]
async fn two_equal_bills_one_payment_for_double() {
    let Some((db, fake)) = db().await else { return };
    connect(&db, "direct").await;
    let v = king_vendor(&db).await;
    let b1 = bill_n(&db, &v, "T-10", 45_900).await;
    let b2 = bill_n(&db, &v, "T-11", 45_900).await;
    together(&db, &[b1, b2]).await.unwrap();
    let posts = fake.posts();
    assert_eq!(posts.len(), 1);
    assert_eq!(posts[0]["amount"], 918.0);
    db.drop().await;
}

/// A disputed bill contributes its payable amount, not its invoiced one.
#[tokio::test]
async fn a_disputed_bill_contributes_its_payable_amount() {
    let Some((db, fake)) = db().await else { return };
    connect(&db, "direct").await;
    let v = king_vendor(&db).await;
    let b1 = bill_n(&db, &v, "T-20", 10_000).await;
    let b2 = bill_n(&db, &v, "T-21", 10_000).await;
    // Alice disputes $40 of b2; Robert (not the opener) releases.
    commit(&db.state, &person("alice"), "person.add",
        json!({ "email": "alice@example.com", "name": "Alice", "actor": "alice", "roles": ["admin"] })).await.unwrap();
    let d = commit(
        &db.state,
        &person("alice"),
        "bill.dispute",
        json!({ "bill_id": b2, "disputed_cents": 4_000, "reason": "short delivery" }),
    )
    .await
    .unwrap();
    let _ = d;
    let out = together(&db, &[b1, b2]).await.unwrap();
    assert_eq!(out["result"]["payment"]["amount_cents"], 16_000);
    assert_eq!(fake.posts()[0]["amount"], 160.0);
    db.drop().await;
}

/// An unclear answer: the group is resent with the same key and the
/// bank ends with one payment.
#[tokio::test]
async fn an_unclear_answer_resends_the_group_with_the_same_key() {
    let Some((db, fake)) = db().await else { return };
    connect(&db, "direct").await;
    let v = king_vendor(&db).await;
    let b1 = bill_n(&db, &v, "T-30", 10_000).await;
    let b2 = bill_n(&db, &v, "T-31", 20_000).await;
    fake.fail_next(500, "lost", true);
    together(&db, &[b1.clone(), b2.clone()]).await.unwrap();
    let got = get_bill(&db, &b1).await;
    assert_eq!(got["payments"][0]["status"], "submitting");
    let member = got["payments"][0]["id"].as_str().unwrap().to_owned();

    commit(
        &db.state,
        &person("robert"),
        "payment.refresh",
        json!({ "payment_id": member }),
    )
    .await
    .unwrap();
    let posts = fake.posts();
    assert_eq!(posts.len(), 2);
    assert_eq!(posts[0]["idempotencyKey"], posts[1]["idempotencyKey"]);
    assert_eq!(get_bill(&db, &b1).await["payments"][0]["status"], "pending");
    db.drop().await;
}

/// Failed: every bill goes back to waiting; a new attempt uses a new
/// key; afterwards one bill can be released alone. Returned: reopens.
#[tokio::test]
async fn failed_then_returned_group_reopens_every_bill() {
    let Some((db, fake)) = db().await else { return };
    connect(&db, "direct").await;
    let v = king_vendor(&db).await;
    let b1 = bill_n(&db, &v, "T-40", 10_000).await;
    let b2 = bill_n(&db, &v, "T-41", 20_000).await;

    fake.fail_next(400, "recipient rejected", false);
    together(&db, &[b1.clone(), b2.clone()]).await.unwrap();
    for b in [&b1, &b2] {
        let got = get_bill(&db, b).await;
        assert_eq!(got["payments"][0]["status"], "failed");
        assert_eq!(got["bill"]["released_at"], json!(null));
    }
    let first_key = fake.posts()[0]["idempotencyKey"].clone();

    // A new attempt: a new key, one payment.
    together(&db, &[b1.clone(), b2.clone()]).await.unwrap();
    let posts = fake.posts();
    assert_eq!(posts.len(), 2);
    assert_ne!(posts[1]["idempotencyKey"], first_key);

    // Sent, then returned: both reopen.
    let txn = get_bill(&db, &b1).await["payments"][0]["transaction_id"]
        .as_str()
        .unwrap()
        .to_owned();
    fake.set_transaction(&txn, "sent");
    let member = get_bill(&db, &b1).await["payments"][0]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    commit(
        &db.state,
        &person("robert"),
        "payment.refresh",
        json!({ "payment_id": member }),
    )
    .await
    .unwrap();
    assert_eq!(get_bill(&db, &b1).await["bill"]["state"], "paid");
    fake.set_transaction(&txn, "reversed");
    commit(
        &db.state,
        &person("robert"),
        "payment.refresh",
        json!({ "payment_id": member }),
    )
    .await
    .unwrap();
    for b in [&b1, &b2] {
        assert_eq!(get_bill(&db, b).await["bill"]["state"], "open");
    }

    // One of them alone afterwards works.
    release(&db, &b1).await;
    assert_eq!(fake.posts().len(), 3);
    db.drop().await;
}

/// A closed request with no transaction is found by the group's note,
/// recipient and total.
#[tokio::test]
async fn a_closed_group_request_is_found_by_its_note_and_total() {
    let Some((db, fake)) = db().await else { return };
    connect(&db, "request").await;
    let v = king_vendor(&db).await;
    let b1 = bill_n(&db, &v, "T-50", 10_000).await;
    let b2 = bill_n(&db, &v, "T-51", 20_000).await;
    together(&db, &[b1.clone(), b2.clone()]).await.unwrap();
    let group_id = get_bill(&db, &b1).await["payments"][0]["group_id"]
        .as_str()
        .unwrap()
        .to_owned();
    fake.set_request("req-1", "cancelled");
    fake.sent_directly(
        "txn-real",
        &format!("Payvy payment group {group_id}"),
        KING,
        -300.0,
    );
    assert_eq!(check(&db).await, 1);
    for b in [&b1, &b2] {
        let got = get_bill(&db, b).await;
        assert_eq!(got["payments"][0]["status"], "sent");
        assert_eq!(got["payments"][0]["transaction_id"], "txn-real");
        assert_eq!(got["bill"]["state"], "paid");
    }
    db.drop().await;
}

/// payment.recheck on one member rechecks the group.
#[tokio::test]
async fn recheck_on_a_member_rechecks_the_group() {
    let Some((db, fake)) = db().await else { return };
    connect(&db, "request").await;
    let v = king_vendor(&db).await;
    let b1 = bill_n(&db, &v, "T-60", 10_000).await;
    let b2 = bill_n(&db, &v, "T-61", 20_000).await;
    together(&db, &[b1.clone(), b2.clone()]).await.unwrap();
    let member = get_bill(&db, &b2).await["payments"][0]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let group_id = get_bill(&db, &b2).await["payments"][0]["group_id"]
        .as_str()
        .unwrap()
        .to_owned();

    fake.set_request("req-1", "cancelled");
    assert_eq!(check(&db).await, 1);
    assert_eq!(
        get_bill(&db, &b1).await["payments"][0]["status"],
        "cancelled"
    );

    fake.sent_directly(
        "txn-late",
        &format!("Payvy payment group {group_id}"),
        KING,
        -300.0,
    );
    let r = commit(
        &db.state,
        &person("robert"),
        "payment.recheck",
        json!({ "payment_id": member }),
    )
    .await
    .unwrap();
    assert_eq!(r["result"]["payment"]["status"], "sent");
    assert_eq!(r["result"]["group"]["status"], "sent");
    for b in [&b1, &b2] {
        assert_eq!(get_bill(&db, b).await["bill"]["state"], "paid");
    }
    db.drop().await;
}

/// All-or-nothing refusals: nothing is released and the bank gets
/// nothing, whatever the reason.
#[tokio::test]
async fn refusals_change_nothing() {
    let Some((db, fake)) = db().await else { return };
    connect(&db, "direct").await;
    let v = king_vendor(&db).await;
    let other = vendor(&db.state, &person("robert"), "Other Vendor").await;
    let b1 = bill_n(&db, &v, "T-70", 10_000).await;
    let b2 = bill_n(&db, &v, "T-71", 20_000).await;
    let bx = bill_n(&db, &other, "T-72", 5_000).await;

    // One bill, duplicates, two vendors, unknown bill, an agent.
    for (ids, why) in [
        (vec![b1.clone()], "one bill"),
        (vec![b1.clone(), b1.clone()], "duplicate"),
        (vec![b1.clone(), bx.clone()], "two vendors"),
    ] {
        assert!(together(&db, &ids).await.is_err(), "{why}");
    }
    let e = together(&db, &[b1.clone(), Uuid::new_v4().to_string()])
        .await
        .unwrap_err();
    assert!(matches!(e, CommandError::NotFound(_)), "{e}");
    let e = confirm(
        &db.state,
        &agent("claude-ap"),
        "bill.release_together",
        json!({ "bill_ids": [b1, b2] }),
    )
    .await
    .unwrap_err();
    assert!(matches!(e, CommandError::PersonOnly(_)), "{e}");

    // 51 bills.
    let mut many: Vec<String> = Vec::new();
    for i in 0..51 {
        many.push(bill_n(&db, &v, &format!("T-8{i:02}"), 1_000).await);
    }
    let e = together(&db, &many).await.unwrap_err();
    assert!(matches!(e, CommandError::Invalid(_)), "{e}");

    // A bill not at its pay step (already paid alone first).
    release(&db, &b1).await;
    fake.set_transaction("txn-1", "sent");
    let member = get_bill(&db, &b1).await["payments"][0]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    commit(
        &db.state,
        &person("robert"),
        "payment.refresh",
        json!({ "payment_id": member }),
    )
    .await
    .unwrap();
    assert!(together(&db, &[b1.clone(), b2.clone()]).await.is_err());

    // Only the one single payment ever reached the bank.
    assert_eq!(fake.posts().len(), 1);
    assert_eq!(get_bill(&db, &b2).await["bill"]["released_at"], json!(null));
    db.drop().await;
}

/// Token: a preview's token commits the same set reordered, not a
/// different set, and not twice. Preview itself sends nothing.
#[tokio::test]
async fn the_token_binds_the_set_not_the_order() {
    let Some((db, fake)) = db().await else { return };
    connect(&db, "direct").await;
    let v = king_vendor(&db).await;
    let b1 = bill_n(&db, &v, "T-90", 10_000).await;
    let b2 = bill_n(&db, &v, "T-91", 20_000).await;
    let b3 = bill_n(&db, &v, "T-92", 30_000).await;
    let robert = person("robert");

    let preview = payvy_server::commands::run(
        &db.state,
        &robert,
        "bill.release_together",
        json!({ "bill_ids": [b1, b2] }),
        payvy_server::commands::Mode::Preview,
    )
    .await
    .unwrap();
    assert_eq!(preview["result"]["payment"]["amount_cents"], 30_000);
    assert!(fake.posts().is_empty());
    assert_eq!(get_bill(&db, &b1).await["bill"]["released_at"], json!(null));
    let token = preview["confirm_token"].as_str().unwrap().to_owned();

    // A different set with this token: refused.
    let e = payvy_server::commands::run(
        &db.state,
        &robert,
        "bill.release_together",
        json!({ "bill_ids": [b1, b3] }),
        payvy_server::commands::Mode::Commit {
            confirm_token: Some(token.clone()),
        },
    )
    .await
    .unwrap_err();
    assert!(matches!(e, CommandError::BadToken(_)), "{e}");

    // The same set, reordered: commits.
    payvy_server::commands::run(
        &db.state,
        &robert,
        "bill.release_together",
        json!({ "bill_ids": [b2, b1] }),
        payvy_server::commands::Mode::Commit {
            confirm_token: Some(token.clone()),
        },
    )
    .await
    .unwrap();
    assert_eq!(fake.posts().len(), 1);

    // The token is single-use.
    let e = payvy_server::commands::run(
        &db.state,
        &robert,
        "bill.release_together",
        json!({ "bill_ids": [b1, b2] }),
        payvy_server::commands::Mode::Commit {
            confirm_token: Some(token),
        },
    )
    .await
    .unwrap_err();
    assert!(matches!(e, CommandError::BadToken(_)), "{e}");
    db.drop().await;
}

/// bill.auto_pay still sends one payment per bill.
#[tokio::test]
async fn auto_pay_still_pays_one_per_bill() {
    let Some((db, fake)) = db().await else { return };
    connect(&db, "direct").await;
    let v = king_vendor(&db).await;
    // Switch this vendor to an automatic pay step.
    set_workflow(
        &db.state,
        &person("robert"),
        Some(&v),
        json!([{ "id": "pay", "type": "pay", "release": "auto" }]),
    )
    .await;
    let b1 = bill_n(&db, &v, "T-95", 10_000).await;
    let b2 = bill_n(&db, &v, "T-96", 20_000).await;
    commit(
        &db.state,
        &agent("workflow"),
        "bill.auto_pay",
        json!({ "bill_id": b1 }),
    )
    .await
    .unwrap();
    commit(
        &db.state,
        &agent("workflow"),
        "bill.auto_pay",
        json!({ "bill_id": b2 }),
    )
    .await
    .unwrap();
    let posts = fake.posts();
    assert_eq!(posts.len(), 2);
    assert!(posts.iter().all(|p| {
        p["idempotencyKey"].as_str().unwrap().starts_with("payvy-")
            && !p["idempotencyKey"]
                .as_str()
                .unwrap()
                .starts_with("payvy-together-")
    }));
    db.drop().await;
}

/// Two overlapping calls sharing one bill: exactly one succeeds, the
/// bank receives one payment, in the style of tests/release_race.rs.
#[tokio::test]
async fn two_overlapping_calls_sharing_a_bill() {
    use payvy_store::purchase_orders as po_store;
    let Some((db, fake)) = db().await else { return };
    connect(&db, "direct").await;
    let v = king_vendor(&db).await;
    let b1 = bill_n(&db, &v, "T-100", 10_000).await;
    let b2 = bill_n(&db, &v, "T-101", 20_000).await;
    let b3 = bill_n(&db, &v, "T-102", 30_000).await;

    // Hold the advisory lock both calls take first; both must wait.
    let mut hold = db
        .state
        .store
        .begin(payvy_store::DEFAULT_ORG)
        .await
        .unwrap();
    po_store::lock_outside_payments(&mut hold, payvy_store::DEFAULT_ORG)
        .await
        .unwrap();
    let s1 = db.state.clone();
    let (x, y) = (b1.clone(), b2.clone());
    let mut first = tokio::spawn(async move {
        confirm(
            &s1,
            &person("robert"),
            "bill.release_together",
            json!({ "bill_ids": [x, y] }),
        )
        .await
    });
    let s2 = db.state.clone();
    let (y, z) = (b2.clone(), b3.clone());
    let mut second = tokio::spawn(async move {
        confirm(
            &s2,
            &person("robert"),
            "bill.release_together",
            json!({ "bill_ids": [y, z] }),
        )
        .await
    });
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(400), &mut first)
            .await
            .is_err()
    );
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(200), &mut second)
            .await
            .is_err()
    );
    hold.commit().await.unwrap();

    let r1 = first.await.unwrap();
    let r2 = second.await.unwrap();
    assert!(r1.is_ok() ^ r2.is_ok(), "exactly one wins: {r1:?} {r2:?}");
    // The winner sent one grouped payment; no second bank call.
    assert_eq!(fake.posts().len(), 1);
    db.drop().await;
}

/// A bill with a live payment, and a hosted company without the
/// payments entitlement, are refused.
#[tokio::test]
async fn live_payment_and_hosted_entitlement_refuse() {
    let Some((db, fake)) = db().await else { return };
    connect(&db, "direct").await;
    let v = king_vendor(&db).await;
    let b1 = bill_n(&db, &v, "T-110", 10_000).await;
    let b2 = bill_n(&db, &v, "T-111", 20_000).await;

    release(&db, &b1).await; // live (pending) payment on b1
    let e = together(&db, &[b1.clone(), b2.clone()]).await.unwrap_err();
    assert!(matches!(e, CommandError::Conflict(_)), "{e}");
    // The shared pay-step check refuses it: a bill with a live payment
    // is already released, so it isn't at its pay step.
    assert!(e.to_string().contains("isn't at its pay step"), "{e}");

    let hosted = db
        .state
        .clone()
        .with_operator_key("test-operator-key-0123456789abcdef")
        .hosted();
    let e = confirm(
        &hosted,
        &person("robert"),
        "bill.release_together",
        json!({ "bill_ids": [b1, b2] }),
    )
    .await
    .unwrap_err();
    assert!(matches!(e, CommandError::NotEntitled(_)), "{e}");
    assert_eq!(fake.posts().len(), 1);
    db.drop().await;
}

/// payment.list shows a grouped payment once, with its bills.
#[tokio::test]
async fn payment_list_shows_a_group_once() {
    let Some((db, _fake)) = db().await else {
        return;
    };
    connect(&db, "direct").await;
    let v = king_vendor(&db).await;
    let b1 = bill_n(&db, &v, "T-120", 10_000).await;
    let b2 = bill_n(&db, &v, "T-121", 20_000).await;
    let out = together(&db, &[b1, b2]).await.unwrap();
    let group_id = out["result"]["group"]["id"].as_str().unwrap().to_owned();
    let list = commit(&db.state, &person("robert"), "payment.list", json!({}))
        .await
        .unwrap();
    let grouped: Vec<_> = list["result"]["payments"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|p| p["group_id"] == group_id)
        .collect();
    assert_eq!(grouped.len(), 1);
    assert_eq!(grouped[0]["amount_cents"], 30_000);
    assert_eq!(grouped[0]["bills"].as_array().unwrap().len(), 2);
    db.drop().await;
}

/// No payee, the dispute's opener, and a person without the release
/// permission are each refused, naming the bill or the role.
#[tokio::test]
async fn no_payee_opener_and_permission_refuse() {
    let Some((db, fake)) = db().await else { return };
    connect(&db, "direct").await;

    // No accepted payee for this vendor.
    let v0 = vendor(&db.state, &person("robert"), "No Payee Vendor").await;
    set_workflow(
        &db.state,
        &person("robert"),
        Some(&v0),
        json!([{ "id": "pay", "type": "pay", "release": "manual" }]),
    )
    .await;
    let x1 = bill_n(&db, &v0, "T-130", 1_000).await;
    let x2 = bill_n(&db, &v0, "T-131", 1_000).await;
    let e = together(&db, &[x1, x2]).await.unwrap_err();
    assert!(matches!(e, CommandError::Conflict(_)), "{e}");
    assert!(e.to_string().contains("No Payee Vendor"), "{e}");

    // Whoever opened the dispute doesn't release, together either.
    let v = king_vendor(&db).await;
    let b1 = bill_n(&db, &v, "T-132", 10_000).await;
    let b2 = bill_n(&db, &v, "T-133", 10_000).await;
    commit(
        &db.state,
        &person("robert"),
        "bill.dispute",
        json!({ "bill_id": b1, "disputed_cents": 1_000, "reason": "checking" }),
    )
    .await
    .unwrap();
    let e = together(&db, &[b1, b2]).await.unwrap_err();
    assert!(matches!(e, CommandError::Forbidden(_)), "{e}");

    // A person without the Pay permission never gets in.
    commit(&db.state, &person("robert"), "person.add",
        json!({ "email": "clerk@example.com", "name": "Clerk", "actor": "clerk", "roles": ["ap_clerk"] })).await.unwrap();
    let v2 = king_vendor(&db).await;
    let c1 = bill_n(&db, &v2, "T-134", 1_000).await;
    let c2 = bill_n(&db, &v2, "T-135", 1_000).await;
    let clerk = payvy_server::Actor::person(payvy_store::DEFAULT_ORG, "clerk");
    let e = confirm(
        &db.state,
        &clerk,
        "bill.release_together",
        json!({ "bill_ids": [c1, c2] }),
    )
    .await
    .unwrap_err();
    assert!(matches!(e, CommandError::Forbidden(_)), "{e}");
    assert!(fake.posts().is_empty());
    db.drop().await;
}

/// The checker asks the bank once for a group, not once per bill.
#[tokio::test]
async fn the_checker_asks_once_per_group() {
    let Some((db, fake)) = db().await else { return };
    connect(&db, "direct").await;
    commit(
        &db.state,
        &person("robert"),
        "remittance.configure",
        json!({ "enabled": true }),
    )
    .await
    .unwrap();
    let v = king_vendor(&db).await;
    commit(
        &db.state,
        &person("robert"),
        "vendor.set_remittance_email",
        json!({ "vendor_id": v, "email": "ar@king.example" }),
    )
    .await
    .unwrap();
    let b1 = bill_n(&db, &v, "T-51", 10_000).await;
    let b2 = bill_n(&db, &v, "T-52", 20_000).await;
    let b3 = bill_n(&db, &v, "T-53", 30_000).await;
    together(&db, &[b1.clone(), b2.clone(), b3.clone()])
        .await
        .unwrap();

    // Still on its way: one pass of the checker reads the bank once.
    let before = fake.0.lock().unwrap().transaction_gets;
    check(&db).await;
    assert_eq!(fake.0.lock().unwrap().transaction_gets, before + 1);
    // Sent: one more read settles all three bills.
    fake.set_transaction("txn-1", "sent");
    let before = fake.0.lock().unwrap().transaction_gets;
    assert_eq!(check(&db).await, 1);
    assert_eq!(fake.0.lock().unwrap().transaction_gets, before + 1);
    for b in [&b1, &b2, &b3] {
        assert_eq!(get_bill(&db, b).await["bill"]["state"], "paid");
    }
    db.drop().await;
}
