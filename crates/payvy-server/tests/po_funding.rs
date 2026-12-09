//! Customer funding on a purchase order: the source key (or a person)
//! records that the customer has paid; a matched bill counts as funded
//! when every PO it is allocated on is funded.

use std::sync::{Arc, Mutex};

use axum::Json;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use payvy_ledger::FakeLedger;
use payvy_server::Actor;
use payvy_server::Bank;
use payvy_server::commands::CommandError;
use payvy_server::secrets::Sealer;
use payvy_store::{ActorKind, DEFAULT_ORG};
use serde_json::{Value, json};
use uuid::Uuid;

mod common;
use common::{TestDb, agent, commit, confirm, person, set_workflow, vendor};

const TOKEN: &str = "secret-token:mercury_sandbox_good";

#[derive(Default)]
struct BankState {
    transfers: Vec<Value>,
}

#[derive(Clone, Default)]
struct FakeBank(Arc<Mutex<BankState>>);

impl FakeBank {
    fn transfers(&self) -> Vec<Value> {
        self.0.lock().unwrap().transfers.clone()
    }
}

type Reply = (StatusCode, Json<Value>);

fn authed(h: &HeaderMap) -> bool {
    h.get("authorization").and_then(|v| v.to_str().ok()) == Some(&format!("Bearer {TOKEN}"))
}

async fn accounts(h: HeaderMap) -> Reply {
    if !authed(&h) {
        return (StatusCode::UNAUTHORIZED, Json(json!({})));
    }
    (
        StatusCode::OK,
        Json(json!({ "accounts": [
            { "id": "acc-checking", "name": "Checking ••2393", "status": "active", "kind": "checking",
              "availableBalance": 100_000.0, "canSendRealTimePayments": false }
        ] })),
    )
}

fn recipient_json() -> Value {
    json!({
        "id": "rec-1",
        "name": "Acme Supply",
        "status": "active",
        "defaultPaymentMethod": "ach",
        "electronicRoutingInfo": {
            "accountNumber": "****4321",
            "routingNumber": "021000021",
            "bankName": "Test Bank",
            "electronicAccountType": "businessChecking"
        }
    })
}

async fn recipients(h: HeaderMap) -> Reply {
    if !authed(&h) {
        return (StatusCode::UNAUTHORIZED, Json(json!({})));
    }
    (
        StatusCode::OK,
        Json(json!({ "recipients": [recipient_json()], "page": {} })),
    )
}

async fn recipient(h: HeaderMap) -> Reply {
    if !authed(&h) {
        return (StatusCode::UNAUTHORIZED, Json(json!({})));
    }
    (StatusCode::OK, Json(recipient_json()))
}

async fn request_send_money(
    State(f): State<FakeBank>,
    h: HeaderMap,
    Json(body): Json<Value>,
) -> Reply {
    if !authed(&h) {
        return (StatusCode::UNAUTHORIZED, Json(json!({})));
    }
    let mut b = f.0.lock().unwrap();
    let id = format!("req-{}", b.transfers.len() + 1);
    b.transfers.push(body.clone());
    (
        StatusCode::OK,
        Json(json!({
            "requestId": id,
            "accountId": "acc-checking",
            "recipientId": body["recipientId"],
            "paymentMethod": body["paymentMethod"],
            "amount": body["amount"],
            "status": "pendingApproval",
            "reviews": [],
            "requestedByUserId": "u1",
            "createdAt": "2026-11-01T12:00:00Z"
        })),
    )
}

async fn setup() -> Option<(TestDb, FakeBank, FakeLedger)> {
    let mut db = TestDb::new().await?;
    let fake_bank = FakeBank::default();
    let fake_ledger = FakeLedger::new();
    let app = axum::Router::new()
        .route("/accounts", get(accounts))
        .route("/recipients", get(recipients))
        .route("/recipient/{id}", get(recipient))
        .route(
            "/account/{account}/request-send-money",
            post(request_send_money),
        )
        .with_state(fake_bank.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let sealer = Sealer::from_hex(&"5a".repeat(32)).unwrap();
    db.state = db
        .state
        .clone()
        .with_bank(Bank {
            ramp: None,
            sealer,
            mercury_production: base.clone(),
            mercury_sandbox: base.clone(),
            rho_production: base.clone(),
            rho_sandbox: base,
            airwallex: payvy_server::AirwallexConfig::default(),
            webhook_base: None,
            outbound_ips: vec![],
        })
        .with_ledger(fake_ledger.clone());

    commit(
        &db.state,
        &person("admin"),
        "po.configure",
        json!({ "enabled": true }),
    )
    .await
    .unwrap();
    for (email, name, actor) in [
        ("robert@example.com", "Robert", "robert"),
        ("alice@example.com", "Alice", "alice"),
    ] {
        commit(
            &db.state,
            &person("admin"),
            "person.add",
            json!({ "email": email, "name": name, "actor": actor, "roles": ["admin"] }),
        )
        .await
        .unwrap();
    }
    commit(
        &db.state,
        &person("robert"),
        "bank.connect",
        json!({ "provider": "mercury", "token": TOKEN, "mode": "request" }),
    )
    .await
    .unwrap();
    Some((db, fake_bank, fake_ledger))
}

async fn setup_vendor_with_payee(db: &TestDb, name: &str, auto_pay: bool) -> String {
    let robert = person("robert");
    let v = vendor(&db.state, &robert, name).await;
    let release = if auto_pay { "auto" } else { "manual" };
    set_workflow(
        &db.state,
        &robert,
        Some(&v),
        json!([{ "id": "pay", "type": "pay", "release": release }]),
    )
    .await;
    let prop = commit(
        &db.state,
        &robert,
        "vendor.propose_payee",
        json!({ "vendor_id": v, "recipient_id": "rec-1", "method": "ach" }),
    )
    .await
    .unwrap();
    let prop_id = prop["result"]["proposal"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    commit(
        &db.state,
        &person("alice"),
        "vendor.accept_payee",
        json!({ "proposal_id": prop_id }),
    )
    .await
    .unwrap();
    v
}

async fn authorize_source(db: &TestDb, vendor_id: &str, source: &str) -> Actor {
    let key_id = db
        .state
        .store
        .insert_api_key(
            DEFAULT_ORG,
            source,
            ActorKind::Agent,
            &payvy_server::hash_key(&format!("{source}-key-{}", Uuid::new_v4())),
        )
        .await
        .unwrap();
    commit(
        &db.state,
        &person("robert"),
        "po.source_authorize",
        json!({
            "source": source,
            "key_id": key_id,
            "vendor_ids": [vendor_id],
            "max_cents": 500_000,
            "owner": "robert",
        }),
    )
    .await
    .unwrap();
    agent(source).with_key(key_id)
}

async fn upsert_active_po(
    db: &TestDb,
    source_actor: &Actor,
    vendor_id: &str,
    po_number: &str,
    ext_id: &str,
    cents: i64,
) -> String {
    let r = commit(
        &db.state,
        source_actor,
        "po.upsert",
        json!({
            "vendor_id": vendor_id,
            "po_number": po_number,
            "external_source": "orders",
            "external_id": ext_id,
            "authorized_cents": cents,
            "lines": [{ "description": "Service", "amount_cents": cents }],
        }),
    )
    .await
    .unwrap();
    assert_eq!(r["result"]["status"], "active");
    r["result"]["id"].as_str().unwrap().to_owned()
}

async fn create_and_match_bill(
    db: &TestDb,
    vendor_id: &str,
    po_id: &str,
    inv: &str,
    cents: i64,
    date: &str,
) -> String {
    let b = commit(
        &db.state,
        &agent("ap-bot"),
        "bill.create",
        json!({
            "vendor_id": vendor_id,
            "invoice_number": inv,
            "invoice_date": date,
            "amount_cents": cents,
        }),
    )
    .await
    .unwrap();
    let bill_id = b["result"]["bill"]["id"].as_str().unwrap().to_owned();
    confirm(
        &db.state,
        &person("robert"),
        "po.match_apply",
        json!({ "bill_id": bill_id, "allocations": [{ "po_id": po_id, "amount_cents": cents }] }),
    )
    .await
    .unwrap();
    bill_id
}

async fn get_bill(db: &TestDb, bill_id: &str) -> Value {
    commit(
        &db.state,
        &person("robert"),
        "bill.get",
        json!({ "bill_id": bill_id }),
    )
    .await
    .unwrap()["result"]
        .clone()
}

async fn set_require_funding(db: &TestDb, vendor_id: &str) {
    commit(
        &db.state,
        &person("robert"),
        "po.set_vendor_settings",
        json!({ "vendor_id": vendor_id, "require_po": false, "require_funding": true }),
    )
    .await
    .unwrap();
}

fn declare(vendor_po: &str, key: &str, status: &str, received: i64) -> Value {
    json!({
        "external_source": "orders", "external_id": vendor_po,
        "event_key": key, "status": status, "received_cents": received,
        "funded_on": "2026-11-03",
    })
}

/// Source key funds the PO; the matched bill loses its funding
/// exception, satisfies wait_for, and auto-pays through the fake bank.
#[tokio::test]
async fn source_key_funds_po_and_bill_auto_pays() {
    let Some((db, bank, _)) = setup().await else {
        return;
    };
    let v = setup_vendor_with_payee(&db, "Funded Vendor", true).await;
    // Add the funding wait in front of the automatic pay step.
    set_workflow(
        &db.state,
        &person("robert"),
        Some(&v),
        json!([
            { "id": "funded", "type": "wait_for", "signal": "customer_funded", "label": "the customer's payment" },
            { "id": "pay", "type": "pay", "release": "auto" },
        ]),
    )
    .await;
    set_require_funding(&db, &v).await;
    let src = authorize_source(&db, &v, "orders").await;
    let po_id = upsert_active_po(&db, &src, &v, "PO-F1", "ext-f1", 200_000).await;
    let bill_id = create_and_match_bill(&db, &v, &po_id, "INV-F1", 75_000, "2026-11-01").await;

    let detail = get_bill(&db, &bill_id).await;
    assert_eq!(
        detail["purchase_orders"]["exception"]["kind"],
        "funding_not_verified"
    );
    assert!(
        detail["purchase_orders"]["exception"]["detail"]
            .as_str()
            .unwrap()
            .contains("PO-F1")
    );
    assert_eq!(detail["purchase_orders"]["customer_funded"], false);
    assert_eq!(detail["progress"]["status"], "waiting_for");

    // Partial does not fund.
    commit(
        &db.state,
        &src,
        "po.declare_funded",
        declare("ext-f1", "pay-1", "partial", 10_000),
    )
    .await
    .unwrap();
    let detail = get_bill(&db, &bill_id).await;
    assert_eq!(
        detail["purchase_orders"]["exception"]["kind"],
        "funding_not_verified"
    );
    let po = commit(
        &db.state,
        &person("robert"),
        "po.get",
        json!({ "po_id": po_id }),
    )
    .await
    .unwrap();
    assert_eq!(po["result"]["funding"]["funded"], false);
    assert_eq!(po["result"]["funding"]["state"], "partial");

    // The same key resent as full updates and funds.
    let upd = commit(
        &db.state,
        &src,
        "po.declare_funded",
        declare("ext-f1", "pay-1", "full", 20_000),
    )
    .await
    .unwrap();
    assert_eq!(upd["result"]["funding"]["status"], "full");
    let detail = get_bill(&db, &bill_id).await;
    assert_eq!(detail["purchase_orders"]["exception"], Value::Null);
    assert_eq!(detail["purchase_orders"]["customer_funded"], true);
    assert_eq!(detail["purchase_orders"]["funded_by"], "purchase_orders");
    assert_eq!(
        detail["purchase_orders"]["allocations"][0]["po_funded"],
        true
    );
    assert_eq!(detail["progress"]["status"], "ready_to_pay");

    // An exact repeat is a marked conflict, not a failure.
    let e = commit(
        &db.state,
        &src,
        "po.declare_funded",
        declare("ext-f1", "pay-1", "full", 20_000),
    )
    .await
    .unwrap_err();
    assert!(matches!(e, CommandError::Conflict(_)), "{e}");
    assert!(e.to_string().starts_with("po_funding_unchanged:"), "{e}");

    // Auto-pay sends it through the fake bank.
    commit(
        &db.state,
        &agent("workflow"),
        "bill.auto_pay",
        json!({ "bill_id": bill_id }),
    )
    .await
    .unwrap();
    assert_eq!(bank.transfers().len(), 1);
    db.drop().await;
}

/// Withdraw before release: the bill waits again and release refuses.
/// Withdraw after payment: the bill stays paid and the funded_withdrawn
/// notice derives on the bill.
#[tokio::test]
async fn withdraw_before_release_waits_and_after_payment_only_notices() {
    let Some((db, bank, _)) = setup().await else {
        return;
    };
    let v = setup_vendor_with_payee(&db, "Withdraw Vendor", false).await;
    set_require_funding(&db, &v).await;
    let src = authorize_source(&db, &v, "orders").await;
    let po_id = upsert_active_po(&db, &src, &v, "PO-F2", "ext-f2", 200_000).await;
    let bill_id = create_and_match_bill(&db, &v, &po_id, "INV-F2", 75_000, "2026-11-01").await;

    commit(
        &db.state,
        &src,
        "po.declare_funded",
        declare("ext-f2", "pay-9", "full", 50_000),
    )
    .await
    .unwrap();
    let detail = get_bill(&db, &bill_id).await;
    assert_eq!(detail["purchase_orders"]["customer_funded"], true);

    // Withdraw: the bill waits again; auto-pay does not pick it up.
    commit(&db.state, &src, "po.withdraw_funded",
        json!({ "external_source": "orders", "external_id": "ext-f2", "event_key": "pay-9", "reason": "customer payment returned" }))
        .await.unwrap();
    let detail = get_bill(&db, &bill_id).await;
    assert_eq!(
        detail["purchase_orders"]["exception"]["kind"],
        "funding_not_verified"
    );
    let e = confirm(
        &db.state,
        &person("robert"),
        "bill.release",
        json!({ "bill_id": bill_id }),
    )
    .await
    .unwrap_err();
    assert!(matches!(e, CommandError::Conflict(_)), "{e}");
    assert!(bank.transfers().is_empty());

    // Withdrawing twice, and reviving the withdrawn key, are refused.
    let e = commit(&db.state, &src, "po.withdraw_funded",
        json!({ "external_source": "orders", "external_id": "ext-f2", "event_key": "pay-9", "reason": "again" }))
        .await.unwrap_err();
    assert!(matches!(e, CommandError::Conflict(_)), "{e}");
    let e = commit(
        &db.state,
        &src,
        "po.declare_funded",
        declare("ext-f2", "pay-9", "full", 50_000),
    )
    .await
    .unwrap_err();
    assert!(matches!(e, CommandError::Conflict(_)), "{e}");
    assert!(e.to_string().starts_with("po_funding_withdrawn:"), "{e}");

    // A person funds it with a new key, the bill is released and
    // marked paid, and the source withdraws after payment.
    commit(&db.state, &person("robert"), "po.declare_funded",
        json!({ "po_id": po_id, "event_key": "pay-10", "status": "full", "received_cents": 50_000, "funded_on": "2026-11-04" }))
        .await.unwrap();
    confirm(
        &db.state,
        &person("robert"),
        "bill.release",
        json!({ "bill_id": bill_id, "pay_elsewhere": true }),
    )
    .await
    .unwrap();
    confirm(
        &db.state,
        &person("robert"),
        "bill.mark_paid",
        json!({ "bill_id": bill_id, "method": "ach", "paid_on": "2026-11-05" }),
    )
    .await
    .unwrap();
    // A day later, so this withdrawal is unambiguously the latest.
    db.advance(1);
    commit(&db.state, &src, "po.withdraw_funded",
        json!({ "external_source": "orders", "external_id": "ext-f2", "event_key": "pay-10", "reason": "refunded after payment" }))
        .await.unwrap();

    // Still paid; the notice shows on the bill, with the reason.
    let detail = get_bill(&db, &bill_id).await;
    assert_eq!(detail["bill"]["state"], "paid");
    assert_eq!(
        detail["purchase_orders"]["funding_withdrawn"]["reason"],
        "refunded after payment"
    );
    assert!(bank.transfers().is_empty());
    db.drop().await;
}

/// The notice is about funding taken away after release. A bill released
/// while funding was not required gets none when the requirement is
/// switched on later, even with an earlier withdrawal on its PO; a
/// full-to-partial correction after release does raise it.
#[tokio::test]
async fn the_notice_needs_funding_taken_away_after_release() {
    let Some((db, bank, _)) = setup().await else {
        return;
    };
    let v = setup_vendor_with_payee(&db, "Notice Vendor", false).await;
    let src = authorize_source(&db, &v, "orders").await;
    let po_id = upsert_active_po(&db, &src, &v, "PO-N1", "ext-n1", 200_000).await;
    let bill_id = create_and_match_bill(&db, &v, &po_id, "INV-N1", 75_000, "2026-11-01").await;

    // Funded and withdrawn before release, while nothing requires funding.
    commit(
        &db.state,
        &src,
        "po.declare_funded",
        declare("ext-n1", "pay-1", "full", 50_000),
    )
    .await
    .unwrap();
    commit(&db.state, &src, "po.withdraw_funded",
        json!({ "external_source": "orders", "external_id": "ext-n1", "event_key": "pay-1", "reason": "returned early" }))
        .await.unwrap();
    db.advance(1);
    confirm(
        &db.state,
        &person("robert"),
        "bill.release",
        json!({ "bill_id": bill_id, "pay_elsewhere": true }),
    )
    .await
    .unwrap();

    // The requirement is switched on afterwards: nothing was withdrawn
    // since the release, so there is no notice anywhere.
    set_require_funding(&db, &v).await;
    let detail = get_bill(&db, &bill_id).await;
    assert!(detail["purchase_orders"]["funding_withdrawn"].is_null());
    let inbox = commit(&db.state, &person("robert"), "inbox.get", json!({}))
        .await
        .unwrap();
    assert_eq!(inbox["result"]["funding_withdrawn"], json!([]));

    // Funded again, then corrected from full to partial after release:
    // that takes funding away, and the notice shows.
    db.advance(1);
    commit(
        &db.state,
        &src,
        "po.declare_funded",
        declare("ext-n1", "pay-2", "full", 50_000),
    )
    .await
    .unwrap();
    let detail = get_bill(&db, &bill_id).await;
    assert!(detail["purchase_orders"]["funding_withdrawn"].is_null());
    db.advance(1);
    commit(
        &db.state,
        &src,
        "po.declare_funded",
        declare("ext-n1", "pay-2", "partial", 20_000),
    )
    .await
    .unwrap();
    let detail = get_bill(&db, &bill_id).await;
    assert!(detail["purchase_orders"]["funding_withdrawn"].is_object());
    let inbox = commit(&db.state, &person("robert"), "inbox.get", json!({}))
        .await
        .unwrap();
    assert_eq!(
        inbox["result"]["funding_withdrawn"][0]["bill_id"],
        json!(bill_id)
    );
    assert!(bank.transfers().is_empty());
    db.drop().await;
}

/// Two POs: funded only when both are. An unmatched bill is not funded
/// by a funded PO of the same vendor; its signal still funds it.
#[tokio::test]
async fn two_pos_and_unmatched_bill() {
    let Some((db, _bank, _)) = setup().await else {
        return;
    };
    let v = setup_vendor_with_payee(&db, "Two PO Vendor", false).await;
    set_require_funding(&db, &v).await;
    let src = authorize_source(&db, &v, "orders").await;
    let po1 = upsert_active_po(&db, &src, &v, "PO-F3", "ext-f3", 200_000).await;
    let po2 = upsert_active_po(&db, &src, &v, "PO-F4", "ext-f4", 200_000).await;

    let b = commit(&db.state, &agent("ap-bot"), "bill.create",
        json!({ "vendor_id": v, "invoice_number": "INV-F3", "invoice_date": "2026-11-01", "amount_cents": 100_000 }))
        .await.unwrap();
    let bill_id = b["result"]["bill"]["id"].as_str().unwrap().to_owned();
    confirm(
        &db.state,
        &person("robert"),
        "po.match_apply",
        json!({ "bill_id": bill_id, "allocations": [
            { "po_id": po1, "amount_cents": 50_000 }, { "po_id": po2, "amount_cents": 50_000 }] }),
    )
    .await
    .unwrap();

    commit(
        &db.state,
        &src,
        "po.declare_funded",
        declare("ext-f3", "p1", "full", 10_000),
    )
    .await
    .unwrap();
    let detail = get_bill(&db, &bill_id).await;
    assert_eq!(detail["purchase_orders"]["customer_funded"], false);
    commit(
        &db.state,
        &src,
        "po.declare_funded",
        declare("ext-f4", "p2", "full", 10_000),
    )
    .await
    .unwrap();
    let detail = get_bill(&db, &bill_id).await;
    assert_eq!(detail["purchase_orders"]["customer_funded"], true);

    // An unmatched bill of the same vendor: not funded by those POs,
    // funded by its own signal.
    let b2 = commit(&db.state, &agent("ap-bot"), "bill.create",
        json!({ "vendor_id": v, "invoice_number": "INV-F4", "invoice_date": "2026-11-01", "amount_cents": 5_000 }))
        .await.unwrap();
    let bill2 = b2["result"]["bill"]["id"].as_str().unwrap().to_owned();
    let detail = get_bill(&db, &bill2).await;
    assert_eq!(detail["purchase_orders"]["customer_funded"], false);
    assert!(
        detail["purchase_orders"]["exception"]["detail"]
            .as_str()
            .unwrap()
            .contains("matched to no purchase order")
    );
    commit(
        &db.state,
        &agent("ap-bot"),
        "bill.signal",
        json!({ "bill_id": bill2, "signal": "customer_funded" }),
    )
    .await
    .unwrap();
    let detail = get_bill(&db, &bill2).await;
    assert_eq!(detail["purchase_orders"]["customer_funded"], true);
    assert_eq!(detail["purchase_orders"]["funded_by"], "signal");
    db.drop().await;
}

/// Who may record funding, PO states, and input validation.
#[tokio::test]
async fn callers_states_and_validation() {
    let Some((db, _bank, _)) = setup().await else {
        return;
    };
    let v = setup_vendor_with_payee(&db, "Caller Vendor", false).await;
    let src = authorize_source(&db, &v, "orders").await;
    let po_id = upsert_active_po(&db, &src, &v, "PO-F5", "ext-f5", 200_000).await;
    let today = chrono::Utc::now().date_naive().to_string();

    // Another agent, and a read-only key, are refused.
    let e = commit(
        &db.state,
        &agent("other"),
        "po.declare_funded",
        declare("ext-f5", "k1", "full", 100),
    )
    .await
    .unwrap_err();
    assert!(matches!(e, CommandError::Conflict(_)), "{e}");
    let read_only = payvy_server::Actor::connection(
        DEFAULT_ORG,
        Uuid::new_v4(),
        "reader",
        vec!["read".to_string()],
    );
    let e = commit(
        &db.state,
        &read_only,
        "po.declare_funded",
        declare("ext-f5", "k1", "full", 100),
    )
    .await
    .unwrap_err();
    assert!(matches!(e, CommandError::Forbidden(_)), "{e}");

    // An agent may not use the po_id form.
    let e = commit(&db.state, &agent("other"), "po.declare_funded",
        json!({ "po_id": po_id, "event_key": "k1", "status": "full", "received_cents": 100, "funded_on": "2026-11-03" }))
        .await.unwrap_err();
    assert!(matches!(e, CommandError::PersonOnly(_)), "{e}");

    // Validation: bad keys, amounts, dates, references.
    for (input, why) in [
        (
            json!({ "external_source": "orders", "external_id": "ext-f5", "event_key": "", "status": "full", "received_cents": 100, "funded_on": "2026-11-03" }),
            "empty key",
        ),
        (
            json!({ "external_source": "orders", "external_id": "ext-f5", "event_key": "x".repeat(121), "status": "full", "received_cents": 100, "funded_on": "2026-11-03" }),
            "oversized key",
        ),
        (
            json!({ "external_source": "orders", "external_id": "ext-f5", "event_key": "k", "status": "full", "received_cents": 0, "funded_on": "2026-11-03" }),
            "zero received",
        ),
        (
            json!({ "external_source": "orders", "external_id": "ext-f5", "event_key": "k", "status": "full", "received_cents": -5, "funded_on": "2026-11-03" }),
            "negative received",
        ),
        (
            json!({ "external_source": "orders", "external_id": "ext-f5", "event_key": "k", "status": "full", "received_cents": 100, "funded_on": "2999-01-01" }),
            "future date",
        ),
        (
            json!({ "external_source": "orders", "external_id": "ext-f5", "event_key": "k", "status": "full", "received_cents": 100, "funded_on": "2026-11-03", "reference": "4111 1111 1111 1111" }),
            "number-like reference",
        ),
        (
            json!({ "external_source": "orders", "external_id": "ext-f5", "event_key": "k", "status": "full", "received_cents": 100, "funded_on": "2026-11-03", "reference": "x".repeat(65) }),
            "long reference",
        ),
    ] {
        let e = commit(&db.state, &src, "po.declare_funded", input)
            .await
            .unwrap_err();
        assert!(matches!(e, CommandError::Invalid(_)), "{why}: {e}");
    }

    // Draft and closed POs accept funding; a canceled one refuses.
    let draft = commit(&db.state, &person("robert"), "po.import",
        json!({ "vendor_id": v, "po_number": "PO-F6", "external_source": "legacy", "external_id": "ext-f6", "authorized_cents": 10_000 }))
        .await.unwrap();
    let draft_id = draft["result"]["id"].as_str().unwrap().to_owned();
    commit(
        &db.state,
        &person("robert"),
        "po.declare_funded",
        json!({ "po_id": draft_id, "event_key": "kd", "status": "full", "received_cents": 100, "funded_on": "2026-11-03" }),
    )
    .await
    .unwrap();

    commit(
        &db.state,
        &person("robert"),
        "po.close",
        json!({ "po_id": po_id, "reason": "done" }),
    )
    .await
    .unwrap();
    commit(
        &db.state,
        &src,
        "po.declare_funded",
        declare("ext-f5", "kc", "full", 100),
    )
    .await
    .unwrap();

    let canceled = commit(&db.state, &person("robert"), "po.import",
        json!({ "vendor_id": v, "po_number": "PO-F7", "external_source": "legacy", "external_id": "ext-f7", "authorized_cents": 10_000 }))
        .await.unwrap();
    let canceled_id = canceled["result"]["id"].as_str().unwrap().to_owned();
    commit(
        &db.state,
        &person("robert"),
        "po.cancel",
        json!({ "po_id": canceled_id, "reason": "no longer needed" }),
    )
    .await
    .unwrap();
    let e = commit(&db.state, &person("robert"), "po.declare_funded",
        json!({ "po_id": canceled_id, "event_key": "kx", "status": "full", "received_cents": 100, "funded_on": today }))
        .await.unwrap_err();
    assert!(matches!(e, CommandError::Conflict(_)), "{e}");

    // Another company's PO is invisible (RLS).
    let e = commit(&db.state, &person("robert"), "po.declare_funded",
        json!({ "po_id": Uuid::new_v4(), "event_key": "kx", "status": "full", "received_cents": 100, "funded_on": "2026-11-03" }))
        .await.unwrap_err();
    assert!(matches!(e, CommandError::NotFound(_)), "{e}");
    let _ = draft_id;
    db.drop().await;
}

/// Preview of a confirmed release on an unfunded bill refuses and sends
/// nothing (the release gate, before any payment exists).
#[tokio::test]
async fn preview_release_on_unfunded_bill_refuses() {
    let Some((db, bank, _)) = setup().await else {
        return;
    };
    let v = setup_vendor_with_payee(&db, "Preview Vendor", false).await;
    set_require_funding(&db, &v).await;
    let src = authorize_source(&db, &v, "orders").await;
    let po_id = upsert_active_po(&db, &src, &v, "PO-F8", "ext-f8", 200_000).await;
    let bill_id = create_and_match_bill(&db, &v, &po_id, "INV-F8", 75_000, "2026-11-01").await;
    let e = confirm(
        &db.state,
        &person("robert"),
        "bill.release",
        json!({ "bill_id": bill_id }),
    )
    .await
    .unwrap_err();
    assert!(matches!(e, CommandError::Conflict(_)), "{e}");
    assert!(bank.transfers().is_empty());
    db.drop().await;
}

/// Race, in the style of tests/release_race.rs: hold the payment gate's
/// advisory lock, start auto-pay, then withdraw (or correct full to
/// partial) inside the held transaction. The payment is never sent.
#[tokio::test]
async fn withdrawal_and_correction_race_auto_pay() {
    use payvy_store::purchase_orders as po_store;
    let Some((db, bank, _)) = setup().await else {
        return;
    };
    let v = setup_vendor_with_payee(&db, "Race Vendor", true).await;
    set_require_funding(&db, &v).await;
    let src = authorize_source(&db, &v, "orders").await;
    let po_id = upsert_active_po(&db, &src, &v, "PO-F9", "ext-f9", 200_000).await;
    let bill_id = create_and_match_bill(&db, &v, &po_id, "INV-F9", 75_000, "2026-11-01").await;
    commit(
        &db.state,
        &src,
        "po.declare_funded",
        declare("ext-f9", "pay-r", "full", 10_000),
    )
    .await
    .unwrap();
    let detail = get_bill(&db, &bill_id).await;
    assert_eq!(detail["progress"]["status"], "ready_to_pay");

    for correction in [false, true] {
        // Hold the gate lock; auto-pay starts and must wait.
        let mut hold = db.state.store.begin(DEFAULT_ORG).await.unwrap();
        po_store::lock_outside_payments(&mut hold, DEFAULT_ORG)
            .await
            .unwrap();
        let state = db.state.clone();
        let bill = bill_id.clone();
        let mut pay = tokio::spawn(async move {
            commit(
                &state,
                &agent("workflow"),
                "bill.auto_pay",
                json!({ "bill_id": bill }),
            )
            .await
        });
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(400), &mut pay)
                .await
                .is_err(),
            "auto-pay must wait while the gate lock is held"
        );
        // Un-fund inside the held transaction: withdraw, or correct
        // the full row down to partial.
        let row =
            po_store::funding_by_key(&mut hold, Uuid::parse_str(&po_id).unwrap(), "pay-r", true)
                .await
                .unwrap()
                .unwrap();
        if row.withdrawn_at.is_some() {
            // Restore a live full row for the second round.
            po_store::insert_funding(
                &mut hold,
                DEFAULT_ORG,
                &po_store::NewFunding {
                    po_id: row.po_id,
                    event_key: "pay-r2",
                    status: "full",
                    received_cents: 10_000,
                    due_cents: None,
                    funded_on: row.funded_on,
                    method: None,
                    reference: None,
                    note: None,
                    recorded_by: "orders",
                    recorded_at: row.recorded_at,
                },
            )
            .await
            .unwrap();
        }
        if correction {
            let live = po_store::funding_by_key(
                &mut hold,
                Uuid::parse_str(&po_id).unwrap(),
                if row.withdrawn_at.is_some() {
                    "pay-r2"
                } else {
                    "pay-r"
                },
                true,
            )
            .await
            .unwrap()
            .unwrap();
            po_store::update_funding(
                &mut hold,
                live.id,
                &po_store::NewFunding {
                    po_id: live.po_id,
                    event_key: &live.event_key,
                    status: "partial",
                    received_cents: live.received_cents,
                    due_cents: live.due_cents,
                    funded_on: live.funded_on,
                    method: live.method.as_deref(),
                    reference: live.reference.as_deref(),
                    note: live.note.as_deref(),
                    recorded_by: &live.recorded_by,
                    recorded_at: live.recorded_at,
                },
                Some(live.recorded_at),
            )
            .await
            .unwrap();
        } else {
            po_store::withdraw_funding(
                &mut hold,
                row.id,
                "orders",
                row.recorded_at,
                "raced withdrawal",
            )
            .await
            .unwrap();
        }
        hold.commit().await.unwrap();

        let result = pay.await.unwrap();
        assert!(
            matches!(result, Err(CommandError::Conflict(_))),
            "auto-pay must refuse after un-funding: {result:?}"
        );
        assert!(bank.transfers().is_empty());
    }
    db.drop().await;
}
