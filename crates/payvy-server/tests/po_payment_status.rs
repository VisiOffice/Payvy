//! Reading a PO's payment status back from the system that sent it:
//! `po.get` by the source's own key with bills/paid, and `event.list`
//! read forward from a cursor. Through commands only, with a fake bank.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axum::Json;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use payvy_server::commands::CommandError;
use payvy_server::secrets::Sealer;
use payvy_server::{Actor, Bank, payment_worker};
use serde_json::{Value, json};

mod common;
use common::{TestDb, agent, bill, commit, confirm, person, set_workflow, vendor};

const TOKEN: &str = "secret-token:acme_sandbox_good";
const ACCOUNT: &str = "acc-ops";
const RECIPIENT: &str = "rcp-acme";

// ── Fake Mercury (direct mode) ──────────────────────────────────────────────

#[derive(Default)]
struct Bank0 {
    transactions: HashMap<String, Value>,
    next: usize,
}

#[derive(Clone, Default)]
struct Fake(Arc<Mutex<Bank0>>);

impl Fake {
    fn set_status(&self, id: &str, status: &str) {
        self.0.lock().unwrap().transactions.get_mut(id).unwrap()["status"] = json!(status);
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

async fn get_transaction(State(f): State<Fake>, Path((_, id)): Path<(String, String)>) -> Reply {
    match f.0.lock().unwrap().transactions.get(&id) {
        Some(t) => (StatusCode::OK, Json(t.clone())),
        None => (StatusCode::NOT_FOUND, Json(json!({}))),
    }
}

async fn fake_bank(db: &mut TestDb) -> Fake {
    let fake = Fake::default();
    let app = axum::Router::new()
        .route("/accounts", get(accounts))
        .route("/recipients", get(recipients))
        .route("/recipient/{id}", get(get_recipient))
        .route("/account/{account}/transactions", post(send))
        .route("/account/{account}/transaction/{id}", get(get_transaction))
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
    db.state = db.state.clone().with_bank(Bank {
        ramp: None,
        sealer: Sealer::from_hex(&"5a".repeat(32)).unwrap(),
        mercury_production: base.clone(),
        mercury_sandbox: base.clone(),
        rho_production: base.clone(),
        rho_sandbox: base,
        airwallex: payvy_server::AirwallexConfig::default(),
        webhook_base: None,
        outbound_ips: vec![],
    });
    fake
}

async fn connect_bank(db: &TestDb) {
    commit(
        &db.state,
        &person("robert"),
        "bank.connect",
        json!({ "provider": "mercury", "token": TOKEN, "mode": "direct", "account_id": ACCOUNT }),
    )
    .await
    .unwrap();
}

async fn accept_payee(db: &TestDb, vendor_id: &str) {
    let p = commit(
        &db.state,
        &agent("claude-ap"),
        "vendor.propose_payee",
        json!({ "vendor_id": vendor_id, "recipient_id": RECIPIENT, "method": "ach" }),
    )
    .await
    .unwrap();
    let id = p["result"]["proposal"]["id"].as_str().unwrap().to_owned();
    commit(
        &db.state,
        &person("robert"),
        "vendor.accept_payee",
        json!({ "proposal_id": id }),
    )
    .await
    .unwrap();
}

// ── PO fixtures ─────────────────────────────────────────────────────────────

async fn po_on(db: &TestDb) {
    commit(
        &db.state,
        &person("admin"),
        "po.configure",
        json!({ "enabled": true }),
    )
    .await
    .unwrap();
}

async fn add_person(db: &TestDb, actor: &str, roles: Value) {
    let r = commit(&db.state, &person("admin"), "person.add",
                   json!({ "email": format!("{actor}@example.com"), "name": actor, "actor": actor, "roles": roles }))
        .await;
    if let Err(e) = r {
        assert!(matches!(e, CommandError::Conflict(_)), "{e}");
    }
}

/// An active PO sent by the "orders" system under its own key.
async fn active_po(db: &TestDb, vendor_id: &str, number: &str, ext_id: &str, cents: i64) -> String {
    add_person(db, "robert", json!(["admin"])).await;
    let created = commit(
        &db.state,
        &agent("orders"),
        "po.create",
        json!({
            "vendor_id": vendor_id, "po_number": number, "owner": "robert",
            "authorized_cents": cents, "external_source": "orders", "external_id": ext_id,
        }),
    )
    .await
    .unwrap();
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

async fn match_bill(db: &TestDb, bill_id: &str, po_id: &str, cents: i64) {
    confirm(
        &db.state,
        &agent("orders"),
        "po.match_apply",
        json!({ "bill_id": bill_id, "allocations": [{ "po_id": po_id, "amount_cents": cents }] }),
    )
    .await
    .unwrap();
}

async fn po_get(db: &TestDb, input: Value) -> Value {
    commit(&db.state, &agent("orders"), "po.get", input)
        .await
        .unwrap()["result"]
        .clone()
}

/// Releases a bill to be paid elsewhere, then records it paid.
async fn mark_paid(db: &TestDb, bill_id: &str, method: &str, reference: &str) {
    confirm(
        &db.state,
        &person("robert"),
        "bill.release",
        json!({ "bill_id": bill_id, "pay_elsewhere": true }),
    )
    .await
    .unwrap();
    confirm(&db.state, &person("robert"), "bill.mark_paid",
            json!({ "bill_id": bill_id, "paid_on": "2027-01-16", "method": method, "reference": reference }))
        .await.unwrap();
}

#[tokio::test]
async fn po_get_by_external_key_matches_by_id_and_validates_the_form() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    po_on(&db).await;
    let v = vendor(&db.state, &person("robert"), "Acme Supply").await;
    let po = active_po(&db, &v, "PO-1", "ord-1", 100_000).await;

    let by_id = po_get(&db, json!({ "po_id": po })).await;
    let by_key = po_get(
        &db,
        json!({ "external_source": "orders", "external_id": "ord-1" }),
    )
    .await;
    assert_eq!(by_key["id"], by_id["id"]);
    assert_eq!(by_key["po_number"], "PO-1");
    assert_eq!(by_key["bills"], json!([]));
    assert_eq!(by_key["paid_cents"], 0);
    assert_eq!(by_key["paid_in_full"], false);

    let e = commit(
        &db.state,
        &agent("orders"),
        "po.get",
        json!({ "external_source": "orders", "external_id": "ord-nope" }),
    )
    .await
    .unwrap_err();
    assert!(matches!(e, CommandError::NotFound(_)), "{e}");
    for input in [
        json!({ "po_id": po, "external_source": "orders", "external_id": "ord-1" }),
        json!({ "po_id": po, "external_source": "orders" }),
        json!({}),
    ] {
        let e = commit(&db.state, &agent("orders"), "po.get", input)
            .await
            .unwrap_err();
        assert!(matches!(e, CommandError::Invalid(_)), "{e}");
    }
    db.drop().await;
}

#[tokio::test]
async fn a_reserved_unpaid_bill_is_listed_with_no_paid() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    po_on(&db).await;
    let v = vendor(&db.state, &person("robert"), "Acme Supply").await;
    let po = active_po(&db, &v, "PO-2", "ord-2", 100_000).await;
    let b = bill(&db.state, &agent("orders"), &v, "inv-1", 40_000).await;
    match_bill(&db, &b, &po, 40_000).await;

    let got = po_get(
        &db,
        json!({ "external_source": "orders", "external_id": "ord-2" }),
    )
    .await;
    assert_eq!(got["bills"].as_array().unwrap().len(), 1);
    let row = &got["bills"][0];
    assert_eq!(row["bill_id"], b);
    assert_eq!(row["invoice_number"], "inv-1");
    assert_eq!(row["amount_cents"], 40_000);
    assert_eq!(row["allocated_cents"], 40_000);
    assert_eq!(row["status"], "awaiting_release");
    assert!(row["paid"].is_null());
    assert_eq!(got["paid_cents"], 0);
    assert_eq!(got["paid_in_full"], false);

    // bill.get names the PO by the source's own key, for the event reader.
    let detail = commit(
        &db.state,
        &agent("orders"),
        "bill.get",
        json!({ "bill_id": b }),
    )
    .await
    .unwrap();
    let alloc = &detail["result"]["purchase_orders"]["allocations"][0];
    assert_eq!(alloc["po_id"], po);
    assert_eq!(alloc["po_number"], "PO-2");
    assert_eq!(alloc["external_source"], "orders");
    assert_eq!(alloc["external_id"], "ord-2");
    assert_eq!(alloc["allocated_cents"], 40_000);
    db.drop().await;
}

#[tokio::test]
async fn paid_through_the_bank_then_returned() {
    let Some(mut db) = TestDb::new().await else {
        return;
    };
    let fake = fake_bank(&mut db).await;
    po_on(&db).await;
    add_person(&db, "robert", json!(["admin"])).await;
    connect_bank(&db).await;
    let v = vendor(&db.state, &person("robert"), "Acme Supply").await;
    set_workflow(
        &db.state,
        &agent("orders"),
        Some(&v),
        json!([{ "id": "pay", "type": "pay", "release": "manual" }]),
    )
    .await;
    accept_payee(&db, &v).await;
    let po = active_po(&db, &v, "PO-3", "ord-3", 100_000).await;
    let b = bill(&db.state, &agent("orders"), &v, "inv-3", 40_000).await;
    match_bill(&db, &b, &po, 40_000).await;

    confirm(
        &db.state,
        &person("robert"),
        "bill.release",
        json!({ "bill_id": b }),
    )
    .await
    .unwrap();
    fake.set_status("txn-1", "sent");
    db.advance(1);
    payment_worker::tick(&db.state).await.unwrap();

    let detail = commit(
        &db.state,
        &person("robert"),
        "bill.get",
        json!({ "bill_id": b }),
    )
    .await
    .unwrap();
    assert_eq!(detail["result"]["bill"]["state"], "paid");
    let got = po_get(&db, json!({ "po_id": po })).await;
    let paid = &got["bills"][0]["paid"];
    assert_eq!(paid["via"], "bank");
    assert_eq!(paid["method"], "ach");
    assert_eq!(paid["reference"], "txn-1");
    assert_eq!(paid["paid_on"], detail["result"]["bill"]["paid_on"]);
    assert!(paid["paid_on"].is_string());
    assert_eq!(got["paid_cents"], 40_000);
    assert_eq!(got["paid_in_full"], false);

    // The ACH comes back: not paid any more, and the share leaves paid_cents.
    fake.set_status("txn-1", "reversed");
    db.advance(1);
    payment_worker::tick(&db.state).await.unwrap();
    let got = po_get(&db, json!({ "po_id": po })).await;
    assert!(got["bills"][0]["paid"].is_null());
    assert_eq!(got["bills"][0]["status"], "awaiting_release");
    assert_eq!(got["paid_cents"], 0);
    db.drop().await;
}

#[tokio::test]
async fn paid_by_an_effective_outside_payment_declaration() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    po_on(&db).await;
    add_person(&db, "robert", json!(["admin"])).await;
    add_person(&db, "alice", json!(["admin"])).await;
    let v = vendor(&db.state, &person("robert"), "Acme Supply").await;
    let po = active_po(&db, &v, "PO-4", "ord-4", 100_000).await;
    let b = bill(&db.state, &agent("orders"), &v, "inv-4", 40_000).await;
    match_bill(&db, &b, &po, 40_000).await;

    let declared = commit(
        &db.state,
        &person("robert"),
        "po.declare_paid",
        json!({
            "po_id": po, "amount_cents": 40_000, "method": "card", "paid_on": "2027-01-15",
            "reference": "AUTH-1", "note": "Vendor charged the card on file by phone",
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
        &person("alice"),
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

    let got = po_get(
        &db,
        json!({ "external_source": "orders", "external_id": "ord-4" }),
    )
    .await;
    let paid = &got["bills"][0]["paid"];
    assert_eq!(paid["via"], "declaration");
    assert_eq!(paid["declaration_id"], decl_id);
    assert_eq!(paid["method"], "card");
    assert_eq!(paid["reference"], "AUTH-1");
    assert_eq!(got["paid_cents"], 40_000);
    db.drop().await;
}

#[tokio::test]
async fn marked_paid_by_a_person() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    po_on(&db).await;
    let v = vendor(&db.state, &person("robert"), "Acme Supply").await;
    let po = active_po(&db, &v, "PO-5", "ord-5", 100_000).await;
    let b = bill(&db.state, &agent("orders"), &v, "inv-5", 40_000).await;
    match_bill(&db, &b, &po, 40_000).await;
    mark_paid(&db, &b, "check", "CHK-9").await;

    let got = po_get(&db, json!({ "po_id": po })).await;
    let paid = &got["bills"][0]["paid"];
    assert_eq!(paid["via"], "mark_paid");
    assert_eq!(paid["method"], "check");
    assert_eq!(paid["reference"], "CHK-9");
    assert_eq!(paid["paid_on"], "2027-01-16");
    assert_eq!(got["bills"][0]["status"], "paid");
    db.drop().await;
}

#[tokio::test]
async fn paid_in_full_only_when_every_bill_is_paid() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    po_on(&db).await;
    let v = vendor(&db.state, &person("robert"), "Acme Supply").await;
    let po = active_po(&db, &v, "PO-6", "ord-6", 100_000).await;
    let b1 = bill(&db.state, &agent("orders"), &v, "inv-6a", 40_000).await;
    let b2 = bill(&db.state, &agent("orders"), &v, "inv-6b", 60_000).await;
    match_bill(&db, &b1, &po, 40_000).await;
    match_bill(&db, &b2, &po, 60_000).await;

    mark_paid(&db, &b1, "ach", "A-1").await;
    let got = po_get(&db, json!({ "po_id": po })).await;
    assert_eq!(got["paid_cents"], 40_000);
    assert_eq!(got["paid_in_full"], false);

    mark_paid(&db, &b2, "ach", "A-2").await;
    let got = po_get(&db, json!({ "po_id": po })).await;
    assert_eq!(got["paid_cents"], 100_000);
    assert_eq!(got["paid_in_full"], true);
    db.drop().await;
}

#[tokio::test]
async fn a_bill_split_across_two_pos_reports_only_each_share() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    po_on(&db).await;
    let v = vendor(&db.state, &person("robert"), "Acme Supply").await;
    let po1 = active_po(&db, &v, "PO-7a", "ord-7a", 100_000).await;
    let po2 = active_po(&db, &v, "PO-7b", "ord-7b", 100_000).await;
    let b = bill(&db.state, &agent("orders"), &v, "inv-7", 60_000).await;
    confirm(
        &db.state,
        &agent("orders"),
        "po.match_apply",
        json!({
            "bill_id": b,
            "allocations": [
                { "po_id": po1, "amount_cents": 25_000 },
                { "po_id": po2, "amount_cents": 35_000 },
            ],
        }),
    )
    .await
    .unwrap();
    mark_paid(&db, &b, "ach", "SPLIT-1").await;

    for (po, share) in [(&po1, 25_000), (&po2, 35_000)] {
        let got = po_get(&db, json!({ "po_id": po })).await;
        assert_eq!(got["bills"][0]["allocated_cents"], share);
        assert_eq!(got["bills"][0]["amount_cents"], 60_000);
        assert_eq!(got["paid_cents"], share);
        assert_eq!(got["paid_in_full"], false);
    }
    db.drop().await;
}

async fn events(db: &TestDb, input: Value) -> Value {
    commit(&db.state, &agent("orders"), "event.list", input)
        .await
        .unwrap()["result"]
        .clone()
}

#[tokio::test]
async fn event_list_reads_forward_from_a_cursor() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let v = vendor(&db.state, &person("robert"), "Acme Events").await;
    for n in 1..=3 {
        bill(&db.state, &agent("orders"), &v, &format!("ev-{n}"), 10_000).await;
    }

    // Just made, every event is younger than the cursor margin: held back.
    let held = events(&db, json!({ "kinds": ["bill.created"], "after_id": 0 })).await;
    assert_eq!(held["events"], json!([]));
    assert_eq!(held["next_after_id"], 0);

    // The clock passes the margin: the events arrive, oldest first.
    db.advance(1);
    let page1 = events(
        &db,
        json!({ "kinds": ["bill.created"], "after_id": 0, "limit": 2 }),
    )
    .await;
    let ids: Vec<i64> = page1["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["id"].as_i64().unwrap())
        .collect();
    assert_eq!(ids.len(), 2);
    assert!(ids[0] < ids[1], "ascending: {ids:?}");
    assert!(
        page1["events"]
            .as_array()
            .unwrap()
            .iter()
            .all(|e| e["kind"] == "bill.created")
    );
    let cursor = page1["next_after_id"].as_i64().unwrap();
    assert_eq!(cursor, ids[1]);

    let page2 = events(
        &db,
        json!({ "kinds": ["bill.created"], "after_id": cursor }),
    )
    .await;
    assert_eq!(page2["events"].as_array().unwrap().len(), 1);
    let cursor2 = page2["next_after_id"].as_i64().unwrap();
    assert!(cursor2 > cursor);

    // A repeat from the same cursor returns nothing new and does not move.
    let again = events(
        &db,
        json!({ "kinds": ["bill.created"], "after_id": cursor2 }),
    )
    .await;
    assert_eq!(again["events"], json!([]));
    assert_eq!(again["next_after_id"], cursor2);

    // Other kinds are filtered out even when interleaved.
    let none = events(&db, json!({ "kinds": ["bill.paid"], "after_id": 0 })).await;
    assert_eq!(none["events"], json!([]));

    // kinds validation: 1 to 20.
    for bad in [
        json!({ "kinds": [] }),
        json!({ "kinds": vec!["x".to_string(); 21] }),
    ] {
        let e = commit(&db.state, &agent("orders"), "event.list", bad)
            .await
            .unwrap_err();
        assert!(matches!(e, CommandError::Invalid(_)), "{e}");
    }
    db.drop().await;
}

fn tick_seconds(db: &TestDb, seconds: i64) {
    *db.clock.lock().unwrap() += chrono::Duration::seconds(seconds);
}

/// The newest event id right now: the cursor before the events a test makes.
async fn cursor(db: &TestDb) -> i64 {
    let out = events(db, json!({ "limit": 1 })).await;
    out["events"]
        .as_array()
        .unwrap()
        .first()
        .map_or(0, |e| e["id"].as_i64().unwrap())
}

#[tokio::test]
async fn forward_read_stops_at_the_first_young_event() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let base = cursor(&db).await;

    // The lower id carries the younger stamp: the vendor is created with
    // the clock a minute ahead, then the clock comes back for the bill.
    tick_seconds(&db, 60);
    let v = vendor(&db.state, &person("robert"), "Acme Young").await;
    tick_seconds(&db, -60);
    bill(&db.state, &agent("orders"), &v, "ev-young", 10_000).await;
    tick_seconds(&db, 10);

    // The bill's event is old enough, the vendor's is not: a read that
    // returned the bill would move the cursor past the vendor's event
    // and lose it forever, so this read returns nothing.
    let held = events(
        &db,
        json!({ "kinds": ["vendor.created", "bill.created"], "after_id": base }),
    )
    .await;
    assert_eq!(held["events"], json!([]), "{held}");
    assert_eq!(held["next_after_id"], base);

    // Once the clock passes the margin for both, they come back in id order.
    tick_seconds(&db, 56);
    let out = events(
        &db,
        json!({ "kinds": ["vendor.created", "bill.created"], "after_id": base }),
    )
    .await;
    let rows = out["events"].as_array().unwrap();
    assert_eq!(rows.len(), 2, "{out}");
    assert_eq!(rows[0]["kind"], "vendor.created");
    assert_eq!(rows[1]["kind"], "bill.created");
    assert!(rows[0]["id"].as_i64().unwrap() < rows[1]["id"].as_i64().unwrap());
    assert_eq!(out["next_after_id"], rows[1]["id"]);
    db.drop().await;
}

#[tokio::test]
async fn a_young_event_of_an_unasked_kind_still_holds_the_cursor() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let base = cursor(&db).await;

    tick_seconds(&db, 60);
    let v = vendor(&db.state, &person("robert"), "Acme Young").await;
    tick_seconds(&db, -60);
    bill(&db.state, &agent("orders"), &v, "ev-held", 10_000).await;
    tick_seconds(&db, 10);

    // The reader only asked for bill.created, but the young vendor.created
    // ahead of it in id order still holds the cursor back.
    let held = events(&db, json!({ "kinds": ["bill.created"], "after_id": base })).await;
    assert_eq!(held["events"], json!([]), "{held}");
    assert_eq!(held["next_after_id"], base);

    tick_seconds(&db, 56);
    let out = events(&db, json!({ "kinds": ["bill.created"], "after_id": base })).await;
    let rows = out["events"].as_array().unwrap();
    assert_eq!(rows.len(), 1, "{out}");
    assert_eq!(rows[0]["kind"], "bill.created");
    db.drop().await;
}

#[tokio::test]
async fn event_list_without_new_parameters_is_unchanged() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let v = vendor(&db.state, &person("robert"), "Acme Events").await;
    bill(&db.state, &agent("orders"), &v, "ev-plain", 10_000).await;

    let out = events(&db, json!({})).await;
    let list = out["events"].as_array().unwrap();
    assert!(!list.is_empty());
    assert!(
        out.get("next_after_id").is_none(),
        "no cursor keys without after_id: {out}"
    );
    let ids: Vec<i64> = list.iter().map(|e| e["id"].as_i64().unwrap()).collect();
    let mut sorted = ids.clone();
    sorted.sort_unstable_by(|a, b| b.cmp(a));
    assert_eq!(ids, sorted, "newest first");
    db.drop().await;
}

#[tokio::test]
async fn another_company_sees_none_of_it() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    po_on(&db).await;
    let v = vendor(&db.state, &person("robert"), "Acme Supply").await;
    let po = active_po(&db, &v, "PO-8", "ord-8", 100_000).await;
    let b = bill(&db.state, &agent("orders"), &v, "inv-8", 40_000).await;
    match_bill(&db, &b, &po, 40_000).await;

    let other = db.add_org().await;
    let outsider = Actor::administrator(other, "outsider");
    let e = commit(
        &db.state,
        &outsider,
        "po.get",
        json!({ "external_source": "orders", "external_id": "ord-8" }),
    )
    .await
    .unwrap_err();
    assert!(matches!(e, CommandError::NotFound(_)), "{e}");
    let e = commit(&db.state, &outsider, "po.get", json!({ "po_id": po }))
        .await
        .unwrap_err();
    assert!(matches!(e, CommandError::NotFound(_)), "{e}");
    db.advance(1);
    let out = commit(
        &db.state,
        &outsider,
        "event.list",
        json!({ "kinds": ["bill.created"], "after_id": 0 }),
    )
    .await
    .unwrap();
    assert_eq!(out["result"]["events"], json!([]));
    db.drop().await;
}
