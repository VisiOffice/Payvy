//! Several cards per vendor, scoped to purchase orders, and replacing
//! a bank token in place. Against a real database and a fake Mercury;
//! no real bank is called.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axum::Json;
use axum::extract::{Path, RawQuery, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use payvy_server::Actor;
use payvy_server::commands::{CommandError, Mode};
use payvy_server::secrets::Sealer;
use payvy_server::{Bank, payment_worker};
use serde_json::{Value, json};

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

async fn db() -> Option<(TestDb, Fake)> {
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
    let r = commit(&db.state, &person("admin"), "person.add",
                   json!({ "email": "robert@example.com", "name": "Robert", "actor": "robert", "roles": ["admin"] })).await;
    if let Err(e) = r {
        assert!(matches!(e, CommandError::Conflict(_)), "{e}");
    }
    Some((db, fake))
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

#[tokio::test]
async fn two_cards_on_two_pos_pair_per_card_even_at_the_same_amount() {
    let Some((db, fake)) = db().await else { return };
    connect(&db).await;
    let v = acme(&db).await;
    let po_a = active_po(&db, &v, "PO-A", 100_000).await;
    let po_b = active_po(&db, &v, "PO-B", 100_000).await;
    link(&db, &v, CARD_A, Some(vec![&po_a])).await;
    link(&db, &v, CARD_B, Some(vec![&po_b])).await;

    let b1 = bill(&db.state, &agent("setup"), &v, "inv-a", 75_000).await;
    let b2 = bill(&db.state, &agent("setup"), &v, "inv-b", 75_000).await;
    allocate(&db, &b1, &po_a, 75_000).await;
    allocate(&db, &b2, &po_b, 75_000).await;
    assert_eq!(
        get_bill(&db, &b1).await["card_on_file"]["card"]["last_four"],
        "4242"
    );
    assert_eq!(
        get_bill(&db, &b2).await["card_on_file"]["card"]["last_four"],
        "1111"
    );

    confirm(
        &db.state,
        &person("robert"),
        "bill.release",
        json!({ "bill_id": b1 }),
    )
    .await
    .unwrap();
    confirm(
        &db.state,
        &person("robert"),
        "bill.release",
        json!({ "bill_id": b2 }),
    )
    .await
    .unwrap();
    fake.charge("chg-a", CARD_A, 750.0);
    fake.charge("chg-b", CARD_B, 750.0);
    sync(&db).await;
    // Same amount on both: per card, each pairing is plain.
    assert_eq!(get_bill(&db, &b1).await["bill"]["state"], "paid");
    assert_eq!(get_bill(&db, &b2).await["bill"]["state"], "paid");
    db.drop().await;
}

#[tokio::test]
async fn a_bill_on_two_pos_with_different_cards_is_ambiguous() {
    let Some((db, _fake)) = db().await else {
        return;
    };
    connect(&db).await;
    // An automatic-pay vendor, to prove the step itself waits.
    let v = vendor(&db.state, &person("robert"), "Ambiguous Co").await;
    set_workflow(
        &db.state,
        &agent("setup"),
        Some(&v),
        json!([{ "id": "pay", "type": "pay", "release": "auto" }]),
    )
    .await;
    let po_a = active_po(&db, &v, "PO-A2", 100_000).await;
    let po_b = active_po(&db, &v, "PO-B2", 100_000).await;
    link(&db, &v, CARD_A, Some(vec![&po_a])).await;
    link(&db, &v, CARD_B, Some(vec![&po_b])).await;
    let b = bill(&db.state, &agent("setup"), &v, "inv-amb", 60_000).await;
    confirm(
        &db.state,
        &agent("setup"),
        "po.match_apply",
        json!({
            "bill_id": b,
            "allocations": [
                { "po_id": po_a, "amount_cents": 30_000 },
                { "po_id": po_b, "amount_cents": 30_000 },
            ],
        }),
    )
    .await
    .unwrap();

    let got = get_bill(&db, &b).await;
    assert_eq!(got["progress"]["status"], "awaiting_release");
    let reason = format!("{:?}", got["progress"]);
    assert!(
        reason.contains("4242") && reason.contains("PO-A2"),
        "{reason}"
    );
    assert_eq!(
        got["card_on_file"]["ambiguous_cards"]
            .as_array()
            .unwrap()
            .len(),
        2
    );

    // A person's release is refused too, naming the cards and POs.
    let e = confirm(
        &db.state,
        &person("robert"),
        "bill.release",
        json!({ "bill_id": b }),
    )
    .await
    .unwrap_err();
    assert!(
        e.to_string().contains("4242") && e.to_string().contains("PO-A2"),
        "{e}"
    );
    // And auto-pay never picks it up.
    let e = commit(
        &db.state,
        &agent("setup"),
        "bill.auto_pay",
        json!({ "bill_id": b }),
    )
    .await
    .unwrap_err();
    assert!(matches!(e, CommandError::Conflict(_)), "{e}");
    db.drop().await;
}

#[tokio::test]
async fn general_and_scoped_cards_resolve_by_po() {
    let Some((db, _fake)) = db().await else {
        return;
    };
    connect(&db).await;
    let v = acme(&db).await;
    let po_a = active_po(&db, &v, "PO-G1", 100_000).await;
    link(&db, &v, CARD_B, None).await; // general
    link(&db, &v, CARD_A, Some(vec![&po_a])).await; // scoped

    let on_po = bill(&db.state, &agent("setup"), &v, "inv-g1", 10_000).await;
    allocate(&db, &on_po, &po_a, 10_000).await;
    assert_eq!(
        get_bill(&db, &on_po).await["card_on_file"]["card"]["last_four"],
        "4242"
    );

    let off_po = bill(&db.state, &agent("setup"), &v, "inv-g2", 10_000).await;
    assert_eq!(
        get_bill(&db, &off_po).await["card_on_file"]["card"]["last_four"],
        "1111"
    );
    db.drop().await;
}

#[tokio::test]
async fn only_scoped_cards_a_bill_elsewhere_pays_the_payee() {
    let Some((db, fake)) = db().await else { return };
    connect(&db).await;
    let v = acme(&db).await;
    accept_payee(&db, &v).await;
    let po_a = active_po(&db, &v, "PO-S1", 100_000).await;
    link(&db, &v, CARD_A, Some(vec![&po_a])).await;

    // Not on the scoped PO: behaves as no card, the transfer goes out.
    let b = bill(&db.state, &agent("setup"), &v, "inv-s1", 10_000).await;
    let rel = confirm(
        &db.state,
        &person("robert"),
        "bill.release",
        json!({ "bill_id": b }),
    )
    .await
    .unwrap();
    assert!(rel["result"]["payment_plan"].is_object(), "{rel}");
    fake.set_status("txn-1", "sent");
    db.advance(1);
    payment_worker::tick(&db.state).await.unwrap();
    assert_eq!(get_bill(&db, &b).await["bill"]["state"], "paid");
    db.drop().await;
}

#[tokio::test]
async fn scope_constraints_and_refusals() {
    let Some((db, _fake)) = db().await else {
        return;
    };
    connect(&db).await;
    let v = acme(&db).await;
    let other = vendor(&db.state, &person("robert"), "Other Co").await;
    let po_a = active_po(&db, &v, "PO-C1", 100_000).await;
    let po_other = active_po(&db, &other, "PO-C2", 100_000).await;

    // A PO of another vendor.
    let e = commit(
        &db.state,
        &person("robert"),
        "vendor.link_card",
        json!({ "vendor_id": v, "card_id": CARD_A, "po_ids": [po_other] }),
    )
    .await
    .unwrap_err();
    assert!(e.to_string().contains("another vendor"), "{e}");

    let card_a = link(&db, &v, CARD_A, Some(vec![&po_a])).await;
    // One active card per PO.
    let e = commit(
        &db.state,
        &person("robert"),
        "vendor.link_card",
        json!({ "vendor_id": v, "card_id": CARD_B, "po_ids": [po_a] }),
    )
    .await
    .unwrap_err();
    assert!(e.to_string().contains("already has card"), "{e}");

    // The general card replaces; set_pos back to general refuses while one is active.
    let card_b = link(&db, &v, CARD_B, None).await;
    let e = commit(
        &db.state,
        &person("robert"),
        "vendor.card_set_pos",
        json!({ "vendor_card_id": card_a, "po_ids": [] }),
    )
    .await
    .unwrap_err();
    assert!(e.to_string().contains("general card"), "{e}");

    // Agent keys are refused on each person-only command.
    for (name, input) in [
        (
            "vendor.link_card",
            json!({ "vendor_id": v, "card_id": CARD_B }),
        ),
        (
            "vendor.card_set_pos",
            json!({ "vendor_card_id": card_b, "po_ids": [] }),
        ),
        (
            "vendor.unlink_card",
            json!({ "vendor_id": v, "vendor_card_id": card_b, "reason": "x" }),
        ),
    ] {
        let e = commit(&db.state, &agent("setup"), name, input)
            .await
            .unwrap_err();
        assert!(matches!(e, CommandError::PersonOnly(_)), "{name}: {e}");
    }

    // Another company sees none of it.
    let other_org = db.add_org().await;
    let outsider = Actor::administrator(other_org, "outsider");
    let e = commit(
        &db.state,
        &outsider,
        "vendor.card_set_pos",
        json!({ "vendor_card_id": card_a, "po_ids": [] }),
    )
    .await
    .unwrap_err();
    assert!(matches!(e, CommandError::NotFound(_)), "{e}");
    db.drop().await;
}

#[tokio::test]
async fn unlink_and_rescope_are_refused_under_a_released_unpaid_bill() {
    let Some((db, fake)) = db().await else { return };
    connect(&db).await;
    let v = acme(&db).await;
    let po_a = active_po(&db, &v, "PO-U1", 100_000).await;
    let card_a = link(&db, &v, CARD_A, Some(vec![&po_a])).await;
    let b = bill(&db.state, &agent("setup"), &v, "inv-u1", 20_000).await;
    allocate(&db, &b, &po_a, 20_000).await;
    confirm(
        &db.state,
        &person("robert"),
        "bill.release",
        json!({ "bill_id": b }),
    )
    .await
    .unwrap();

    let e = commit(
        &db.state,
        &person("robert"),
        "vendor.unlink_card",
        json!({ "vendor_id": v, "vendor_card_id": card_a, "reason": "switching" }),
    )
    .await
    .unwrap_err();
    assert!(e.to_string().contains("inv-u1"), "{e}");
    let e = commit(
        &db.state,
        &person("robert"),
        "vendor.card_set_pos",
        json!({ "vendor_card_id": card_a, "po_ids": [] }),
    )
    .await
    .unwrap_err();
    assert!(e.to_string().contains("inv-u1"), "{e}");

    // Once the charge pays it, unlinking works.
    fake.charge("chg-u", CARD_A, 200.0);
    sync(&db).await;
    assert_eq!(get_bill(&db, &b).await["bill"]["state"], "paid");
    commit(
        &db.state,
        &person("robert"),
        "vendor.unlink_card",
        json!({ "vendor_id": v, "vendor_card_id": card_a, "reason": "switching" }),
    )
    .await
    .unwrap();
    db.drop().await;
}

#[tokio::test]
async fn replacing_the_token_keeps_payees_and_cards() {
    let Some((db, fake)) = db().await else { return };
    connect(&db).await;
    let v = acme(&db).await;
    accept_payee(&db, &v).await;
    let before = commit(&db.state, &person("robert"), "bank.get", json!({}))
        .await
        .unwrap();
    let connection_id = before["result"]["connection"]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    // Preview reads the new token and changes nothing.
    let prev = payvy_server::commands::run(
        &db.state,
        &person("robert"),
        "bank.replace_token",
        json!({ "token": TOKEN2 }),
        Mode::Preview,
    )
    .await
    .unwrap();
    assert_eq!(prev["result"]["would_replace_token"], true);

    confirm(
        &db.state,
        &person("robert"),
        "bank.replace_token",
        json!({ "token": TOKEN2 }),
    )
    .await
    .unwrap();
    let after = commit(&db.state, &person("robert"), "bank.get", json!({}))
        .await
        .unwrap();
    assert_eq!(
        after["result"]["connection"]["id"], connection_id,
        "the same connection row"
    );

    // A payment goes out under the new token; then a card linked and
    // synced works with it too.
    let b = bill(&db.state, &agent("setup"), &v, "inv-t1", 10_000).await;
    confirm(
        &db.state,
        &person("robert"),
        "bill.release",
        json!({ "bill_id": b }),
    )
    .await
    .unwrap();
    assert_eq!(
        fake.last_auth().as_deref(),
        Some(format!("Bearer {TOKEN2}").as_str())
    );
    link(&db, &v, CARD_A, None).await;
    fake.charge("chg-t", CARD_A, 100.0);
    sync(&db).await; // reads cards/charges with the new token; no refusal

    // A token for a different account is refused toward bank.connect.
    let e = confirm(
        &db.state,
        &person("robert"),
        "bank.replace_token",
        json!({ "token": TOKEN3 }),
    )
    .await
    .unwrap_err();
    assert!(e.to_string().contains("bank.connect"), "{e}");

    // Connecting again for the same account points at replace_token.
    let e = commit(
        &db.state,
        &person("robert"),
        "bank.connect",
        json!({ "provider": "mercury", "token": TOKEN2, "mode": "direct", "account_id": ACCOUNT }),
    )
    .await
    .unwrap_err();
    assert!(e.to_string().contains("bank.replace_token"), "{e}");
    let prev = payvy_server::commands::run(&db.state, &person("robert"), "bank.connect",
        json!({ "provider": "mercury", "token": TOKEN2, "mode": "direct", "account_id": ACCOUNT, "replace": true }),
        Mode::Preview).await.unwrap();
    assert_eq!(prev["result"]["detaches"]["accepted_payees"], 1);
    assert_eq!(prev["result"]["detaches"]["cards_on_file"], 1);

    // No token material anywhere in events.
    let events = commit(
        &db.state,
        &agent("reader"),
        "event.list",
        json!({ "limit": 200 }),
    )
    .await
    .unwrap();
    let text = events.to_string();
    assert!(text.contains("bank.token_replaced"), "{text}");
    assert!(
        !text.contains(TOKEN2) && !text.contains(TOKEN),
        "a token leaked into events"
    );
    db.drop().await;
}

#[tokio::test]
async fn an_ambiguous_bill_releases_to_pay_another_way() {
    let Some((db, fake)) = db().await else { return };
    connect(&db).await;
    let v = acme(&db).await;
    let po_a = active_po(&db, &v, "PO-W1", 100_000).await;
    let po_b = active_po(&db, &v, "PO-W2", 100_000).await;
    link(&db, &v, CARD_A, Some(vec![&po_a])).await;
    link(&db, &v, CARD_B, Some(vec![&po_b])).await;

    async fn two_po_bill(db: &TestDb, v: &str, po_a: &str, po_b: &str, inv: &str) -> String {
        let b = bill(&db.state, &agent("setup"), v, inv, 60_000).await;
        confirm(
            &db.state,
            &agent("setup"),
            "po.match_apply",
            json!({
                "bill_id": b,
                "allocations": [
                    { "po_id": po_a, "amount_cents": 30_000 },
                    { "po_id": po_b, "amount_cents": 30_000 },
                ],
            }),
        )
        .await
        .unwrap();
        b
    }

    // Pay elsewhere: released, nothing sent, then marked paid.
    let b1 = two_po_bill(&db, &v, &po_a, &po_b, "inv-w1").await;
    let rel = confirm(
        &db.state,
        &person("robert"),
        "bill.release",
        json!({ "bill_id": b1, "pay_elsewhere": true }),
    )
    .await
    .unwrap();
    assert!(rel["result"]["payment_plan"].is_null(), "{rel}");
    assert!(
        fake.0.lock().unwrap().transactions.is_empty(),
        "nothing was sent to the bank"
    );
    confirm(
        &db.state,
        &person("robert"),
        "bill.mark_paid",
        json!({ "bill_id": b1, "paid_on": "2027-01-16", "method": "ach" }),
    )
    .await
    .unwrap();
    assert_eq!(get_bill(&db, &b1).await["bill"]["state"], "paid");

    // A charge does not pair automatically with an ambiguous bill, but a
    // person can still match it by hand.
    let b2 = two_po_bill(&db, &v, &po_a, &po_b, "inv-w2").await;
    confirm(
        &db.state,
        &person("robert"),
        "bill.release",
        json!({ "bill_id": b2, "pay_elsewhere": true }),
    )
    .await
    .unwrap();
    fake.charge("chg-w2", CARD_A, 600.0);
    sync(&db).await;
    let after_sync = get_bill(&db, &b2).await;
    assert_eq!(
        after_sync["bill"]["state"], "open",
        "no automatic pairing: {after_sync}"
    );
    let vendor_view = commit(
        &db.state,
        &person("robert"),
        "vendor.get",
        json!({ "vendor_id": v }),
    )
    .await
    .unwrap();
    let charge_id = vendor_view["result"]["card_charges"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["transaction_id"] == "chg-w2")
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    commit(
        &db.state,
        &person("robert"),
        "card.match_charge",
        json!({ "charge_id": charge_id, "bill_id": b2 }),
    )
    .await
    .unwrap();
    assert_eq!(get_bill(&db, &b2).await["bill"]["state"], "paid");
    db.drop().await;
}

#[tokio::test]
async fn replacing_a_token_deletes_the_old_webhook_with_the_new_token() {
    let Some((db, fake)) = db().await else { return };
    // Production environment: only production connections get a webhook.
    commit(&db.state, &person("robert"), "bank.connect",
           json!({ "provider": "mercury", "token": TOKEN, "environment": "production", "mode": "direct", "account_id": ACCOUNT })).await.unwrap();
    assert_eq!(fake.live_webhooks(), ["wh-1".to_string()]);

    // The old token is revoked at Mercury: deleting with it would fail.
    fake.revoke_old();
    confirm(
        &db.state,
        &person("robert"),
        "bank.replace_token",
        json!({ "token": TOKEN2 }),
    )
    .await
    .unwrap();

    assert_eq!(
        fake.deleted(),
        [("wh-1".to_string(), format!("Bearer {TOKEN2}"))]
    );
    assert_eq!(
        fake.live_webhooks(),
        ["wh-2".to_string()],
        "one webhook remains"
    );
    let after = commit(&db.state, &person("robert"), "bank.get", json!({}))
        .await
        .unwrap();
    assert_eq!(after["result"]["connection"]["webhook_id"], "wh-2");
    db.drop().await;
}

#[tokio::test]
async fn a_site_card_follows_the_next_period_and_specific_po_wins() {
    let Some((db, fake)) = db().await else { return };
    connect(&db).await;
    let v = acme(&db).await;
    let site = commit(
        &db.state,
        &agent("setup"),
        "site.create",
        json!({"vendor_id":v,"name":"Warehouse","service_address":"75 First Street"}),
    )
    .await
    .unwrap()["result"]["site"]["id"]
        .clone();
    let k = link(&db, &v, CARD_A, None).await;
    commit(
        &db.state,
        &person("robert"),
        "vendor.card_set_sites",
        json!({"vendor_card_id":k,"site_ids":[site]}),
    )
    .await
    .unwrap();
    for (n, expected) in [("A", "4242"), ("B", "4242"), ("C", "1111")] {
        let po=commit(&db.state,&agent("setup"),"po.create",json!({"vendor_id":v,"po_number":n,"owner":"robert","authorized_cents":20000,"service_address":"75 First St."})).await.unwrap()["result"]["id"].as_str().unwrap().to_owned();
        commit(
            &db.state,
            &person("robert"),
            "po.activate",
            json!({"po_id":po}),
        )
        .await
        .unwrap();
        if n == "C" {
            link(&db, &v, CARD_B, Some(vec![&po])).await;
        }
        let b = bill(&db.state, &agent("setup"), &v, n, 10000).await;
        allocate(&db, &b, &po, 10000).await;
        assert_eq!(
            get_bill(&db, &b).await["card_on_file"]["card"]["last_four"],
            expected
        );
        confirm(
            &db.state,
            &person("robert"),
            "bill.release",
            json!({"bill_id":b}),
        )
        .await
        .unwrap();
        let card = if n == "C" { CARD_B } else { CARD_A };
        fake.charge(&format!("charge-{n}"), card, 100.0);
        sync(&db).await;
        assert_eq!(get_bill(&db, &b).await["bill"]["state"], "paid");
    }
    db.drop().await;
}

#[tokio::test]
async fn two_distinct_site_cards_hold_a_split_bill_and_agents_cannot_redirect_an_allocated_bill() {
    let Some((db, _)) = db().await else { return };
    connect(&db).await;
    let v = acme(&db).await;
    let mut pos = Vec::new();
    let mut sites = Vec::new();
    for (i, card) in [CARD_A, CARD_B].iter().enumerate() {
        let address = format!("{} Lake Rd", i + 1);
        let site = commit(
            &db.state,
            &agent("setup"),
            "site.create",
            json!({"vendor_id":v,"name":format!("Unit {i}"),"service_address":address}),
        )
        .await
        .unwrap()["result"]["site"]["id"]
            .clone();
        commit(
            &db.state,
            &person("robert"),
            "vendor.link_card",
            json!({"vendor_id":v,"card_id":card,"site_ids":[site]}),
        )
        .await
        .unwrap();
        let po = active_po(&db, &v, &format!("Mixed-{i}"), 10000).await;
        commit(
            &db.state,
            &agent("setup"),
            "po.set_site",
            json!({"po_id":po,"site_id":site,"reason":"Contract confirmed"}),
        )
        .await
        .unwrap();
        pos.push(po);
        sites.push(site);
    }
    let b = bill(&db.state, &agent("setup"), &v, "mix", 10000).await;
    allocate(&db, &b, &pos[0], 5000).await;
    let err = commit(
        &db.state,
        &agent("setup"),
        "po.set_site",
        json!({"po_id":pos[0],"site_id":sites[1],"reason":"move"}),
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("person must change"), "{err}");
    confirm(
        &db.state,
        &agent("setup"),
        "po.match_apply",
        json!({"bill_id":b,"allocations":[{"po_id":pos[1],"amount_cents":5000}]}),
    )
    .await
    .unwrap();
    let got = get_bill(&db, &b).await;
    assert!(got["purchase_orders"]["site"].is_null());
    assert_eq!(
        got["card_on_file"]["ambiguous_cards"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert!(
        confirm(
            &db.state,
            &person("robert"),
            "bill.release",
            json!({"bill_id":b})
        )
        .await
        .is_err()
    );
    db.drop().await;
}
