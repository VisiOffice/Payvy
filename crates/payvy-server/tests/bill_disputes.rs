//! Disputing part of a bill and paying the rest. Against a real
//! database and a fake Mercury; no real bank is called.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axum::Json;
use axum::extract::{Path, RawQuery, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use payvy_server::Actor;
use payvy_server::auth::Auth;
use payvy_server::commands::CommandError;
use payvy_server::mailer::{Mail, Mailer};
use payvy_server::secrets::Sealer;
use payvy_server::{Bank, notification_worker, payment_worker};
use serde_json::{Value, json};
use uuid::Uuid;

mod common;
use common::{TestDb, agent, bill, commit, confirm, person, set_workflow, vendor};

const TOKEN: &str = "secret-token:acme_good";
const TOKEN2: &str = "secret-token:acme_better";
const TOKEN3: &str = "secret-token:other_account";
const ACCOUNT: &str = "acc-checking";
const RECIPIENT: &str = "rcp-acme";
const CARD_A: &str = "card-a";
const CARD_B: &str = "card-b";

#[derive(Default)]
struct Bank0 {
    transactions: HashMap<String, Value>,
    charges: Vec<Value>,
    next: usize,
    last_auth: Option<String>,
    webhooks: Vec<String>,
    deleted: Vec<(String, String)>,
    next_wh: usize,
    old_revoked: bool,
}

#[derive(Clone, Default)]
struct Fake(Arc<Mutex<Bank0>>);

#[allow(dead_code)]
impl Fake {
    fn charge(&self, id: &str, card: &str, dollars: f64) {
        self.0.lock().unwrap().charges.push(json!({
            "id": id, "cardId": card, "amount": -dollars, "status": "sent",
            "kind": "creditCardTransaction", "counterpartyName": "ACME",
            "createdAt": "2027-01-16T00:00:00Z", "postedAt": "2027-01-16T00:00:00Z",
        }));
    }
    fn set_status(&self, id: &str, status: &str) {
        self.0.lock().unwrap().transactions.get_mut(id).unwrap()["status"] = json!(status);
    }
    fn last_auth(&self) -> Option<String> {
        self.0.lock().unwrap().last_auth.clone()
    }
    fn revoke_old(&self) {
        self.0.lock().unwrap().old_revoked = true;
    }
    fn deleted(&self) -> Vec<(String, String)> {
        self.0.lock().unwrap().deleted.clone()
    }
    fn live_webhooks(&self) -> Vec<String> {
        self.0.lock().unwrap().webhooks.clone()
    }
}

type Reply = (StatusCode, Json<Value>);

fn auth(h: &HeaderMap) -> Option<String> {
    h.get("authorization")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned)
}
fn unauthorized() -> Reply {
    (
        StatusCode::UNAUTHORIZED,
        Json(json!({ "errors": { "message": "invalid token" } })),
    )
}
fn known(h: &HeaderMap) -> bool {
    matches!(auth(h).as_deref(), Some(a) if a == format!("Bearer {TOKEN}") || a == format!("Bearer {TOKEN2}") || a == format!("Bearer {TOKEN3}"))
}

async fn accounts(h: HeaderMap) -> Reply {
    if !known(&h) {
        return unauthorized();
    }
    if auth(&h).as_deref() == Some(&format!("Bearer {TOKEN3}")) {
        return (
            StatusCode::OK,
            Json(json!({ "accounts": [
            { "id": "acc-other", "name": "Other ••9999", "status": "active", "availableBalance": 10.0 }
        ] })),
        );
    }
    (
        StatusCode::OK,
        Json(json!({ "accounts": [
        { "id": ACCOUNT, "name": "Checking ••1234", "status": "active", "availableBalance": 52000.5 }
    ] })),
    )
}
async fn recipients(h: HeaderMap) -> Reply {
    if !known(&h) {
        return unauthorized();
    }
    (
        StatusCode::OK,
        Json(json!({ "recipients": [
        { "id": RECIPIENT, "name": "Acme Supply", "status": "active", "emails": ["ar@acme.example"],
          "electronicRoutingInfo": { "accountNumber": "000123456789", "routingNumber": "121000248" } }
    ], "page": {} })),
    )
}
async fn get_recipient(h: HeaderMap, Path(id): Path<String>) -> Reply {
    if !known(&h) {
        return unauthorized();
    }
    if id == RECIPIENT {
        (
            StatusCode::OK,
            Json(
                json!({ "id": RECIPIENT, "name": "Acme Supply", "status": "active",
            "electronicRoutingInfo": { "accountNumber": "000123456789", "routingNumber": "121000248" } }),
            ),
        )
    } else {
        (StatusCode::NOT_FOUND, Json(json!({})))
    }
}
async fn cards_ep(h: HeaderMap) -> Reply {
    if !known(&h) {
        return unauthorized();
    }
    (
        StatusCode::OK,
        Json(json!({ "cards": [
        { "id": CARD_A, "lastFour": "4242", "nickname": "Site A", "nameOnCard": "Ops", "kind": "credit", "status": "active", "type": "virtual" },
        { "id": CARD_B, "lastFour": "1111", "nickname": "Site B", "nameOnCard": "Ops", "kind": "debit", "status": "active", "type": "physical" }
    ], "page": {} })),
    )
}
async fn card_transactions(State(f): State<Fake>, h: HeaderMap, RawQuery(q): RawQuery) -> Reply {
    if !known(&h) {
        return unauthorized();
    }
    let q = q.unwrap_or_default();
    let wanted: Vec<String> = q
        .split('&')
        .filter_map(|p| p.strip_prefix("cardId="))
        .map(str::to_owned)
        .collect();
    let found: Vec<Value> =
        f.0.lock()
            .unwrap()
            .charges
            .iter()
            .filter(|t| wanted.iter().any(|w| t["cardId"] == w.as_str()))
            .cloned()
            .collect();
    (
        StatusCode::OK,
        Json(json!({ "transactions": found, "page": {} })),
    )
}
async fn send(State(f): State<Fake>, h: HeaderMap, Json(body): Json<Value>) -> Reply {
    if !known(&h) {
        return unauthorized();
    }
    let mut b = f.0.lock().unwrap();
    b.last_auth = auth(&h);
    b.next += 1;
    let id = format!("txn-{}", b.next);
    let txn = json!({ "id": id, "status": "pending", "amount": body["amount"],
                      "counterpartyId": body["recipientId"], "createdAt": "2027-01-15T00:00:00Z" });
    b.transactions.insert(id, txn.clone());
    (StatusCode::OK, Json(txn))
}
async fn get_transaction(State(f): State<Fake>, Path((_, id)): Path<(String, String)>) -> Reply {
    match f.0.lock().unwrap().transactions.get(&id) {
        Some(t) => (StatusCode::OK, Json(t.clone())),
        None => (StatusCode::NOT_FOUND, Json(json!({}))),
    }
}

struct Setup {
    db: TestDb,
    fake: Fake,
    sent: std::sync::Arc<Mutex<Vec<Mail>>>,
}

async fn db() -> Option<Setup> {
    let mut db = TestDb::new().await?;
    let fake = Fake::default();
    let app = axum::Router::new()
        .route("/accounts", get(accounts))
        .route("/recipients", get(recipients))
        .route("/recipient/{id}", get(get_recipient))
        .route("/cards", get(cards_ep))
        .route("/transactions", get(card_transactions))
        .route("/account/{account}/transactions", post(send))
        .route("/account/{account}/transaction/{id}", get(get_transaction))
        .route("/webhooks", post(create_webhook))
        .route("/webhooks/{id}", axum::routing::delete(delete_webhook))
        .with_state(fake.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    db.state = db.state.clone().with_bank(Bank {
        ramp: None,
        sealer: Sealer::from_hex(&"5a".repeat(32)).unwrap(),
        mercury_production: base.clone(),
        mercury_sandbox: base.clone(),
        rho_production: base.clone(),
        rho_sandbox: base.clone(),
        airwallex: payvy_server::AirwallexConfig::default(),
        webhook_base: Some(base),
        outbound_ips: vec![],
    });
    commit(
        &db.state,
        &person("admin"),
        "po.configure",
        json!({ "enabled": true }),
    )
    .await
    .unwrap();
    for (actor, roles) in [
        ("robert", json!(["admin"])),
        ("payer", json!(["payment_releaser"])),
        ("alice", json!(["approver"])),
        ("clerk", json!(["ap_clerk"])),
    ] {
        commit(&db.state, &person("admin"), "person.add",
               json!({ "email": format!("{actor}@example.com"), "name": actor, "actor": actor, "roles": roles })).await.unwrap();
    }
    let sent = std::sync::Arc::new(Mutex::new(Vec::<Mail>::new()));
    db.state = db.state.clone().with_auth(Auth::new(
        "https://payvy.example",
        Mailer::Memory(sent.clone()),
    ));
    Some(Setup { db, fake, sent })
}

async fn create_webhook(State(f): State<Fake>, Json(body): Json<Value>) -> Reply {
    let mut b = f.0.lock().unwrap();
    b.next_wh += 1;
    let id = format!("wh-{}", b.next_wh);
    b.webhooks.push(id.clone());
    (
        StatusCode::OK,
        Json(json!({ "id": id, "secret": "whsec-acme", "url": body["url"] })),
    )
}

async fn delete_webhook(State(f): State<Fake>, h: HeaderMap, Path(id): Path<String>) -> Reply {
    let a = auth(&h).unwrap_or_default();
    let mut b = f.0.lock().unwrap();
    if b.old_revoked && a == format!("Bearer {TOKEN}") {
        return unauthorized();
    }
    if !known(&h) {
        return unauthorized();
    }
    b.webhooks.retain(|w| w != &id);
    b.deleted.push((id, a));
    (StatusCode::OK, Json(json!({})))
}

async fn connect(db: &TestDb) {
    commit(
        &db.state,
        &person("robert"),
        "bank.connect",
        json!({ "provider": "mercury", "token": TOKEN, "mode": "direct", "account_id": ACCOUNT }),
    )
    .await
    .unwrap();
}

async fn active_po(db: &TestDb, vendor_id: &str, number: &str, cents: i64) -> String {
    let created = commit(&db.state, &agent("setup"), "po.create", json!({
        "vendor_id": vendor_id, "po_number": number, "owner": "robert", "authorized_cents": cents,
    })).await.unwrap();
    let id = created["result"]["id"].as_str().unwrap().to_owned();
    commit(
        &db.state,
        &person("robert"),
        "po.activate",
        json!({ "po_id": id }),
    )
    .await
    .unwrap();
    id
}

async fn acme(db: &TestDb) -> String {
    let v = vendor(&db.state, &person("robert"), "Acme Supply").await;
    set_workflow(
        &db.state,
        &agent("setup"),
        Some(&v),
        json!([{ "id": "pay", "type": "pay", "release": "manual" }]),
    )
    .await;
    v
}

async fn accept_payee(db: &TestDb, vendor_id: &str) {
    let p = commit(
        &db.state,
        &agent("setup"),
        "vendor.propose_payee",
        json!({ "vendor_id": vendor_id, "recipient_id": RECIPIENT, "method": "ach" }),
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
}

/// Links a card; returns the vendor_cards row id.
async fn link(db: &TestDb, vendor_id: &str, card: &str, po_ids: Option<Vec<&String>>) -> String {
    let mut input = json!({ "vendor_id": vendor_id, "card_id": card });
    if let Some(ids) = po_ids {
        input["po_ids"] = json!(ids);
    }
    let r = commit(&db.state, &person("robert"), "vendor.link_card", input)
        .await
        .unwrap();
    r["result"]["card"]["id"].as_str().unwrap().to_owned()
}

async fn allocate(db: &TestDb, bill_id: &str, po_id: &str, cents: i64) {
    confirm(
        &db.state,
        &agent("setup"),
        "po.match_apply",
        json!({ "bill_id": bill_id, "allocations": [{ "po_id": po_id, "amount_cents": cents }] }),
    )
    .await
    .unwrap();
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

async fn sync(db: &TestDb) {
    commit(&db.state, &agent("bank"), "card.sync", json!({}))
        .await
        .unwrap();
}

async fn dispute(db: &TestDb, bill_id: &str, cents: i64, reason: &str) -> String {
    let r = commit(
        &db.state,
        &person("robert"),
        "bill.dispute",
        json!({ "bill_id": bill_id, "disputed_cents": cents, "reason": reason }),
    )
    .await
    .unwrap();
    r["result"]["dispute"]["id"].as_str().unwrap().to_owned()
}

/// A dispute with words for the vendor. `reason` stays internal, so a mail
/// to the vendor can only ever carry `note`.
async fn dispute_noted(db: &TestDb, bill_id: &str, cents: i64, reason: &str, note: &str) -> String {
    let r = commit(
        &db.state,
        &person("robert"),
        "bill.dispute",
        json!({ "bill_id": bill_id, "disputed_cents": cents, "reason": reason, "vendor_note": note }),
    )
    .await
    .unwrap();
    r["result"]["dispute"]["id"].as_str().unwrap().to_owned()
}

async fn remit_on(db: &TestDb, v: &str) {
    commit(
        &db.state,
        &person("robert"),
        "remittance.configure",
        json!({ "enabled": true }),
    )
    .await
    .unwrap();
    commit(
        &db.state,
        &person("robert"),
        "vendor.set_remittance_email",
        json!({ "vendor_id": v, "email": "ar@acme.example" }),
    )
    .await
    .unwrap();
}

fn mails(s: &Setup) -> Vec<Mail> {
    s.sent.lock().unwrap().clone()
}

#[tokio::test]
async fn dispute_20_of_455_pays_435_and_the_vendor_is_told() {
    let Some(s) = db().await else { return };
    let (db, fake) = (&s.db, &s.fake);
    connect(db).await;
    let v = acme(db).await;
    accept_payee(db, &v).await;
    remit_on(db, &v).await;
    let b = bill(&db.state, &agent("setup"), &v, "INV-D1", 45_500).await;
    commit(
        &db.state,
        &person("robert"),
        "bill.dispute",
        json!({
            "bill_id": &b,
            "disputed_cents": 2_000,
            "reason": "delivery fee above the quote",
            "vendor_note": "the liner was short"
        }),
    )
    .await
    .unwrap();

    let got = get_bill(db, &b).await;
    assert_eq!(got["invoiced_cents"], 45_500);
    assert_eq!(got["disputed_cents"], 2_000);
    assert_eq!(got["payable_cents"], 43_500);
    assert_eq!(got["dispute"]["reason"], "delivery fee above the quote");
    assert_eq!(got["dispute"]["vendor_note"], "the liner was short");

    // The opener doesn't release it; the payer does, and the preview
    // itself shows 435.
    let e = confirm(
        &db.state,
        &person("robert"),
        "bill.release",
        json!({ "bill_id": b }),
    )
    .await
    .unwrap_err();
    assert!(matches!(e, CommandError::Forbidden(_)), "{e}");
    let prev = payvy_server::commands::run(
        &db.state,
        &person("payer"),
        "bill.release",
        json!({ "bill_id": b }),
        payvy_server::commands::Mode::Preview,
    )
    .await
    .unwrap();
    assert_eq!(prev["result"]["payment_plan"]["amount_cents"], 43_500);
    confirm(
        &db.state,
        &person("payer"),
        "bill.release",
        json!({ "bill_id": b }),
    )
    .await
    .unwrap();

    let sent_amount =
        fake.0.lock().unwrap().transactions.values().next().unwrap()["amount"].clone();
    assert_eq!(
        sent_amount,
        json!(435.0),
        "the fake bank received 435 dollars"
    );
    fake.set_status("txn-1", "sent");
    db.advance(1);
    payment_worker::tick(&db.state).await.unwrap();
    assert_eq!(get_bill(db, &b).await["bill"]["state"], "paid");

    // The paid event carries both amounts.
    let ev = commit(
        &db.state,
        &agent("reader"),
        "event.list",
        json!({ "limit": 100 }),
    )
    .await
    .unwrap();
    let paid = ev["result"]["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["kind"] == "bill.paid")
        .expect("paid event");
    assert_eq!(paid["payload"]["amount_cents"], 43_500);
    assert_eq!(paid["payload"]["invoiced_cents"], 45_500);

    notification_worker::tick(&db.state).await.unwrap();
    let sent = mails(&s);
    assert_eq!(sent.len(), 1);
    let text = &sent[0].text;
    assert!(
        text.contains("$455.00") && text.contains("$435.00") && text.contains("$20.00"),
        "{text}"
    );
    assert!(text.contains("Note: the liner was short"), "{text}");
    assert!(!text.contains("delivery fee above the quote"), "{text}");
    let html = sent[0].html.clone().unwrap_or_default();
    assert!(html.contains("the liner was short"), "{html}");
    assert!(!html.contains("delivery fee above the quote"), "{html}");
    s.db.drop().await;
}

#[tokio::test]
async fn a_disputed_bill_never_auto_pays() {
    let Some(s) = db().await else { return };
    let db = &s.db;
    connect(db).await;
    let v = vendor(&db.state, &person("robert"), "Auto Dispute Co").await;
    set_workflow(
        &db.state,
        &agent("setup"),
        Some(&v),
        json!([{ "id": "pay", "type": "pay", "release": "auto" }]),
    )
    .await;
    accept_payee(db, &v).await;
    let b = bill(&db.state, &agent("setup"), &v, "INV-D2", 45_500).await;
    dispute(db, &b, 2_000, "never agreed").await;

    let got = get_bill(db, &b).await;
    assert_eq!(got["progress"]["status"], "awaiting_release");
    assert!(
        format!("{:?}", got["progress"]).contains("disputed"),
        "{got}"
    );
    let e = commit(
        &db.state,
        &agent("workflow"),
        "bill.auto_pay",
        json!({ "bill_id": b }),
    )
    .await
    .unwrap_err();
    assert!(matches!(e, CommandError::Conflict(_)), "{e}");
    s.db.drop().await;
}

#[tokio::test]
async fn po_cover_follows_the_payable_amount_and_resize_on_open() {
    let Some(s) = db().await else { return };
    let db = &s.db;
    connect(db).await;
    let v = acme(db).await;
    // A PO for exactly 435: a 455 bill is not covered before, covered after.
    active_po(db, &v, "PO-D435", 43_500).await;
    let b = commit(
        &db.state,
        &agent("setup"),
        "bill.create",
        json!({
            "vendor_id": v, "invoice_number": "INV-D3", "invoice_date": "2027-01-15",
            "amount_cents": 45_500, "po_number": "PO-D435",
        }),
    )
    .await
    .unwrap()["result"]["bill"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    commit(
        &db.state,
        &agent("setup"),
        "po.match_retry",
        json!({ "bill_id": b }),
    )
    .await
    .unwrap();
    let got = get_bill(db, &b).await;
    assert!(
        got["purchase_orders"]["allocations"]
            .as_array()
            .unwrap()
            .is_empty(),
        "{got}"
    );
    dispute(db, &b, 2_000, "fee above quote").await;
    commit(
        &db.state,
        &agent("setup"),
        "po.match_retry",
        json!({ "bill_id": b }),
    )
    .await
    .unwrap();
    let allocs = get_bill(db, &b).await["purchase_orders"]["allocations"].clone();
    assert_eq!(allocs.as_array().unwrap().len(), 1);
    assert_eq!(allocs[0]["amount_cents"], 43_500);

    // Resize on open: a bill already allocated in full shrinks to payable.
    let po_big = active_po(db, &v, "PO-DBIG", 100_000).await;
    let b2 = bill(&db.state, &agent("setup"), &v, "INV-D4", 45_500).await;
    allocate(db, &b2, &po_big, 45_500).await;
    dispute(db, &b2, 2_000, "fee above quote").await;
    let allocs = get_bill(db, &b2).await["purchase_orders"]["allocations"].clone();
    let total: i64 = allocs
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["amount_cents"].as_i64().unwrap())
        .sum();
    assert_eq!(total, 43_500, "{allocs}");

    // Withdrawing where the PO has no room to grow back fails clearly,
    // and the dispute stays open.
    let d = get_bill(db, &b).await["dispute"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let e = commit(
        &db.state,
        &person("robert"),
        "bill.dispute_close",
        json!({ "dispute_id": d, "outcome": "withdrawn" }),
    )
    .await
    .unwrap_err();
    assert!(e.to_string().contains("unbilled"), "{e}");
    assert_eq!(get_bill(db, &b).await["dispute"]["status"], "open");
    // Written off instead: fine, and the allocation stays at payable.
    commit(
        &db.state,
        &person("robert"),
        "bill.dispute_close",
        json!({ "dispute_id": d, "outcome": "written_off", "note": "vendor let it go" }),
    )
    .await
    .unwrap();
    let allocs = get_bill(db, &b).await["purchase_orders"]["allocations"].clone();
    assert_eq!(allocs[0]["amount_cents"], 43_500);
    s.db.drop().await;
}

#[tokio::test]
async fn a_dispute_on_a_bill_short_of_cover_across_pos_changes_no_cover() {
    let Some(s) = db().await else { return };
    let db = &s.db;
    connect(db).await;
    let v = acme(db).await;
    let po_a = active_po(db, &v, "PO-SA", 30_000).await;
    let po_b = active_po(db, &v, "PO-SB", 15_000).await;
    // 500 invoiced, 450 reserved over two POs: 50 uncovered.
    let b = bill(&db.state, &agent("setup"), &v, "INV-SPLIT", 50_000).await;
    allocate(db, &b, &po_a, 30_000).await;
    allocate(db, &b, &po_b, 15_000).await;
    let total = |got: &Value| -> i64 {
        got["purchase_orders"]["allocations"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a["amount_cents"].as_i64().unwrap())
            .sum()
    };

    // Paying 475: the cover already fits under it, so nothing moves.
    dispute(db, &b, 2_500, "overfill billed twice").await;
    let got = get_bill(db, &b).await;
    assert_eq!(got["dispute"]["status"], "open", "{got}");
    assert_eq!(total(&got), 45_000, "{got}");

    // Withdrawn: the dispute released no cover, so none is added back.
    let d = got["dispute"]["id"].as_str().unwrap().to_owned();
    commit(
        &db.state,
        &person("robert"),
        "bill.dispute_close",
        json!({ "dispute_id": d, "outcome": "withdrawn" }),
    )
    .await
    .unwrap();
    assert_eq!(total(&get_bill(db, &b).await), 45_000);

    // Paying 400 releases 50 from the newest allocation.
    dispute(db, &b, 10_000, "two pulls never happened").await;
    assert_eq!(total(&get_bill(db, &b).await), 40_000);
    s.db.drop().await;
}

#[tokio::test]
async fn withdraw_before_release_keeps_approvals_as_a_revision_does() {
    let Some(s) = db().await else { return };
    let db = &s.db;
    connect(db).await;
    let v = vendor(&db.state, &person("robert"), "Approval Co").await;
    set_workflow(
        &db.state,
        &agent("setup"),
        Some(&v),
        json!([
            { "id": "approve", "type": "approve", "approvers": ["alice"] },
            { "id": "pay", "type": "pay", "release": "manual" },
        ]),
    )
    .await;
    accept_payee(db, &v).await;
    let b = bill(&db.state, &agent("setup"), &v, "INV-D5", 45_500).await;
    commit(
        &db.state,
        &Actor::person(payvy_store::DEFAULT_ORG, "alice"),
        "bill.approve",
        json!({ "bill_id": b }),
    )
    .await
    .unwrap();
    let d = dispute(db, &b, 2_000, "fee above quote").await;
    // The approval given at 455 stands over the disputed amount.
    assert_eq!(
        get_bill(db, &b).await["progress"]["status"],
        "awaiting_release"
    );
    commit(
        &db.state,
        &person("robert"),
        "bill.dispute_close",
        json!({ "dispute_id": d, "outcome": "withdrawn" }),
    )
    .await
    .unwrap();
    // And after withdrawing it still stands (as on revision_accept):
    // the bill is at its pay step, not back at approval.
    assert_eq!(
        get_bill(db, &b).await["progress"]["status"],
        "awaiting_release"
    );
    s.db.drop().await;
}

#[tokio::test]
async fn withdraw_after_payment_creates_a_linked_balance_bill() {
    let Some(s) = db().await else { return };
    let (db, fake) = (&s.db, &s.fake);
    connect(db).await;
    let v = acme(db).await;
    accept_payee(db, &v).await;
    let b = bill(&db.state, &agent("setup"), &v, "INV-D6", 45_500).await;
    let d = dispute(db, &b, 2_000, "fee above quote").await;
    confirm(
        &db.state,
        &person("payer"),
        "bill.release",
        json!({ "bill_id": b }),
    )
    .await
    .unwrap();
    // Released at the reduced amount and not yet paid: withdrawing now
    // would say the full amount was paid when 435 was sent.
    let early = commit(
        &db.state,
        &person("robert"),
        "bill.dispute_close",
        json!({ "dispute_id": d, "outcome": "withdrawn" }),
    )
    .await
    .unwrap_err();
    assert!(early.to_string().contains("released"), "{early}");
    // Only an accepted corrected invoice closes a dispute as corrected.
    let by_hand = commit(
        &db.state,
        &person("robert"),
        "bill.dispute_close",
        json!({ "dispute_id": d, "outcome": "corrected" }),
    )
    .await
    .unwrap_err();
    assert!(by_hand.to_string().contains("revision_accept"), "{by_hand}");

    fake.set_status("txn-1", "sent");
    db.advance(1);
    payment_worker::tick(&db.state).await.unwrap();
    assert_eq!(get_bill(db, &b).await["bill"]["state"], "paid");

    commit(
        &db.state,
        &person("robert"),
        "bill.dispute_close",
        json!({ "dispute_id": d, "outcome": "withdrawn" }),
    )
    .await
    .unwrap();
    // The original stays paid with its one payment, and still reads as
    // paid short: the rest is the balance bill's.
    let got = get_bill(db, &b).await;
    assert_eq!(got["bill"]["state"], "paid");
    assert_eq!(got["payments"].as_array().unwrap().len(), 1);
    assert_eq!(got["payable_cents"], 43_500);
    assert_eq!(got["disputed_cents"], 2_000);
    assert!(got["dispute"]["remainder_bill_id"].is_string());
    // A new bill for the remainder, derived number, runs the workflow.
    let list = commit(
        &db.state,
        &agent("reader"),
        "bill.list",
        json!({ "vendor_id": v }),
    )
    .await
    .unwrap();
    let balance = list["result"]["bills"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["bill"]["invoice_number"] == "INV-D6-BAL")
        .expect("a balance bill");
    assert_eq!(balance["bill"]["amount_cents"], 2_000);
    assert_eq!(balance["bill"]["state"], "open");
    s.db.drop().await;
}

#[tokio::test]
async fn a_written_off_part_is_never_disputed_twice() {
    let Some(s) = db().await else { return };
    let db = &s.db;
    let v = acme(db).await;
    let b = bill(&db.state, &agent("setup"), &v, "INV-D10", 45_500).await;
    let d = dispute(db, &b, 30_000, "never agreed").await;
    commit(
        &db.state,
        &person("robert"),
        "bill.dispute_close",
        json!({ "dispute_id": d, "outcome": "written_off", "note": "vendor agreed by phone" }),
    )
    .await
    .unwrap();
    assert_eq!(get_bill(db, &b).await["payable_cents"], 15_500);
    // A second 300 would leave the bill paying less than nothing.
    let again = commit(
        &db.state,
        &person("robert"),
        "bill.dispute",
        json!({ "bill_id": b, "disputed_cents": 30_000, "reason": "again" }),
    )
    .await
    .unwrap_err();
    assert!(again.to_string().contains("written off"), "{again}");
    assert_eq!(get_bill(db, &b).await["payable_cents"], 15_500);
    s.db.drop().await;
}

async fn copy_bill(db: &TestDb, v: &str, number: &str, cents: i64) -> Value {
    commit(&db.state, &agent("setup"), "bill.create",
           json!({ "vendor_id": v, "invoice_number": number, "invoice_date": "2027-01-15", "amount_cents": cents }))
        .await.unwrap()
}

#[tokio::test]
async fn resends_and_the_corrected_copy() {
    let Some(s) = db().await else { return };
    let db = &s.db;
    connect(db).await;
    let v = acme(db).await;
    let b = bill(&db.state, &agent("setup"), &v, "INV-R1", 45_500).await;
    let d = dispute(db, &b, 2_000, "fee above quote").await;

    // A copy at the invoiced amount is a recorded resend; dispute stands.
    copy_bill(db, &v, "INV-R1", 45_500).await;
    let got = get_bill(db, &b).await;
    assert_eq!(got["received_count"], 2);
    assert_eq!(got["dispute"]["status"], "open");

    // A copy at exactly the payable amount, accepted, corrects it.
    copy_bill(db, &v, "INV-R1", 43_500).await;
    commit(
        &db.state,
        &person("robert"),
        "bill.revision_accept",
        json!({ "bill_id": b }),
    )
    .await
    .unwrap();
    let got = get_bill(db, &b).await;
    assert_eq!(got["bill"]["amount_cents"], 43_500);
    assert_eq!(got["dispute"]["status"], "closed");
    assert_eq!(got["dispute"]["outcome"], "corrected");
    let _ = d;

    // A copy that would leave the dispute not partial can't be accepted.
    let b2 = bill(&db.state, &agent("setup"), &v, "INV-R2", 45_500).await;
    dispute(db, &b2, 2_000, "fee above quote").await;
    copy_bill(db, &v, "INV-R2", 1_500).await;
    let e = commit(
        &db.state,
        &person("robert"),
        "bill.revision_accept",
        json!({ "bill_id": b2 }),
    )
    .await
    .unwrap_err();
    assert!(e.to_string().contains("close the dispute first"), "{e}");

    // A resent copy of a rejected bill stacks on it, never a new bill.
    let b3 = bill(&db.state, &agent("setup"), &v, "INV-R3", 10_000).await;
    commit(
        &db.state,
        &person("robert"),
        "bill.reject",
        json!({ "bill_id": b3, "reason": "not ours" }),
    )
    .await
    .unwrap();
    copy_bill(db, &v, "INV-R3", 10_000).await;
    let got = get_bill(db, &b3).await;
    assert_eq!(got["bill"]["state"], "rejected");
    assert_eq!(got["received_count"], 2);
    let list = commit(
        &db.state,
        &agent("reader"),
        "bill.list",
        json!({ "vendor_id": v }),
    )
    .await
    .unwrap();
    let count = list["result"]["bills"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| r["bill"]["invoice_number"] == "INV-R3")
        .count();
    assert_eq!(count, 1, "no new payable bill appeared");
    s.db.drop().await;
}

#[tokio::test]
async fn card_charges_pair_on_the_payable_amount() {
    let Some(s) = db().await else { return };
    let (db, fake) = (&s.db, &s.fake);
    connect(db).await;
    let v = acme(db).await;
    link(db, &v, CARD_A, None).await;

    // A 435 charge pairs with the disputed bill and pays it.
    let b = bill(&db.state, &agent("setup"), &v, "INV-C1", 45_500).await;
    dispute(db, &b, 2_000, "fee above quote").await;
    confirm(
        &db.state,
        &person("payer"),
        "bill.release",
        json!({ "bill_id": b }),
    )
    .await
    .unwrap();
    fake.charge("chg-c1", CARD_A, 435.0);
    sync(db).await;
    let dbg = get_bill(db, &b).await;
    assert_eq!(dbg["bill"]["state"], "paid", "{dbg}");

    // A 455 charge on a disputed bill does not pair automatically.
    let b2 = bill(&db.state, &agent("setup"), &v, "INV-C2", 45_500).await;
    dispute(db, &b2, 2_000, "fee above quote").await;
    confirm(
        &db.state,
        &person("payer"),
        "bill.release",
        json!({ "bill_id": b2 }),
    )
    .await
    .unwrap();
    fake.charge("chg-c2", CARD_A, 455.0);
    sync(db).await;
    assert_eq!(get_bill(db, &b2).await["bill"]["state"], "open");
    s.db.drop().await;
}

#[tokio::test]
async fn outside_declarations_pair_on_the_payable_amount() {
    let Some(s) = db().await else { return };
    let db = &s.db;
    connect(db).await;
    let v = acme(db).await;
    let po = active_po(db, &v, "PO-DO1", 100_000).await;

    async fn declare(db: &TestDb, po: &str, cents: i64) -> String {
        let r = commit(
            &db.state,
            &person("robert"),
            "po.declare_paid",
            json!({
                "po_id": po, "amount_cents": cents, "method": "ach", "paid_on": "2027-01-15",
                "note": "Paid from the bank app",
            }),
        )
        .await
        .unwrap();
        let id = r["result"]["declaration"]["id"]
            .as_str()
            .unwrap()
            .to_owned();
        commit(
            &db.state,
            &Actor::person(payvy_store::DEFAULT_ORG, "payer"),
            "po.confirm_paid",
            json!({ "declaration_id": id }),
        )
        .await
        .unwrap();
        id
    }

    // 455 does not pair with the disputed bill (435 payable).
    let b = bill(&db.state, &agent("setup"), &v, "INV-O1", 45_500).await;
    allocate(db, &b, &po, 45_500).await;
    dispute(db, &b, 2_000, "fee above quote").await;
    let decl455 = declare(db, &po, 45_500).await;
    confirm(
        &db.state,
        &person("payer"),
        "bill.release",
        json!({ "bill_id": b, "pay_elsewhere": true }),
    )
    .await
    .unwrap();
    assert_eq!(
        get_bill(db, &b).await["bill"]["state"],
        "open",
        "no settlement at 455"
    );
    commit(
        &db.state,
        &person("robert"),
        "po.withdraw_paid",
        json!({ "declaration_id": decl455, "reason": "declared the invoiced amount in error" }),
    )
    .await
    .unwrap();

    // 435 pairs and settles on release of a second bill.
    let b2 = bill(&db.state, &agent("setup"), &v, "INV-O2", 45_500).await;
    allocate(db, &b2, &po, 43_500).await;
    dispute(db, &b2, 2_000, "fee above quote").await;
    let r = commit(
        &db.state,
        &person("robert"),
        "po.declare_paid",
        json!({
            "po_id": po, "amount_cents": 43_500, "method": "ach", "paid_on": "2027-01-15",
            "invoice_number": "INV-O2", "note": "Paid from the bank app",
        }),
    )
    .await
    .unwrap();
    let decl2 = r["result"]["declaration"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    commit(
        &db.state,
        &Actor::person(payvy_store::DEFAULT_ORG, "payer"),
        "po.confirm_paid",
        json!({ "declaration_id": decl2 }),
    )
    .await
    .unwrap();
    // The first bill's allocation was resized to 43500 by its dispute;
    // the second bill's was made at 43500 directly.
    confirm(
        &db.state,
        &person("payer"),
        "bill.release",
        json!({ "bill_id": b2 }),
    )
    .await
    .unwrap();
    assert_eq!(get_bill(db, &b2).await["bill"]["state"], "paid");
    s.db.drop().await;
}

#[tokio::test]
async fn dispute_refusals() {
    let Some(s) = db().await else { return };
    let db = &s.db;
    connect(db).await;
    let v = acme(db).await;
    let b = bill(&db.state, &agent("setup"), &v, "INV-F1", 45_500).await;

    for cents in [0, -100, 45_500, 45_501] {
        let e = commit(
            &db.state,
            &person("robert"),
            "bill.dispute",
            json!({ "bill_id": b, "disputed_cents": cents, "reason": "x" }),
        )
        .await
        .unwrap_err();
        assert!(matches!(e, CommandError::Invalid(_)), "{cents}: {e}");
    }
    let e = commit(
        &db.state,
        &agent("setup"),
        "bill.dispute",
        json!({ "bill_id": b, "disputed_cents": 100, "reason": "x" }),
    )
    .await
    .unwrap_err();
    assert!(matches!(e, CommandError::PersonOnly(_)), "{e}");
    let e = commit(
        &db.state,
        &Actor::person(payvy_store::DEFAULT_ORG, "clerk"),
        "bill.dispute",
        json!({ "bill_id": b, "disputed_cents": 100, "reason": "x" }),
    )
    .await
    .unwrap_err();
    assert!(matches!(e, CommandError::Forbidden(_)), "{e}");
    let e = commit(
        &db.state,
        &person("robert"),
        "bill.dispute",
        json!({ "bill_id": b, "disputed_cents": 100, "reason": "x",
                           "evidence_document_id": Uuid::new_v4() }),
    )
    .await
    .unwrap_err();
    assert!(matches!(e, CommandError::NotFound(_)), "{e}");

    let d = dispute(db, &b, 2_000, "fee").await;
    let e = commit(
        &db.state,
        &person("robert"),
        "bill.dispute",
        json!({ "bill_id": b, "disputed_cents": 100, "reason": "again" }),
    )
    .await
    .unwrap_err();
    assert!(matches!(e, CommandError::Conflict(_)), "{e}");

    // Closing twice is an error; credited needs a note.
    let e = commit(
        &db.state,
        &person("robert"),
        "bill.dispute_close",
        json!({ "dispute_id": d, "outcome": "credited" }),
    )
    .await
    .unwrap_err();
    assert!(matches!(e, CommandError::Invalid(_)), "{e}");
    commit(
        &db.state,
        &person("robert"),
        "bill.dispute_close",
        json!({ "dispute_id": d, "outcome": "credited", "note": "credit note CN-1" }),
    )
    .await
    .unwrap();
    let e = commit(
        &db.state,
        &person("robert"),
        "bill.dispute_close",
        json!({ "dispute_id": d, "outcome": "withdrawn" }),
    )
    .await
    .unwrap_err();
    assert!(matches!(e, CommandError::Conflict(_)), "{e}");

    // A released bill can't be disputed.
    let b2 = bill(&db.state, &agent("setup"), &v, "INV-F2", 10_000).await;
    confirm(
        &db.state,
        &person("robert"),
        "bill.release",
        json!({ "bill_id": b2, "pay_elsewhere": true }),
    )
    .await
    .unwrap();
    let e = commit(
        &db.state,
        &person("robert"),
        "bill.dispute",
        json!({ "bill_id": b2, "disputed_cents": 100, "reason": "x" }),
    )
    .await
    .unwrap_err();
    assert!(matches!(e, CommandError::Conflict(_)), "{e}");
    s.db.drop().await;
}

#[path = "bill_disputes/credits.rs"]
mod credits;
