//! Remittance emails to vendors, through commands only: one per payment
//! however it was made, only after the payment is made, with a person's
//! opt-out honoured whenever the payment settles. Fake bank, memory mailer.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axum::Json;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use payvy_server::auth::Auth;
use payvy_server::commands::{CommandError, Mode};
use payvy_server::mailer::{Mail, Mailer};
use payvy_server::secrets::Sealer;
use payvy_server::{Actor, Bank, notification_worker, payment_worker};
use serde_json::{Value, json};
use uuid::Uuid;

mod common;
use common::{TestDb, agent, bill, commit, confirm, person, set_workflow, vendor};

const TOKEN: &str = "secret-token:acme_sandbox_good";
const ACCOUNT: &str = "acc-ops";
const RECIPIENT: &str = "rcp-acme";
const CARD: &str = "card-bins";

// ── Fake Mercury ────────────────────────────────────────────────────────────

#[derive(Default)]
struct Bank0 {
    transactions: HashMap<String, Value>,
    charges: Vec<Value>,
    next: usize,
}

#[derive(Clone, Default)]
struct Fake(Arc<Mutex<Bank0>>);

impl Fake {
    fn set_status(&self, id: &str, status: &str) {
        self.0.lock().unwrap().transactions.get_mut(id).unwrap()["status"] = json!(status);
    }
    fn charge(&self, id: &str, dollars: f64) {
        self.0.lock().unwrap().charges.push(json!({
            "id": id, "cardId": CARD, "amount": -dollars, "status": "sent",
            "kind": "creditCardTransaction", "counterpartyName": "ACME SUPPLY",
            "createdAt": "2027-01-16T00:00:00Z", "postedAt": "2027-01-16T00:00:00Z",
        }));
    }
}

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
fn recipient() -> Value {
    json!({ "id": RECIPIENT, "name": "Acme Supply", "status": "active", "emails": ["ar@acme.example"],
            "electronicRoutingInfo": { "accountNumber": "000123456789", "routingNumber": "121000248" } })
}

async fn accounts(h: HeaderMap) -> Reply {
    if !authed(&h) {
        return unauthorized();
    }
    (
        StatusCode::OK,
        Json(json!({ "accounts": [
        { "id": ACCOUNT, "name": "Ops Checking ••1234", "status": "active", "availableBalance": 52000.5 }
    ] })),
    )
}
async fn recipients(h: HeaderMap) -> Reply {
    if !authed(&h) {
        return unauthorized();
    }
    (
        StatusCode::OK,
        Json(json!({ "recipients": [recipient()], "page": {} })),
    )
}
async fn get_recipient(h: HeaderMap, Path(id): Path<String>) -> Reply {
    if !authed(&h) {
        return unauthorized();
    }
    if id == RECIPIENT {
        (StatusCode::OK, Json(recipient()))
    } else {
        (StatusCode::NOT_FOUND, Json(json!({})))
    }
}
async fn send(State(f): State<Fake>, h: HeaderMap, Json(body): Json<Value>) -> Reply {
    if !authed(&h) {
        return unauthorized();
    }
    let mut b = f.0.lock().unwrap();
    b.next += 1;
    let id = format!("txn-{}", b.next);
    let txn = json!({ "id": id, "status": "pending", "amount": body["amount"],
                      "counterpartyId": body["recipientId"], "createdAt": "2027-01-15T00:00:00Z" });
    b.transactions.insert(id, txn.clone());
    (StatusCode::OK, Json(txn))
}
async fn request_send(State(f): State<Fake>, h: HeaderMap, Json(body): Json<Value>) -> Reply {
    if !authed(&h) {
        return unauthorized();
    }
    let mut b = f.0.lock().unwrap();
    b.next += 1;
    let id = format!("req-{}", b.next);
    b.transactions.insert(
        id.clone(),
        json!({ "requestId": id, "status": "pendingApproval", "amount": body["amount"] }),
    );
    (
        StatusCode::OK,
        Json(json!({ "requestId": id, "status": "pendingApproval" })),
    )
}
async fn get_request(State(f): State<Fake>, Path(id): Path<String>) -> Reply {
    match f.0.lock().unwrap().transactions.get(&id) {
        Some(t) => (StatusCode::OK, Json(t.clone())),
        None => (StatusCode::NOT_FOUND, Json(json!({}))),
    }
}
async fn get_transaction(State(f): State<Fake>, Path((_, id)): Path<(String, String)>) -> Reply {
    match f.0.lock().unwrap().transactions.get(&id) {
        Some(t) => (StatusCode::OK, Json(t.clone())),
        None => (StatusCode::NOT_FOUND, Json(json!({}))),
    }
}
async fn cards(h: HeaderMap) -> Reply {
    if !authed(&h) {
        return unauthorized();
    }
    (
        StatusCode::OK,
        Json(json!({ "cards": [
        { "id": CARD, "lastFour": "4242", "nickname": "Bins", "nameOnCard": "Ops", "kind": "credit", "status": "active", "type": "virtual" }
    ], "page": {} })),
    )
}
async fn card_transactions(State(f): State<Fake>, h: HeaderMap) -> Reply {
    if !authed(&h) {
        return unauthorized();
    }
    (
        StatusCode::OK,
        Json(json!({ "transactions": f.0.lock().unwrap().charges, "page": {} })),
    )
}

// ── Setup ───────────────────────────────────────────────────────────────────

struct Setup {
    db: TestDb,
    fake: Fake,
    sent: Arc<Mutex<Vec<Mail>>>,
}

async fn setup() -> Option<Setup> {
    let mut db = TestDb::new().await?;
    let fake = Fake::default();
    let app = axum::Router::new()
        .route("/accounts", get(accounts))
        .route("/recipients", get(recipients))
        .route("/recipient/{id}", get(get_recipient))
        .route("/cards", get(cards))
        .route("/transactions", get(card_transactions))
        .route("/account/{account}/transactions", post(send))
        .route("/account/{account}/transaction/{id}", get(get_transaction))
        .route("/account/{account}/request-send-money", post(request_send))
        .route("/request-send-money/{id}", get(get_request))
        .route(
            "/webhooks",
            post(|Json(body): Json<Value>| async move {
                (
                    StatusCode::OK,
                    Json(json!({ "id": "wh-1", "secret": "whsec-acme", "url": body["url"] })),
                )
            }),
        )
        .with_state(fake.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let sent = Arc::new(Mutex::new(vec![]));
    db.state = db
        .state
        .clone()
        .with_bank(Bank {
            ramp: None,
            sealer: Sealer::from_hex(&"5a".repeat(32)).unwrap(),
            mercury_production: base.clone(),
            mercury_sandbox: base.clone(),
            rho_production: base.clone(),
            rho_sandbox: base,
            airwallex: payvy_server::AirwallexConfig::default(),
            webhook_base: None,
            outbound_ips: vec![],
        })
        .with_auth(Auth::new(
            "https://payvy.example",
            Mailer::Memory(sent.clone()),
        ));
    for (actor, roles) in [
        ("robert", json!(["admin"])),
        ("payer", json!(["payment_releaser"])),
        ("clerk", json!(["ap_clerk"])),
    ] {
        commit(&db.state, &person("admin"), "person.add",
               json!({ "email": format!("{actor}@example.com"), "name": actor, "actor": actor, "roles": roles })).await.unwrap();
    }
    Some(Setup { db, fake, sent })
}

async fn remit_on(db: &TestDb) {
    commit(
        &db.state,
        &person("robert"),
        "remittance.configure",
        json!({ "enabled": true, "reply_to": "ap@example.com" }),
    )
    .await
    .unwrap();
}

async fn acme(db: &TestDb, with_address: bool) -> String {
    let v = vendor(&db.state, &person("robert"), "Acme Supply").await;
    set_workflow(
        &db.state,
        &agent("setup"),
        Some(&v),
        json!([{ "id": "pay", "type": "pay", "release": "manual" }]),
    )
    .await;
    let p = commit(
        &db.state,
        &agent("setup"),
        "vendor.propose_payee",
        json!({ "vendor_id": v, "recipient_id": RECIPIENT, "method": "ach" }),
    )
    .await
    .unwrap();
    commit(
        &db.state,
        &person("robert"),
        "vendor.accept_payee",
        json!({ "proposal_id": p["result"]["proposal"]["id"] }),
    )
    .await
    .unwrap();
    if with_address {
        commit(
            &db.state,
            &person("robert"),
            "vendor.set_remittance_email",
            json!({ "vendor_id": v, "email": "ar@acme.example" }),
        )
        .await
        .unwrap();
    }
    v
}

async fn connect(db: &TestDb, mode: &str) {
    commit(
        &db.state,
        &person("robert"),
        "bank.connect",
        json!({ "provider": "mercury", "token": TOKEN, "mode": mode, "account_id": ACCOUNT }),
    )
    .await
    .unwrap();
}

async fn history(db: &TestDb, bill_id: &str) -> Vec<Value> {
    let out = commit(
        &db.state,
        &agent("reader"),
        "remittance.list",
        json!({ "bill_id": bill_id }),
    )
    .await
    .unwrap();
    out["result"]["remittances"].as_array().unwrap().clone()
}

async fn deliver_all(db: &TestDb) {
    notification_worker::tick(&db.state).await.unwrap();
}

fn mails(s: &Setup) -> Vec<Mail> {
    s.sent.lock().unwrap().clone()
}

#[tokio::test]
async fn a_sent_bank_payment_sends_one_remittance_and_replays_send_no_more() {
    let Some(s) = setup().await else { return };
    let db = &s.db;
    remit_on(db).await;
    connect(db, "direct").await;
    let v = acme(db, true).await;
    let b = bill(&db.state, &agent("setup"), &v, "INV-1", 45_900).await;

    // Preview sends and records nothing.
    payvy_server::commands::run(
        &db.state,
        &person("robert"),
        "bill.release",
        json!({ "bill_id": b }),
        Mode::Preview,
    )
    .await
    .unwrap();
    assert!(history(db, &b).await.is_empty());

    confirm(
        &db.state,
        &person("robert"),
        "bill.release",
        json!({ "bill_id": b }),
    )
    .await
    .unwrap();
    // Released, payment still pending at the bank: nothing yet.
    assert!(mails(&s).is_empty());
    assert!(history(db, &b).await.is_empty());

    s.fake.set_status("txn-1", "sent");
    db.advance(1);
    payment_worker::tick(&db.state).await.unwrap();
    assert!(
        mails(&s).is_empty(),
        "queued first; the email worker sends it"
    );
    assert_eq!(history(db, &b).await[0]["status"], "queued");

    deliver_all(db).await;
    let sent = mails(&s);
    assert_eq!(sent.len(), 1);
    let mail = &sent[0];
    assert_eq!(mail.to, "ar@acme.example");
    assert_eq!(mail.reply_to.as_deref(), Some("ap@example.com"));
    assert_eq!(mail.subject, "Payment from Default: invoice INV-1");
    assert!(
        mail.text.contains("$459.00") && mail.text.contains("ACH"),
        "{}",
        mail.text
    );
    assert!(
        mail.text.contains("Invoice INV-1"),
        "the memo on the bank transaction: {}",
        mail.text
    );
    assert!(
        !mail.text.contains("6789") && !mail.text.contains("1234"),
        "no account digits: {}",
        mail.text
    );
    assert!(!mail.text.contains("http"), "no links: {}", mail.text);
    assert_eq!(history(db, &b).await[0]["status"], "sent");

    // Replays: refresh the payment, tick both workers again.
    let payments = commit(&db.state, &agent("reader"), "payment.list", json!({}))
        .await
        .unwrap();
    let pid = payments["result"]["payments"][0]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    commit(
        &db.state,
        &agent("reader"),
        "payment.refresh",
        json!({ "payment_id": pid }),
    )
    .await
    .unwrap();
    payment_worker::tick(&db.state).await.unwrap();
    deliver_all(db).await;
    deliver_all(db).await;
    assert_eq!(mails(&s).len(), 1);
    s.db.drop().await;
}

#[tokio::test]
async fn waiting_for_approval_in_the_bank_sends_nothing() {
    let Some(s) = setup().await else { return };
    let db = &s.db;
    remit_on(db).await;
    connect(db, "request").await;
    let v = acme(db, true).await;
    let b = bill(&db.state, &agent("setup"), &v, "INV-2", 10_000).await;
    confirm(
        &db.state,
        &person("robert"),
        "bill.release",
        json!({ "bill_id": b }),
    )
    .await
    .unwrap();
    deliver_all(db).await;
    assert!(mails(&s).is_empty());
    assert!(history(db, &b).await.is_empty());
    s.db.drop().await;
}

#[tokio::test]
async fn not_sent_reasons_are_recorded() {
    let Some(s) = setup().await else { return };
    let db = &s.db;
    connect(db, "direct").await;
    // Company setting off (the default) and the vendor follows it:
    // nothing is written at all, no row and no event.
    let v = acme(db, true).await;
    let b = bill(&db.state, &agent("setup"), &v, "INV-3", 10_000).await;
    confirm(
        &db.state,
        &person("robert"),
        "bill.release",
        json!({ "bill_id": b }),
    )
    .await
    .unwrap();
    s.fake.set_status("txn-1", "sent");
    db.advance(1);
    payment_worker::tick(&db.state).await.unwrap();
    deliver_all(db).await;
    assert!(mails(&s).is_empty());
    assert!(history(db, &b).await.is_empty());
    let ev = commit(
        &db.state,
        &agent("reader"),
        "event.list",
        json!({ "entity_id": b, "kinds": ["remittance.queued", "remittance.not_sent"] }),
    )
    .await
    .unwrap();
    assert_eq!(ev["result"]["events"], json!([]));

    // Vendor never while the company is off: also nothing.
    commit(
        &db.state,
        &person("robert"),
        "vendor.set_remittance_mode",
        json!({ "vendor_id": v, "mode": "never" }),
    )
    .await
    .unwrap();
    let b_never = bill(&db.state, &agent("setup"), &v, "INV-3N", 10_000).await;
    confirm(
        &db.state,
        &person("robert"),
        "bill.release",
        json!({ "bill_id": b_never }),
    )
    .await
    .unwrap();
    s.fake.set_status("txn-2", "sent");
    db.advance(1);
    payment_worker::tick(&db.state).await.unwrap();
    assert!(history(db, &b_never).await.is_empty());
    commit(
        &db.state,
        &person("robert"),
        "vendor.set_remittance_mode",
        json!({ "vendor_id": v, "mode": "follow" }),
    )
    .await
    .unwrap();

    // No remittance address: no_address.
    remit_on(db).await;
    let v2 = vendor(&db.state, &person("robert"), "No Address Co").await;
    set_workflow(
        &db.state,
        &agent("setup"),
        Some(&v2),
        json!([{ "id": "pay", "type": "pay", "release": "manual" }]),
    )
    .await;
    let b2 = bill(&db.state, &agent("setup"), &v2, "INV-4", 10_000).await;
    confirm(
        &db.state,
        &person("robert"),
        "bill.release",
        json!({ "bill_id": b2, "pay_elsewhere": true }),
    )
    .await
    .unwrap();
    confirm(
        &db.state,
        &person("robert"),
        "bill.mark_paid",
        json!({ "bill_id": b2, "paid_on": "2027-01-16", "method": "ach" }),
    )
    .await
    .unwrap();
    let rows = history(db, &b2).await;
    assert_eq!(rows[0]["reason"], "no_address");

    // Vendor override never: vendor_never, even with an address.
    commit(
        &db.state,
        &person("robert"),
        "vendor.set_remittance_email",
        json!({ "vendor_id": v2, "email": "ar@noaddr.example" }),
    )
    .await
    .unwrap();
    commit(
        &db.state,
        &person("robert"),
        "vendor.set_remittance_mode",
        json!({ "vendor_id": v2, "mode": "never" }),
    )
    .await
    .unwrap();
    let b3 = bill(&db.state, &agent("setup"), &v2, "INV-5", 10_000).await;
    confirm(
        &db.state,
        &person("robert"),
        "bill.release",
        json!({ "bill_id": b3, "pay_elsewhere": true }),
    )
    .await
    .unwrap();
    confirm(
        &db.state,
        &person("robert"),
        "bill.mark_paid",
        json!({ "bill_id": b3, "paid_on": "2027-01-16", "method": "ach" }),
    )
    .await
    .unwrap();
    assert_eq!(history(db, &b3).await[0]["reason"], "vendor_never");
    assert!(mails(&s).is_empty());
    s.db.drop().await;
}

#[tokio::test]
async fn override_always_sends_with_the_company_setting_off() {
    let Some(s) = setup().await else { return };
    let db = &s.db;
    connect(db, "direct").await;
    let v = acme(db, true).await;
    commit(
        &db.state,
        &person("robert"),
        "vendor.set_remittance_mode",
        json!({ "vendor_id": v, "mode": "always" }),
    )
    .await
    .unwrap();
    let b = bill(&db.state, &agent("setup"), &v, "INV-6", 10_000).await;
    confirm(
        &db.state,
        &person("robert"),
        "bill.release",
        json!({ "bill_id": b }),
    )
    .await
    .unwrap();
    s.fake.set_status("txn-1", "sent");
    db.advance(1);
    payment_worker::tick(&db.state).await.unwrap();
    deliver_all(db).await;
    assert_eq!(mails(&s).len(), 1);
    s.db.drop().await;
}

#[tokio::test]
async fn opting_out_at_release_and_at_mark_paid() {
    let Some(s) = setup().await else { return };
    let db = &s.db;
    remit_on(db).await;
    connect(db, "direct").await;
    let v = acme(db, true).await;

    // Unticked at release: honoured when the bank reports it sent.
    let b = bill(&db.state, &agent("setup"), &v, "INV-7", 10_000).await;
    confirm(
        &db.state,
        &person("robert"),
        "bill.release",
        json!({ "bill_id": b, "send_remittance": false }),
    )
    .await
    .unwrap();
    s.fake.set_status("txn-1", "sent");
    db.advance(1);
    payment_worker::tick(&db.state).await.unwrap();
    deliver_all(db).await;
    assert!(mails(&s).is_empty());
    let rows = history(db, &b).await;
    assert_eq!(rows[0]["reason"], "opted_out");
    assert_eq!(rows[0]["suppressed_by"], "robert");

    // Unticked at mark paid.
    let b2 = bill(&db.state, &agent("setup"), &v, "INV-8", 10_000).await;
    confirm(
        &db.state,
        &person("robert"),
        "bill.release",
        json!({ "bill_id": b2, "pay_elsewhere": true }),
    )
    .await
    .unwrap();
    confirm(&db.state, &person("robert"), "bill.mark_paid",
            json!({ "bill_id": b2, "paid_on": "2027-01-16", "method": "card", "send_remittance": false })).await.unwrap();
    deliver_all(db).await;
    assert!(mails(&s).is_empty());
    assert_eq!(history(db, &b2).await[0]["reason"], "opted_out");
    s.db.drop().await;
}

#[tokio::test]
async fn mark_paid_and_card_payments_send_their_own_wording() {
    let Some(s) = setup().await else { return };
    let db = &s.db;
    remit_on(db).await;
    connect(db, "direct").await;
    let v = acme(db, true).await;

    // Paid outside Payvy: the email reads as the company's record.
    let b = bill(&db.state, &agent("setup"), &v, "INV-9", 10_000).await;
    confirm(
        &db.state,
        &person("robert"),
        "bill.release",
        json!({ "bill_id": b, "pay_elsewhere": true }),
    )
    .await
    .unwrap();
    confirm(
        &db.state,
        &person("robert"),
        "bill.mark_paid",
        json!({ "bill_id": b, "paid_on": "2027-01-16", "method": "check", "reference": "CHK-77" }),
    )
    .await
    .unwrap();
    deliver_all(db).await;
    assert_eq!(mails(&s).len(), 1);
    assert!(
        mails(&s)[0].subject.contains("recorded as paid"),
        "{}",
        mails(&s)[0].subject
    );
    assert!(
        mails(&s)[0].text.contains("CHK-77") && mails(&s)[0].text.contains("Check"),
        "{}",
        mails(&s)[0].text
    );

    // Card on file: the vendor charges the card; Payvy matches it.
    commit(
        &db.state,
        &person("robert"),
        "vendor.link_card",
        json!({ "vendor_id": v, "card_id": CARD, "charges_from": "2027-01-01" }),
    )
    .await
    .unwrap();
    let b2 = bill(&db.state, &agent("setup"), &v, "INV-10", 20_000).await;
    confirm(
        &db.state,
        &person("robert"),
        "bill.release",
        json!({ "bill_id": b2 }),
    )
    .await
    .unwrap();
    s.fake.charge("charge-1", 200.0);
    commit(&db.state, &agent("bank"), "card.sync", json!({}))
        .await
        .unwrap();
    deliver_all(db).await;
    let card_mail = mails(&s)
        .into_iter()
        .find(|m| m.text.contains("charged the card on file"))
        .expect("a card remittance");
    assert!(card_mail.text.contains("ending 4242"), "{}", card_mail.text);
    assert_eq!(history(db, &b2).await[0]["kind"], "card");
    s.db.drop().await;
}

#[tokio::test]
async fn clearing_the_address_or_turning_off_between_enqueue_and_claim_cancels() {
    let Some(s) = setup().await else { return };
    let db = &s.db;
    remit_on(db).await;
    connect(db, "direct").await;
    let v = acme(db, true).await;

    let b = bill(&db.state, &agent("setup"), &v, "INV-11", 10_000).await;
    confirm(
        &db.state,
        &person("robert"),
        "bill.release",
        json!({ "bill_id": b }),
    )
    .await
    .unwrap();
    s.fake.set_status("txn-1", "sent");
    db.advance(1);
    payment_worker::tick(&db.state).await.unwrap();
    assert_eq!(history(db, &b).await[0]["status"], "queued");
    commit(
        &db.state,
        &person("robert"),
        "vendor.clear_remittance_email",
        json!({ "vendor_id": v }),
    )
    .await
    .unwrap();
    deliver_all(db).await;
    assert!(mails(&s).is_empty());
    assert_eq!(history(db, &b).await[0]["reason"], "no_address");

    // Address back; a second bill, then the company switch goes off.
    commit(
        &db.state,
        &person("robert"),
        "vendor.set_remittance_email",
        json!({ "vendor_id": v, "email": "ar@acme.example" }),
    )
    .await
    .unwrap();
    let bank_removed = commit(&db.state, &person("robert"), "bank.disconnect", json!({})).await;
    let _ = bank_removed;
    let b2 = bill(&db.state, &agent("setup"), &v, "INV-12", 10_000).await;
    confirm(
        &db.state,
        &person("robert"),
        "bill.release",
        json!({ "bill_id": b2, "pay_elsewhere": true }),
    )
    .await
    .unwrap();
    confirm(
        &db.state,
        &person("robert"),
        "bill.mark_paid",
        json!({ "bill_id": b2, "paid_on": "2027-01-16", "method": "ach" }),
    )
    .await
    .unwrap();
    assert_eq!(history(db, &b2).await[0]["status"], "queued");
    commit(
        &db.state,
        &person("robert"),
        "remittance.configure",
        json!({ "enabled": false }),
    )
    .await
    .unwrap();
    deliver_all(db).await;
    assert!(mails(&s).is_empty());
    assert_eq!(history(db, &b2).await[0]["reason"], "company_off");
    s.db.drop().await;
}

#[tokio::test]
async fn a_payment_returned_after_the_remittance_marks_the_row_and_sends_nothing() {
    let Some(s) = setup().await else { return };
    let db = &s.db;
    remit_on(db).await;
    connect(db, "direct").await;
    let v = acme(db, true).await;
    let b = bill(&db.state, &agent("setup"), &v, "INV-13", 10_000).await;
    confirm(
        &db.state,
        &person("robert"),
        "bill.release",
        json!({ "bill_id": b }),
    )
    .await
    .unwrap();
    s.fake.set_status("txn-1", "sent");
    db.advance(1);
    payment_worker::tick(&db.state).await.unwrap();
    deliver_all(db).await;
    assert_eq!(mails(&s).len(), 1);

    s.fake.set_status("txn-1", "reversed");
    db.advance(1);
    payment_worker::tick(&db.state).await.unwrap();
    deliver_all(db).await;
    assert_eq!(mails(&s).len(), 1, "no follow-up email");
    let rows = history(db, &b).await;
    assert_eq!(rows[0]["status"], "sent");
    assert_eq!(rows[0]["payment_later"], "returned");
    s.db.drop().await;
}

#[tokio::test]
async fn person_only_and_permission_gates() {
    let Some(s) = setup().await else { return };
    let db = &s.db;
    let v = vendor(&db.state, &person("robert"), "Gated Co").await;

    let e = commit(
        &db.state,
        &agent("setup"),
        "vendor.set_remittance_email",
        json!({ "vendor_id": v, "email": "ar@gated.example" }),
    )
    .await
    .unwrap_err();
    assert!(matches!(e, CommandError::PersonOnly(_)), "{e}");
    let e = commit(
        &db.state,
        &agent("setup"),
        "remittance.configure",
        json!({ "enabled": true }),
    )
    .await
    .unwrap_err();
    assert!(matches!(e, CommandError::PersonOnly(_)), "{e}");
    // A person without Pay is refused the address; without Admin, the switch.
    let e = commit(
        &db.state,
        &Actor::person(payvy_store::DEFAULT_ORG, "clerk"),
        "vendor.set_remittance_email",
        json!({ "vendor_id": v, "email": "ar@gated.example" }),
    )
    .await
    .unwrap_err();
    assert!(matches!(e, CommandError::Forbidden(_)), "{e}");
    let e = commit(
        &db.state,
        &Actor::person(payvy_store::DEFAULT_ORG, "payer"),
        "remittance.configure",
        json!({ "enabled": true }),
    )
    .await
    .unwrap_err();
    assert!(matches!(e, CommandError::Forbidden(_)), "{e}");

    // The payer (Pay) can set the address.
    commit(
        &db.state,
        &Actor::person(payvy_store::DEFAULT_ORG, "payer"),
        "vendor.set_remittance_email",
        json!({ "vendor_id": v, "email": "ar@gated.example" }),
    )
    .await
    .unwrap();
    // Events carry old and new, and no provider body anywhere.
    let ev = commit(
        &db.state,
        &agent("reader"),
        "event.list",
        json!({ "limit": 100 }),
    )
    .await
    .unwrap();
    let found = ev["result"]["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["kind"] == "vendor.remittance_email_set")
        .expect("address event");
    assert_eq!(found["payload"]["to"], "ar@gated.example");

    // Another company sees none of it.
    let other = db.add_org().await;
    let outsider = Actor::administrator(other, "outsider");
    let e = commit(
        &db.state,
        &outsider,
        "remittance.list",
        json!({ "bill_id": Uuid::new_v4() }),
    )
    .await
    .unwrap_err();
    assert!(matches!(e, CommandError::NotFound(_)), "{e}");
    let e = commit(
        &db.state,
        &outsider,
        "vendor.set_remittance_email",
        json!({ "vendor_id": v, "email": "ar@evil.example" }),
    )
    .await
    .unwrap_err();
    assert!(matches!(e, CommandError::NotFound(_)), "{e}");
    s.db.drop().await;
}

#[tokio::test]
async fn unknown_delivery_is_not_retried_and_a_rate_limit_is() {
    use std::sync::atomic::{AtomicU16, Ordering};
    let Some(mut s) = setup().await else { return };
    let status = Arc::new(AtomicU16::new(500));
    let calls = Arc::new(Mutex::new(0usize));
    let st = status.clone();
    let ca = calls.clone();
    let app = axum::Router::new().route(
        "/v2/email/outbound-emails",
        post(move || {
            let st = st.clone();
            let ca = ca.clone();
            async move {
                *ca.lock().unwrap() += 1;
                (
                    StatusCode::from_u16(st.load(Ordering::SeqCst)).unwrap(),
                    "secret-provider-detail",
                )
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let mut mailer = Mailer::ses("us-east-1", "fake", "fake", "payvy@example.com").unwrap();
    if let Mailer::Ses { endpoint, .. } = &mut mailer {
        *endpoint = format!("http://{addr}");
    }
    s.db.state =
        s.db.state
            .clone()
            .with_auth(Auth::new("https://payvy.example", mailer));
    let db = &s.db;
    remit_on(db).await;
    connect(db, "direct").await;
    let v = acme(db, true).await;

    // Provider 500: delivery uncertain, never replayed, body nowhere.
    let b = bill(&db.state, &agent("setup"), &v, "INV-14", 10_000).await;
    confirm(
        &db.state,
        &person("robert"),
        "bill.release",
        json!({ "bill_id": b, "pay_elsewhere": true }),
    )
    .await
    .unwrap();
    confirm(
        &db.state,
        &person("robert"),
        "bill.mark_paid",
        json!({ "bill_id": b, "paid_on": "2027-01-16", "method": "ach" }),
    )
    .await
    .unwrap();
    deliver_all(db).await;
    assert_eq!(*calls.lock().unwrap(), 1);
    let rows = history(db, &b).await;
    assert_eq!(rows[0]["status"], "unknown");
    assert_eq!(rows[0]["reason"], "provider_uncertain");
    assert!(!format!("{rows:?}").contains("secret-provider"));
    deliver_all(db).await;
    assert_eq!(
        *calls.lock().unwrap(),
        1,
        "an uncertain delivery is never replayed"
    );

    // Provider 429, then well: bounded retry sends it.
    status.store(429, Ordering::SeqCst);
    let b2 = bill(&db.state, &agent("setup"), &v, "INV-15", 10_000).await;
    confirm(
        &db.state,
        &person("robert"),
        "bill.release",
        json!({ "bill_id": b2, "pay_elsewhere": true }),
    )
    .await
    .unwrap();
    confirm(
        &db.state,
        &person("robert"),
        "bill.mark_paid",
        json!({ "bill_id": b2, "paid_on": "2027-01-16", "method": "ach" }),
    )
    .await
    .unwrap();
    deliver_all(db).await;
    assert_eq!(history(db, &b2).await[0]["reason"], "rate_limited");
    status.store(200, Ordering::SeqCst);
    db.advance(1);
    deliver_all(db).await;
    assert_eq!(history(db, &b2).await[0]["status"], "sent");
    s.db.drop().await;
}

#[tokio::test]
async fn a_declaration_settling_a_bill_sends_the_outside_wording() {
    let Some(s) = setup().await else { return };
    let db = &s.db;
    remit_on(db).await;
    connect(db, "direct").await;
    commit(
        &db.state,
        &person("admin"),
        "po.configure",
        json!({ "enabled": true }),
    )
    .await
    .unwrap();
    let v = acme(db, true).await;
    let created = commit(&db.state, &agent("setup"), "po.create",
                         json!({ "vendor_id": v, "po_number": "PO-D1", "owner": "robert", "authorized_cents": 100_000 })).await.unwrap();
    let po = created["result"]["id"].as_str().unwrap().to_owned();
    commit(
        &db.state,
        &person("robert"),
        "po.activate",
        json!({ "po_id": po }),
    )
    .await
    .unwrap();
    let b = bill(&db.state, &agent("setup"), &v, "INV-D1", 10_000).await;
    confirm(
        &db.state,
        &agent("setup"),
        "po.match_apply",
        json!({ "bill_id": b, "allocations": [{ "po_id": po, "amount_cents": 10_000 }] }),
    )
    .await
    .unwrap();
    let declared = commit(
        &db.state,
        &person("robert"),
        "po.declare_paid",
        json!({
            "po_id": po, "amount_cents": 10_000, "method": "card", "paid_on": "2027-01-15",
            "reference": "AUTH-9", "note": "Charged by phone",
        }),
    )
    .await
    .unwrap();
    let decl_id = declared["result"]["declaration"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    commit(
        &db.state,
        &Actor::person(payvy_store::DEFAULT_ORG, "payer"),
        "po.confirm_paid",
        json!({ "declaration_id": decl_id }),
    )
    .await
    .unwrap();
    confirm(
        &db.state,
        &person("robert"),
        "bill.release",
        json!({ "bill_id": b }),
    )
    .await
    .unwrap();
    deliver_all(db).await;
    let mail = mails(&s)
        .into_iter()
        .find(|m| m.text.contains("AUTH-9"))
        .expect("a declaration remittance");
    assert!(
        mail.subject.contains("recorded as paid"),
        "{}",
        mail.subject
    );
    assert_eq!(history(db, &b).await[0]["kind"], "outside");
    s.db.drop().await;
}

#[tokio::test]
async fn a_typed_reference_is_redacted_and_an_agent_may_not_choose() {
    let Some(s) = setup().await else { return };
    let db = &s.db;
    remit_on(db).await;
    connect(db, "direct").await;
    let v = acme(db, true).await;

    // An agent passing the field either way is refused; without it, the
    // agent's mark_paid still works and follows the settings.
    let b = bill(&db.state, &agent("setup"), &v, "INV-16", 10_000).await;
    confirm(
        &db.state,
        &person("robert"),
        "bill.release",
        json!({ "bill_id": b, "pay_elsewhere": true }),
    )
    .await
    .unwrap();
    for send in [false, true] {
        // Confirmed-tier commands run the handler at preview, which is
        // where this refusal fires; a token minted without the field
        // would not match a commit carrying it either.
        let e = payvy_server::commands::run(&db.state, &agent("setup"), "bill.mark_paid",
                       json!({ "bill_id": b, "paid_on": "2027-01-16", "method": "ach", "send_remittance": send }),
                       Mode::Preview)
            .await.unwrap_err();
        assert!(matches!(e, CommandError::Forbidden(_)), "{e}");
        assert!(e.to_string().contains("only a person may choose"), "{e}");
    }
    // Nothing was written by the refused attempts.
    let got = commit(
        &db.state,
        &person("robert"),
        "bill.get",
        json!({ "bill_id": b }),
    )
    .await
    .unwrap();
    assert_eq!(got["result"]["bill"]["state"], "open");
    confirm(
        &db.state,
        &agent("setup"),
        "bill.mark_paid",
        json!({ "bill_id": b, "paid_on": "2027-01-16", "method": "ach",
                    "reference": "account 000123456789" }),
    )
    .await
    .unwrap();
    deliver_all(db).await;
    let mail = mails(&s)
        .into_iter()
        .find(|m| m.text.contains("INV-16"))
        .expect("a remittance");
    assert!(mail.text.contains("[number]"), "{}", mail.text);
    assert!(!mail.text.contains("123456789"), "{}", mail.text);

    // A short check number passes unchanged.
    let b2 = bill(&db.state, &agent("setup"), &v, "INV-17", 10_000).await;
    confirm(
        &db.state,
        &person("robert"),
        "bill.release",
        json!({ "bill_id": b2, "pay_elsewhere": true }),
    )
    .await
    .unwrap();
    confirm(&db.state, &person("robert"), "bill.mark_paid",
            json!({ "bill_id": b2, "paid_on": "2027-01-16", "method": "check", "reference": "Check 1042" })).await.unwrap();
    deliver_all(db).await;
    let mail = mails(&s)
        .into_iter()
        .find(|m| m.text.contains("INV-17"))
        .expect("a remittance");
    assert!(mail.text.contains("Check 1042"), "{}", mail.text);
    s.db.drop().await;
}

#[tokio::test]
async fn a_release_time_choice_survives_a_charge_that_pairs_later() {
    let Some(s) = setup().await else { return };
    let db = &s.db;
    remit_on(db).await;
    connect(db, "direct").await;
    let v = acme(db, true).await;
    commit(
        &db.state,
        &person("robert"),
        "vendor.link_card",
        json!({ "vendor_id": v, "card_id": CARD, "charges_from": "2027-01-01" }),
    )
    .await
    .unwrap();

    // Released with the box unticked, before any charge exists.
    let b = bill(&db.state, &agent("setup"), &v, "INV-18", 20_000).await;
    confirm(
        &db.state,
        &person("robert"),
        "bill.release",
        json!({ "bill_id": b, "send_remittance": false }),
    )
    .await
    .unwrap();

    // The charge posts later and pairs; nothing is sent, and history
    // names the person who turned it off.
    s.fake.charge("charge-late", 200.0);
    commit(&db.state, &agent("bank"), "card.sync", json!({}))
        .await
        .unwrap();
    deliver_all(db).await;
    assert!(mails(&s).is_empty());
    let rows = history(db, &b).await;
    assert_eq!(rows[0]["kind"], "card");
    assert_eq!(rows[0]["reason"], "opted_out");
    assert_eq!(rows[0]["suppressed_by"], "robert");
    s.db.drop().await;
}
