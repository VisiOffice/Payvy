//! Cards on file: a vendor charges a card the company keeps with it, and
//! Payvy pairs each charge with a bill only when the answer is plain.
//! Against a real database and a fake Mercury with cards and card
//! transactions; no real bank is called.

use std::sync::{Arc, Mutex};

use axum::Json;
use axum::extract::{RawQuery, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::get;
use payvy_server::commands::CommandError;
use payvy_server::secrets::Sealer;
use payvy_server::{Bank, payment_worker};
use serde_json::{Value, json};

mod common;
use common::{TestDb, agent, commit, confirm, person, set_workflow, vendor};

const TOKEN: &str = "secret-token:mercury_sandbox_good";
const CARD: &str = "card-localbin";

#[derive(Default)]
struct Bank0 {
    transactions: Vec<Value>,
    pause_transactions: Option<Pause>,
    pause_card_read: Option<Pause>,
    refuse_cards: bool,
    issued: Vec<Value>,
    lose_issue_response: bool,
    lose_update_response: bool,
    refuse_update: bool,
    limit_writes: usize,
    /// The query strings `/transactions` was called with.
    asked: Vec<String>,
}

#[derive(Clone, Default)]
struct Fake(Arc<Mutex<Bank0>>);

type Reply = (StatusCode, Json<Value>);

/// Hold a fake HTTP response while a second transaction probes the payment gate.
type Pause = (
    tokio::sync::oneshot::Sender<()>,
    tokio::sync::oneshot::Receiver<()>,
);

async fn paused(pause: Option<Pause>) {
    if let Some((entered, resume)) = pause {
        let _ = entered.send(());
        let _ = resume.await;
    }
}

impl Fake {
    /// Authorize a new purchase against the actual limit Payvy set on this fake bank.
    fn authorize(
        &self,
        id: &str,
        card: &str,
        cents: i64,
        at: chrono::DateTime<chrono::Utc>,
    ) -> bool {
        let mut b = self.0.lock().unwrap();
        let configured = b.issued.iter().find(|c| c["id"] == card).unwrap();
        assert_eq!(configured["spendLimit"]["interval"], "yearly");
        let limit = configured["spendLimit"]["amountCents"].as_i64().unwrap();
        let mut used = 0;
        for t in &b.transactions {
            if t["cardId"] != card || !matches!(t["status"].as_str(), Some("pending" | "sent")) {
                continue;
            }
            let time = t["createdAt"]
                .as_str()
                .unwrap()
                .parse::<chrono::DateTime<chrono::Utc>>()
                .unwrap();
            if time <= at && at - time < chrono::Duration::days(365) {
                used += (-100.0 * t["amount"].as_f64().unwrap()).round().max(0.0) as i64;
            }
        }
        if cents > limit - used {
            return false;
        }
        b.transactions
            .push(json!({"id":id,"cardId":card,"amount":-(cents as f64)/100.0,
            "kind":"creditCardTransaction","status":"sent","createdAt":at,"postedAt":at}));
        true
    }

    fn charge(&self, id: &str, card: &str, dollars: f64, status: &str, on: &str) {
        let mut b = self.0.lock().unwrap();
        b.transactions.retain(|t| t["id"] != id);
        b.transactions.push(json!({
            "id": id, "cardId": card, "amount": dollars, "status": status,
            "kind": "creditCardTransaction", "counterpartyName": "LOCAL BIN RENTALS",
            "createdAt": format!("{on}T17:00:00Z"),
            "postedAt": if status == "sent" { json!(format!("{on}T23:00:00Z")) } else { json!(null) },
            "dashboardLink": format!("https://mercury.example/{id}")
        }));
    }
}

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
            { "id": CREDIT, "name": "Checking ••2393", "status": "active", "kind": "checking",
              "availableBalance": 1000.0, "canSendRealTimePayments": false }
        ], "page": {} })),
    )
}

async fn cards(State(f): State<Fake>, h: HeaderMap) -> Reply {
    if !authed(&h) || f.0.lock().unwrap().refuse_cards {
        return (
            StatusCode::FORBIDDEN,
            Json(
                json!({ "errors": { "message": "You must have a token with access to this endpoint" } }),
            ),
        );
    }
    let mut result = json!({ "cards": [
            { "id": CARD, "lastFour": "4242", "nickname": "Local Bin", "nameOnCard": "Robert",
              "kind": "credit", "status": "active", "type": "virtual" },
            { "id": "card-other", "lastFour": "1111", "nickname": "Fuel", "kind": "debit",
              "status": "active", "type": "physical" },
            { "id": "card-dead", "lastFour": "9999", "kind": "debit", "status": "cancelled", "type": "virtual" }
        ], "page": {} });
    result["cards"]
        .as_array_mut()
        .unwrap()
        .extend(f.0.lock().unwrap().issued.clone());
    (StatusCode::OK, Json(result))
}

const HOLDER: &str = "00000000-0000-4000-8000-000000000042";
const CREDIT: &str = "00000000-0000-4000-8000-000000000007";

async fn users() -> Json<Value> {
    Json(json!({"users":[{"userId":HOLDER,"firstName":"Test","lastName":"Holder"}],"page":{}}))
}

async fn issue_card(State(f): State<Fake>, h: HeaderMap, Json(mut input): Json<Value>) -> Reply {
    assert!(authed(&h));
    assert_eq!(
        input["spendLimit"],
        json!({"amountCents":0,"interval":"yearly"})
    );
    let mut bank = f.0.lock().unwrap();
    let id = uuid::Uuid::new_v4().to_string();
    for (key, value) in [
        ("id", json!(id)),
        ("lastFour", json!("8402")),
        ("status", json!("active")),
        ("accountId", json!(CREDIT)),
        ("spendLimitType", json!("cardLimit")),
        ("isAgentCard", json!(false)),
        ("isSingleUse", json!(false)),
    ] {
        input[key] = value;
    }
    bank.issued.push(input.clone());
    if bank.lose_issue_response {
        return (
            StatusCode::BAD_GATEWAY,
            Json(json!({"message":"secret provider content"})),
        );
    }
    (StatusCode::OK, Json(input))
}
async fn issued_card(
    State(f): State<Fake>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Reply {
    let pause = f.0.lock().unwrap().pause_card_read.take();
    paused(pause).await;
    f.0.lock()
        .unwrap()
        .issued
        .iter()
        .find(|card| card["id"] == id)
        .map(|card| (StatusCode::OK, Json(card.clone())))
        .unwrap_or((StatusCode::NOT_FOUND, Json(json!({}))))
}

async fn set_limit(
    State(f): State<Fake>,
    axum::extract::Path(id): axum::extract::Path<String>,
    h: HeaderMap,
    Json(input): Json<Value>,
) -> Reply {
    assert!(authed(&h));
    let mut state = f.0.lock().unwrap();
    state.limit_writes += 1;
    if state.refuse_update {
        return (StatusCode::UNPROCESSABLE_ENTITY, Json(json!({})));
    }
    let lose = state.lose_update_response;
    let card = state.issued.iter_mut().find(|c| c["id"] == id).unwrap();
    assert_ne!(input["spendLimit"], card["spendLimit"]);
    card["spendLimit"] = input["spendLimit"].clone();
    if lose {
        (StatusCode::BAD_GATEWAY, Json(json!({})))
    } else {
        (StatusCode::OK, Json(card.clone()))
    }
}

async fn transactions(State(f): State<Fake>, RawQuery(q): RawQuery) -> Reply {
    let pause = f.0.lock().unwrap().pause_transactions.take();
    paused(pause).await;
    let q = q.unwrap_or_default();
    let mut b = f.0.lock().unwrap();
    b.asked.push(q.clone());
    let wanted: Vec<String> = q
        .split('&')
        .filter_map(|p| p.strip_prefix("cardId="))
        .map(str::to_owned)
        .collect();
    let found: Vec<Value> = b
        .transactions
        .iter()
        .filter(|t| wanted.iter().any(|w| t["cardId"] == w.as_str()))
        .cloned()
        .collect();
    (
        StatusCode::OK,
        Json(json!({ "transactions": found, "page": {} })),
    )
}

async fn db() -> Option<(TestDb, Fake)> {
    let mut db = TestDb::new().await?;
    let fake = Fake::default();
    let app = axum::Router::new()
        .route("/accounts", get(accounts))
        .route("/cards", get(cards).post(issue_card))
        .route("/cards/{id}", get(issued_card).post(set_limit))
        .route("/users", get(users))
        .route("/transactions", get(transactions))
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
    commit(
        &db.state,
        &person("robert"),
        "bank.connect",
        json!({ "provider": "mercury", "token": TOKEN, "mode": "request" }),
    )
    .await
    .unwrap();
    Some((db, fake))
}

/// Local Bin, whose bills wait for a person to release them.
async fn local_bin(db: &TestDb) -> String {
    let robert = person("robert");
    let v = vendor(&db.state, &robert, "Local Bin Rentals").await;
    set_workflow(
        &db.state,
        &robert,
        Some(&v),
        json!([{ "id": "pay", "type": "pay", "release": "manual" }]),
    )
    .await;
    v
}

async fn link(db: &TestDb, v: &str) -> Value {
    commit(
        &db.state,
        &person("robert"),
        "vendor.link_card",
        json!({ "vendor_id": v, "card_id": CARD, "charges_from": "2027-01-01" }),
    )
    .await
    .unwrap()["result"]
        .clone()
}

async fn bill(db: &TestDb, v: &str, number: &str, cents: i64, on: &str) -> String {
    commit(
        &db.state,
        &agent("claude-ap"),
        "bill.create",
        json!({ "vendor_id": v, "invoice_number": number, "invoice_date": on, "amount_cents": cents }),
    )
    .await
    .unwrap()["result"]["bill"]["id"]
        .as_str()
        .unwrap()
        .to_owned()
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

async fn sync(db: &TestDb) -> Value {
    commit(&db.state, &agent("bank"), "card.sync", json!({}))
        .await
        .unwrap()["result"]
        .clone()
}

#[tokio::test]
async fn a_person_links_a_card_and_only_the_last_four_is_kept() {
    let Some((db, fake)) = db().await else { return };
    let v = local_bin(&db).await;

    // Anyone may look; the list never carries a card number.
    let listed = commit(&db.state, &agent("claude-ap"), "bank.cards", json!({}))
        .await
        .unwrap();
    assert_eq!(listed["result"]["cards"][0]["last_four"], "4242");

    // Only a person says which card a vendor keeps.
    let e = commit(
        &db.state,
        &agent("claude-ap"),
        "vendor.link_card",
        json!({ "vendor_id": v, "card_id": CARD }),
    )
    .await
    .unwrap_err();
    assert!(matches!(e, CommandError::PersonOnly(_)), "{e}");

    // A cancelled card can't be charged.
    let e = commit(
        &db.state,
        &person("robert"),
        "vendor.link_card",
        json!({ "vendor_id": v, "card_id": "card-dead" }),
    )
    .await
    .unwrap_err();
    assert!(e.to_string().contains("cancelled"), "{e}");

    let linked = link(&db, &v).await;
    assert_eq!(linked["card"]["last_four"], "4242");

    // One card, one vendor: another vendor can't share it.
    let other = vendor(&db.state, &person("robert"), "Bills Hauling").await;
    let e = commit(
        &db.state,
        &person("robert"),
        "vendor.link_card",
        json!({ "vendor_id": other, "card_id": CARD }),
    )
    .await
    .unwrap_err();
    assert!(
        e.to_string().contains("already on file with Local Bin"),
        "{e}"
    );

    let listed = commit(&db.state, &agent("claude-ap"), "bank.cards", json!({}))
        .await
        .unwrap();
    assert_eq!(
        listed["result"]["cards"][0]["on_file_with"]["vendor_name"],
        "Local Bin Rentals"
    );
    let shown = commit(
        &db.state,
        &person("robert"),
        "vendor.get",
        json!({ "vendor_id": v }),
    )
    .await
    .unwrap();
    assert_eq!(shown["result"]["card"]["last_four"], "4242");

    // A token that can't read cards says what to do about it.
    fake.0.lock().unwrap().refuse_cards = true;
    let e = commit(&db.state, &agent("claude-ap"), "bank.cards", json!({}))
        .await
        .unwrap_err();
    assert!(e.to_string().contains("permission to read cards"), "{e}");
    db.drop().await;
}

#[tokio::test]
async fn a_charge_pays_the_one_bill_it_plainly_belongs_to_once_released() {
    let Some((db, fake)) = db().await else { return };
    let v = local_bin(&db).await;
    link(&db, &v).await;
    let beverlywood = bill(&db, &v, "8932-beverlywood", 75_000, "2027-01-10").await;
    let sepulveda = bill(&db, &v, "6501-sepulveda", 69_500, "2027-01-08").await;

    // Released: no transfer is sent; the vendor charges the card.
    let released = release(&db, &beverlywood).await;
    assert_eq!(released["card_plan"]["card"], "••4242");
    assert!(released["payments"].as_array().unwrap().is_empty());
    assert_eq!(released["bill"]["state"], "open");

    // Pending at the bank: seen, not yet matched or paid.
    fake.charge("txn-1", CARD, -750.0, "pending", "2027-01-11");
    // A refund, and a charge on a card nobody linked: neither is a bill's.
    fake.charge("txn-refund", CARD, 25.0, "sent", "2027-01-11");
    fake.charge("txn-fuel", "card-other", -750.0, "sent", "2027-01-11");
    let r = sync(&db).await;
    assert_eq!(
        (r["recorded"].as_u64(), r["paid"].as_u64()),
        (Some(1), Some(0))
    );
    assert_eq!(get_bill(&db, &beverlywood).await["bill"]["state"], "open");

    // Posted: it pays the one $750 bill, which was released.
    fake.charge("txn-1", CARD, -750.0, "sent", "2027-01-11");
    let r = sync(&db).await;
    assert_eq!(
        (r["matched"].as_u64(), r["paid"].as_u64()),
        (Some(1), Some(1))
    );
    let b = get_bill(&db, &beverlywood).await;
    assert_eq!(b["bill"]["state"], "paid");
    assert_eq!(b["bill"]["paid_method"], "card");
    assert_eq!(b["bill"]["paid_reference"], "txn-1");
    assert_eq!(b["bill"]["paid_on"], "2027-01-11");
    assert_eq!(b["card_charge"]["rule"], "amount");
    let paid = b["history"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["kind"] == "bill.paid")
        .unwrap();
    assert_eq!(paid["actor"], "bank");

    // Charged before anyone released it: matched, and paid on release.
    fake.charge("txn-2", CARD, -695.0, "sent", "2027-01-09");
    sync(&db).await;
    assert_eq!(get_bill(&db, &sepulveda).await["bill"]["state"], "open");
    let open = commit(
        &db.state,
        &person("robert"),
        "card.charges",
        json!({ "open": true }),
    )
    .await
    .unwrap();
    let early = &open["result"]["charges"][0];
    assert_eq!(early["transaction_id"], "txn-2");
    assert!(
        early["needs"]
            .as_str()
            .unwrap()
            .contains("before the bill was released")
    );
    let released = release(&db, &sepulveda).await;
    assert_eq!(released["bill"]["state"], "paid");

    // Nothing left to look at; syncing again changes nothing.
    let r = sync(&db).await;
    assert_eq!(
        (r["recorded"].as_u64(), r["paid"].as_u64()),
        (Some(0), Some(0))
    );
    let open = commit(
        &db.state,
        &person("robert"),
        "card.charges",
        json!({ "open": true }),
    )
    .await
    .unwrap();
    assert!(open["result"]["charges"].as_array().unwrap().is_empty());
    db.drop().await;
}

#[tokio::test]
async fn two_bills_for_the_same_amount_wait_for_a_person() {
    let Some((db, fake)) = db().await else { return };
    let v = local_bin(&db).await;
    link(&db, &v).await;
    let first = bill(&db, &v, "A-1", 75_000, "2027-01-10").await;
    let second = bill(&db, &v, "A-2", 75_000, "2027-01-12").await;
    release(&db, &first).await;
    release(&db, &second).await;

    fake.charge("txn-1", CARD, -750.0, "sent", "2027-01-13");
    let r = sync(&db).await;
    assert_eq!(r["matched"].as_u64(), Some(0));
    let open = commit(
        &db.state,
        &person("robert"),
        "card.charges",
        json!({ "open": true }),
    )
    .await
    .unwrap();
    let charge = open["result"]["charges"][0].clone();
    assert!(
        charge["needs"]
            .as_str()
            .unwrap()
            .contains("match it to a bill")
    );
    // The vendor page reads the same, with what each charge needs.
    let shown = commit(
        &db.state,
        &person("robert"),
        "vendor.get",
        json!({ "vendor_id": v }),
    )
    .await
    .unwrap();
    assert!(
        shown["result"]["card_charges"][0]["needs"]
            .as_str()
            .unwrap()
            .contains("match it to a bill")
    );
    let charge_id = charge["id"].as_str().unwrap();

    // An agent can't decide; a person can, and the bill is paid.
    let e = commit(
        &db.state,
        &agent("claude-ap"),
        "card.match_charge",
        json!({ "charge_id": charge_id, "bill_id": second }),
    )
    .await
    .unwrap_err();
    assert!(matches!(e, CommandError::PersonOnly(_)), "{e}");
    let m = commit(
        &db.state,
        &person("robert"),
        "card.match_charge",
        json!({ "charge_id": charge_id, "bill_id": second }),
    )
    .await
    .unwrap();
    assert_eq!(m["result"]["bill_paid"], true);
    assert_eq!(get_bill(&db, &second).await["bill"]["state"], "paid");
    assert_eq!(get_bill(&db, &first).await["bill"]["state"], "open");

    // Another charge of a different amount pays no bill: dismissed with a reason.
    fake.charge("txn-fee", CARD, -35.0, "sent", "2027-01-14");
    sync(&db).await;
    let open = commit(
        &db.state,
        &person("robert"),
        "card.charges",
        json!({ "open": true }),
    )
    .await
    .unwrap();
    let fee = open["result"]["charges"][0]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let e = commit(
        &db.state,
        &person("robert"),
        "card.match_charge",
        json!({ "charge_id": fee, "bill_id": first }),
    )
    .await
    .unwrap_err();
    assert!(
        e.to_string().contains("one charge pays one whole bill"),
        "{e}"
    );
    commit(
        &db.state,
        &person("robert"),
        "card.dismiss_charge",
        json!({ "charge_id": fee, "reason": "late fee, disputed" }),
    )
    .await
    .unwrap();

    // With one $750 bill left, the next $750 charge is plain.
    fake.charge("txn-3", CARD, -750.0, "sent", "2027-01-15");
    let r = sync(&db).await;
    assert_eq!(r["paid"].as_u64(), Some(1));
    assert_eq!(get_bill(&db, &first).await["bill"]["state"], "paid");
    db.drop().await;
}

#[tokio::test]
async fn a_reversed_charge_reopens_the_bill_it_paid() {
    let Some((db, fake)) = db().await else { return };
    let v = local_bin(&db).await;
    link(&db, &v).await;
    let b = bill(&db, &v, "R-1", 75_000, "2027-01-10").await;
    release(&db, &b).await;
    fake.charge("txn-1", CARD, -750.0, "sent", "2027-01-11");
    sync(&db).await;
    assert_eq!(get_bill(&db, &b).await["bill"]["state"], "paid");

    fake.charge("txn-1", CARD, -750.0, "reversed", "2027-01-11");
    sync(&db).await;
    let got = get_bill(&db, &b).await;
    assert_eq!(got["bill"]["state"], "open");
    assert_eq!(got["progress"]["status"], "awaiting_release");
    assert!(got["card_charge"].is_null());
    db.drop().await;
}

#[tokio::test]
async fn an_automatic_pay_step_clears_the_bill_for_the_charge_and_sends_nothing() {
    let Some((db, fake)) = db().await else { return };
    let robert = person("robert");
    commit(
        &db.state,
        &robert,
        "org.set_time_zone",
        json!({"time_zone":"Pacific/Auckland"}),
    )
    .await
    .unwrap();
    let v = vendor(&db.state, &robert, "Local Bin Rentals").await;
    set_workflow(
        &db.state,
        &robert,
        Some(&v),
        json!([{ "id": "pay", "type": "pay", "release": "auto" }]),
    )
    .await;
    link(&db, &v).await;
    let b = bill(&db, &v, "AUTO-1", 75_000, "2027-01-01").await;
    payment_worker::auto_pay(&db.state).await.unwrap();
    let got = get_bill(&db, &b).await;
    assert!(got["payments"].as_array().unwrap().is_empty());
    assert_eq!(got["progress"]["status"], "released");

    // Both charges arrive in December UTC. Only the second is on or after
    // the link's January 1 start date in Auckland.
    fake.charge("too-early", CARD, -750.0, "sent", "2026-12-30");
    fake.charge("txn-1", CARD, -750.0, "sent", "2026-12-31");
    assert_eq!(payment_worker::sync_cards(&db.state).await.unwrap(), 1);
    let paid = get_bill(&db, &b).await;
    assert_eq!(paid["bill"]["state"], "paid");
    assert_eq!(paid["bill"]["paid_on"], "2027-01-01");

    // Request the UTC date containing local midnight from the bank.
    assert!(fake.0.lock().unwrap().asked[0].contains("start=2026-12-31"));
    db.drop().await;
}

#[tokio::test]
async fn issue_checkpoint_recovery_and_existing_card_default() {
    let Some((db, bank)) = db().await else { return };
    let admin = person("robert");
    let vendor_id = local_bin(&db).await;
    let old = link(&db, &vendor_id).await;
    assert_eq!(old["card"]["funding"], "open");
    let site = commit(
        &db.state,
        &admin,
        "site.create",
        json!({"vendor_id":vendor_id,"name":"South","service_address":"42 Hillside Rd"}),
    )
    .await
    .unwrap()["result"]["site"]["id"]
        .clone();
    let input = json!({"vendor_id":vendor_id,"kind":"credit","user_id":HOLDER,"site_ids":[site]});
    assert!(matches!(
        commit(
            &db.state,
            &agent("workflow"),
            "vendor.issue_card",
            input.clone()
        )
        .await,
        Err(CommandError::PersonOnly(_))
    ));
    let preview = payvy_server::commands::run(
        &db.state,
        &admin,
        "vendor.issue_card",
        input.clone(),
        payvy_server::commands::Mode::Preview,
    )
    .await
    .unwrap();
    assert_eq!(preview["result"]["limit_cents"], 0);
    assert!(bank.0.lock().unwrap().issued.is_empty());
    assert_eq!(preview["events"], json!([]));
    bank.0.lock().unwrap().lose_issue_response = true;
    let result = confirm(&db.state, &admin, "vendor.issue_card", input.clone())
        .await
        .unwrap();
    assert_eq!(result["result"]["state"], "unknown");
    assert!(!result.to_string().contains("secret provider content"));
    assert!(
        confirm(&db.state, &admin, "vendor.issue_card", input)
            .await
            .is_err()
    );
    // An attempt from before the yearly deploy may carry a zero daily
    // limit; recovery accepts it and the next sync converts it.
    bank.0.lock().unwrap().issued[0]["spendLimit"] = json!({"amountCents":0,"interval":"daily"});
    let picked = bank.0.lock().unwrap().issued[0]["id"].clone();
    let attempt = result["result"]["attempt_id"].clone();
    let recover = json!({"vendor_id":vendor_id,"card_id":picked,"issue_attempt_id":attempt});
    let recovered = commit(&db.state, &admin, "vendor.link_card", recover.clone())
        .await
        .unwrap();
    assert_eq!(recovered["result"]["card"]["funding"], "per_bill");
    assert!(
        commit(&db.state, &admin, "vendor.link_card", recover)
            .await
            .is_err()
    );
    assert_eq!(bank.0.lock().unwrap().issued.len(), 1);
    let other_org = db.add_org().await;
    let mut tx = db.state.store.begin(other_org).await.unwrap();
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM card_issue_attempts")
            .fetch_one(&mut *tx)
            .await
            .unwrap(),
        0
    );
    tx.rollback().await.unwrap();
    bank.0.lock().unwrap().lose_issue_response = false;
    let another = vendor(&db.state, &admin, "Other supplier").await;
    set_workflow(
        &db.state,
        &admin,
        Some(&another),
        json!([{"id":"pay","type":"pay","release":"manual"}]),
    )
    .await;
    let success = confirm(
        &db.state,
        &admin,
        "vendor.issue_card",
        json!({"vendor_id":another,"user_id":HOLDER,"kind":"debit","account_id":CREDIT}),
    )
    .await
    .unwrap();
    assert_eq!(success["result"]["state"], "applied");
    assert_eq!(success["result"]["card"]["last_four"], "8402");
    assert_eq!(bank.0.lock().unwrap().issued.len(), 2);
    let waiting = bill(&db, &another, "AWAIT-FUNDING", 10000, "2027-01-18").await;
    let card = bank.0.lock().unwrap().issued[1]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let limit = || {
        bank.0.lock().unwrap().issued[1]["spendLimit"]["amountCents"]
            .as_i64()
            .unwrap()
    };
    let funded = release(&db, &waiting).await;
    assert_eq!(funded["card_plan"]["state"], "applied");
    assert_eq!(limit(), 10000);
    assert!(bank.authorize("stray", &card, 3000, *db.clock.lock().unwrap()));
    sync(&db).await;
    assert_eq!(limit() - 3000, 7000);
    assert!(!bank.authorize("inside", &card, 10000, *db.clock.lock().unwrap()));
    // A day later, and a month later, the stray still counts against the
    // yearly limit: the bank limit stays put and the room stays $70.
    db.advance(1);
    sync(&db).await;
    assert_eq!(limit(), 10000);
    assert!(!bank.authorize("outside", &card, 10000, *db.clock.lock().unwrap()));
    db.advance(30);
    sync(&db).await;
    assert_eq!(limit(), 10000);
    assert!(!bank.authorize("month-later", &card, 7001, *db.clock.lock().unwrap()));
    let charge = commit(
        &db.state,
        &admin,
        "card.charges",
        json!({"vendor_id":another}),
    )
    .await
    .unwrap()["result"]["charges"][0]["id"]
        .clone();
    commit(
        &db.state,
        &admin,
        "card.dismiss_charge",
        json!({"charge_id":charge,"reason":"Travel expense outside this invoice"}),
    )
    .await
    .unwrap();
    // Dismissing the stray offsets it in the yearly limit at once: the
    // bank limit rises by its amount, and the chargeable room is $100.
    assert_eq!(limit(), 13000);
    let more = bill(&db, &another, "SECOND", 2500, "2027-01-20").await;
    bank.0.lock().unwrap().lose_update_response = true;
    let unclear = release(&db, &more).await;
    assert_eq!(unclear["card_plan"]["state"], "unknown");
    assert_eq!(limit(), 15500);
    bank.0.lock().unwrap().lose_update_response = false;
    let before = bank.0.lock().unwrap().limit_writes;
    // Another sender owns this checkpoint. Sync can record observations but
    // must leave the in-flight update for its owner to settle.
    let attempt = serde_json::from_value(unclear["card_funding"]["id"].clone()).unwrap();
    let mut sender = db.state.store.begin(admin.org_id).await.unwrap();
    assert!(
        payvy_store::cards::funding::claim(&mut sender, attempt)
            .await
            .unwrap()
    );
    assert_eq!(sync(&db).await["card_reconcile_pending"], true);
    assert_eq!(
        get_bill(&db, &more).await["card_funding"]["state"],
        "unknown"
    );
    sender.rollback().await.unwrap();
    sync(&db).await;
    assert_eq!(
        get_bill(&db, &more).await["card_funding"]["state"],
        "applied"
    );
    assert_eq!(bank.0.lock().unwrap().limit_writes, before);
    bank.charge("right", &card, -100.0, "sent", "2027-01-20");
    sync(&db).await;
    assert_eq!(get_bill(&db, &waiting).await["bill"]["state"], "paid");
    assert_eq!(limit(), 15500);
    bank.0.lock().unwrap().issued[1]["spendLimit"]["amountCents"] = json!(50000);
    let drift = commit(
        &db.state,
        &admin,
        "card.reconcile",
        json!({"vendor_card_id":success["result"]["card"]["id"]}),
    )
    .await
    .unwrap();
    assert!(
        drift["events"]
            .as_array()
            .unwrap()
            .contains(&json!("card.limit_drift"))
    );
    assert_eq!(limit(), 15500);
    confirm(
        &db.state,
        &admin,
        "bill.void",
        json!({"bill_id":more,"reason":"duplicate"}),
    )
    .await
    .unwrap();
    assert_eq!(limit(), 0);
    db.drop().await;
}

async fn managed_vendor(db: &TestDb, mode: &str) -> (String, Value) {
    let admin = person("robert");
    let vendor = vendor(&db.state, &admin, "Recurring services").await;
    set_workflow(
        &db.state,
        &admin,
        Some(&vendor),
        json!([{"id":"pay","type":"pay","release":mode}]),
    )
    .await;
    let card = confirm(
        &db.state,
        &admin,
        "vendor.issue_card",
        json!({"vendor_id":vendor,"user_id":HOLDER,"kind":"credit"}),
    )
    .await
    .unwrap()["result"]["card"]
        .clone();
    (vendor, card)
}

#[tokio::test]
async fn automatic_funding_obeys_the_limit_and_a_refused_instruction_requires_a_person() {
    let Some((db, bank)) = db().await else { return };
    let (vendor, _) = managed_vendor(&db, "auto").await;
    let admin = person("robert");
    commit(
        &db.state,
        &admin,
        "auto_pay.lower_limit",
        json!({"vendor_id":vendor,"limit_cents":10000}),
    )
    .await
    .unwrap();
    let allowed = bill(&db, &vendor, "AUTHORIZED", 10000, "2027-01-20").await;
    let above = bill(&db, &vendor, "OVER", 10001, "2027-01-20").await;
    payment_worker::auto_pay(&db.state).await.unwrap();
    assert_eq!(
        get_bill(&db, &allowed).await["card_funding"]["state"],
        "applied"
    );
    assert_eq!(
        get_bill(&db, &above).await["progress"]["status"],
        "awaiting_release"
    );
    let refused = bill(&db, &vendor, "REFUSED", 8000, "2027-01-20").await;
    bank.0.lock().unwrap().refuse_update = true;
    payment_worker::auto_pay(&db.state).await.unwrap();
    assert_eq!(
        get_bill(&db, &refused).await["bill"]["release_by_person"],
        true
    );
    bank.0.lock().unwrap().refuse_update = false;
    let writes = bank.0.lock().unwrap().limit_writes;
    payment_worker::auto_pay(&db.state).await.unwrap();
    assert_eq!(bank.0.lock().unwrap().limit_writes, writes);
    let disputed = bill(&db, &vendor, "REVIEW", 7000, "2027-01-20").await;
    commit(
        &db.state,
        &admin,
        "bill.dispute",
        json!({"bill_id":disputed,"disputed_cents":1000,"reason":"Wrong period"}),
    )
    .await
    .unwrap();
    payment_worker::auto_pay(&db.state).await.unwrap();
    assert!(get_bill(&db, &disputed).await["bill"]["released_at"].is_null());
    commit(&db.state, &admin, "po.configure", json!({"enabled":true}))
        .await
        .unwrap();
    commit(
        &db.state,
        &admin,
        "po.set_vendor_settings",
        json!({"vendor_id":vendor,"require_po":true}),
    )
    .await
    .unwrap();
    let overridden = bill(&db, &vendor, "OVERRIDDEN", 2200, "2027-01-20").await;
    confirm(
        &db.state,
        &admin,
        "po.override",
        json!({"bill_id":overridden,"authorized_excess_cents":2200,"reason":"Verbal order"}),
    )
    .await
    .unwrap();
    assert_eq!(
        get_bill(&db, &overridden).await["progress"]["status"],
        "awaiting_release"
    );
    assert!(
        commit(
            &db.state,
            &agent("workflow"),
            "bill.auto_pay",
            json!({"bill_id":overridden})
        )
        .await
        .is_err()
    );
    assert_eq!(bank.0.lock().unwrap().limit_writes, writes);
    db.drop().await;
}

#[tokio::test]
async fn disputes_revisions_reversals_and_aging_follow_the_current_release() {
    let Some((db, bank)) = db().await else { return };
    let (vendor, _) = managed_vendor(&db, "manual").await;
    let admin = person("robert");
    let id = bill(&db, &vendor, "CITY", 12000, "2027-01-20").await;
    release(&db, &id).await;
    commit(
        &db.state,
        &person("reviewer"),
        "bill.dispute",
        json!({"bill_id":id,"disputed_cents":2000,"reason":"Rate correction"}),
    )
    .await
    .unwrap();
    let limit = || {
        bank.0.lock().unwrap().issued[0]["spendLimit"]["amountCents"]
            .as_i64()
            .unwrap()
    };
    assert_eq!(limit(), 0);
    assert_eq!(release(&db, &id).await["card_plan"]["amount_cents"], 10000);
    assert_eq!(limit(), 10000);
    let card = bank.0.lock().unwrap().issued[0]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    bank.charge("CITY-TXN", &card, -100.0, "sent", "2027-01-19");
    sync(&db).await;
    assert_eq!(get_bill(&db, &id).await["bill"]["state"], "paid");
    assert_eq!(limit(), 0);
    bank.charge("CITY-TXN", &card, -100.0, "reversed", "2027-01-19");
    sync(&db).await;
    assert_eq!(get_bill(&db, &id).await["progress"]["status"], "released");
    assert_eq!(limit(), 10000);
    db.advance(13);
    let inbox = || commit(&db.state, &admin, "inbox.get", json!({}));
    assert_eq!(
        inbox().await.unwrap()["result"]["uncharged_bills"],
        json!([])
    );
    db.advance(1);
    assert_eq!(
        inbox().await.unwrap()["result"]["uncharged_bills"][0]["bill_id"],
        id
    );
    commit(&db.state, &admin, "card.set_wait_days", json!({"days":20}))
        .await
        .unwrap();
    assert_eq!(
        inbox().await.unwrap()["result"]["uncharged_bills"],
        json!([])
    );
    bill(&db, &vendor, "CITY", 11000, "2027-01-20").await;
    assert_eq!(limit(), 0);
    assert!(get_bill(&db, &id).await["bill"]["released_at"].is_null());
    db.drop().await;
}

#[tokio::test]
async fn changing_funding_mode_confirms_removing_controls_and_lapse_allows_lowering() {
    use common::{entitle, hosted};
    let Some((mut db, bank)) = db().await else {
        return;
    };
    let (vendor, card) = managed_vendor(&db, "manual").await;
    let admin = person("robert");
    let set = |mode| json!({"vendor_card_id":card["id"],"funding":mode});
    assert!(matches!(
        commit(
            &db.state,
            &agent("workflow"),
            "vendor.card_set_funding",
            set("open")
        )
        .await,
        Err(CommandError::PersonOnly(_))
    ));
    assert!(matches!(
        commit(&db.state, &admin, "vendor.card_set_funding", set("open")).await,
        Err(CommandError::NeedsConfirmation(_))
    ));
    confirm(&db.state, &admin, "vendor.card_set_funding", set("open"))
        .await
        .unwrap();
    bank.0.lock().unwrap().issued[0]["spendLimit"] =
        json!({"amountCents":200000,"interval":"yearly"});
    let id = bill(&db, &vendor, "OPEN-CARD", 10000, "2027-01-20").await;
    assert!(release(&db, &id).await["card_plan"]["funding"].is_null());
    let plan = payvy_server::commands::run(
        &db.state,
        &admin,
        "vendor.card_set_funding",
        set("per_bill"),
        payvy_server::commands::Mode::Preview,
    )
    .await
    .unwrap();
    assert_eq!(
        plan["result"]["before"],
        json!({"amountCents":200000,"interval":"yearly"})
    );
    assert_eq!(
        plan["result"]["after"],
        json!({"amountCents":10000,"interval":"yearly"})
    );
    assert_eq!(bank.0.lock().unwrap().limit_writes, 0);
    commit(
        &db.state,
        &admin,
        "vendor.card_set_funding",
        set("per_bill"),
    )
    .await
    .unwrap();
    assert_eq!(get_bill(&db, &id).await["card_funding"]["state"], "applied");
    db.state = hosted(&db.state);
    entitle(&db.state, payvy_store::DEFAULT_ORG, false, false, 1)
        .await
        .unwrap();
    let another = bill(&db, &vendor, "LAPSE", 9000, "2027-01-20").await;
    assert!(matches!(
        confirm(
            &db.state,
            &admin,
            "bill.release",
            json!({"bill_id":another})
        )
        .await,
        Err(CommandError::NotEntitled(_))
    ));
    confirm(
        &db.state,
        &admin,
        "bill.void",
        json!({"bill_id":id,"reason":"Cancelled"}),
    )
    .await
    .unwrap();
    assert_eq!(
        bank.0.lock().unwrap().issued[0]["spendLimit"]["amountCents"],
        0
    );
    let org = db.add_org().await;
    let mut tx = db.state.store.begin(org).await.unwrap();
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM card_fundings")
            .fetch_one(&mut *tx)
            .await
            .unwrap(),
        0
    );
    tx.rollback().await.unwrap();
    db.drop().await;
}

#[tokio::test]
async fn prior_spend_on_a_used_card_does_not_eat_a_release() {
    let Some((db, bank)) = db().await else { return };
    let (vendor, card) = managed_vendor(&db, "manual").await;
    let admin = person("robert");
    // The card was used at the bank before it followed bills.
    confirm(
        &db.state,
        &admin,
        "vendor.card_set_funding",
        json!({"vendor_card_id":card["id"],"funding":"open"}),
    )
    .await
    .unwrap();
    bank.0.lock().unwrap().issued[0]["spendLimit"] =
        json!({"amountCents":100000,"interval":"yearly"});
    let mercury_card = bank.0.lock().unwrap().issued[0]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(bank.authorize("prior", &mercury_card, 50000, *db.clock.lock().unwrap()));
    sync(&db).await;
    db.advance(1);
    commit(
        &db.state,
        &admin,
        "vendor.card_set_funding",
        json!({"vendor_card_id":card["id"],"funding":"per_bill"}),
    )
    .await
    .unwrap();
    let id = bill(&db, &vendor, "AFTER-PRIOR", 10000, "2027-01-20").await;
    release(&db, &id).await;
    // The bank counts the $500 prior charge, so the limit carries it as
    // an offset and the released $100 is still fully chargeable.
    assert_eq!(
        bank.0.lock().unwrap().issued[0]["spendLimit"],
        json!({"amountCents":60000,"interval":"yearly"})
    );
    assert!(bank.authorize(
        "invoice-charge",
        &mercury_card,
        10000,
        *db.clock.lock().unwrap()
    ));
    assert!(!bank.authorize("extra", &mercury_card, 1, *db.clock.lock().unwrap()));
    sync(&db).await;
    assert_eq!(get_bill(&db, &id).await["bill"]["state"], "paid");
    db.drop().await;
}

#[tokio::test]
async fn a_daily_limit_left_at_the_bank_is_repaired_to_yearly_on_sync() {
    let Some((db, bank)) = db().await else { return };
    let (vendor, card) = managed_vendor(&db, "manual").await;
    let id = bill(&db, &vendor, "DRIFT-INTERVAL", 10000, "2027-01-20").await;
    release(&db, &id).await;
    // Someone set the same amount back to a daily window at the bank.
    bank.0.lock().unwrap().issued[0]["spendLimit"] =
        json!({"amountCents":10000,"interval":"daily"});
    let synced = sync(&db).await;
    assert_eq!(synced["cards"], 1);
    assert_eq!(
        bank.0.lock().unwrap().issued[0]["spendLimit"],
        json!({"amountCents":10000,"interval":"yearly"})
    );
    let shown = commit(
        &db.state,
        &person("robert"),
        "vendor.get",
        json!({"vendor_id":vendor}),
    )
    .await
    .unwrap();
    assert_eq!(shown["result"]["cards"][0]["last_limit_cents"], 10000);
    // The planned daily-to-yearly move at the expected amount is a
    // conversion, not drift: no "bank limit differed" for it.
    assert!(
        shown["result"]["cards"][0]["last_drift"].is_null(),
        "{shown}"
    );
    let events = commit(
        &db.state,
        &person("robert"),
        "event.list",
        json!({"entity_id": card["id"], "kinds": ["card.limit_converted", "card.limit_drift"]}),
    )
    .await
    .unwrap();
    assert_eq!(
        events["result"]["events"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["kind"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["card.limit_converted"]
    );
    db.drop().await;
}

#[tokio::test]
async fn a_corrected_bank_charge_keeps_its_unmatched_spend_against_the_release() {
    let Some((db, bank)) = db().await else { return };
    let (vendor, _) = managed_vendor(&db, "manual").await;
    let bill_id = bill(&db, &vendor, "ORIGINAL", 10000, "2027-01-19").await;
    release(&db, &bill_id).await;
    let card = bank.0.lock().unwrap().issued[0]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    bank.charge("adjusted", &card, -100.0, "sent", "2027-01-21");
    sync(&db).await;
    assert_eq!(get_bill(&db, &bill_id).await["bill"]["state"], "paid");
    bank.charge("adjusted", &card, -30.0, "sent", "2027-01-21");
    sync(&db).await;
    let corrected = get_bill(&db, &bill_id).await;
    assert_eq!(corrected["bill"]["state"], "open");
    assert!(corrected["card_charge"].is_null());
    assert_eq!(
        bank.0.lock().unwrap().issued[0]["spendLimit"]["amountCents"],
        10000
    );
    // The corrected $30 is unresolved and still counts a day later, and
    // a month later: the yearly limit stays at the release, so the room
    // the vendor has is $70, not the $100 released.
    db.advance(1);
    sync(&db).await;
    assert_eq!(
        bank.0.lock().unwrap().issued[0]["spendLimit"]["amountCents"],
        10000
    );
    db.advance(30);
    sync(&db).await;
    assert_eq!(
        bank.0.lock().unwrap().issued[0]["spendLimit"]["amountCents"],
        10000
    );
    db.drop().await;
}

#[tokio::test]
async fn card_sync_leaves_payment_gate_free_during_bank_reads() {
    use tokio::time::{Duration, timeout};
    let Some((db, bank)) = db().await else { return };
    let v = local_bin(&db).await;
    link(&db, &v).await;
    for per_bill in [false, true] {
        if per_bill {
            managed_vendor(&db, "manual").await;
        }
        let (entered, reading) = tokio::sync::oneshot::channel();
        let (resume, wait) = tokio::sync::oneshot::channel();
        if per_bill {
            bank.0.lock().unwrap().pause_card_read = Some((entered, wait));
        } else {
            bank.0.lock().unwrap().pause_transactions = Some((entered, wait));
        }
        let state = db.state.clone();
        let syncing = tokio::spawn(async move {
            commit(&state, &agent("bank"), "card.sync", json!({}))
                .await
                .unwrap()
        });
        timeout(Duration::from_secs(5), reading)
            .await
            .unwrap()
            .unwrap();
        let mut tx = db
            .state
            .store
            .begin(payvy_store::DEFAULT_ORG)
            .await
            .unwrap();
        sqlx::query("SET LOCAL lock_timeout='2s'")
            .execute(&mut *tx)
            .await
            .unwrap();
        let gate =
            payvy_store::purchase_orders::lock_outside_payments(&mut tx, payvy_store::DEFAULT_ORG)
                .await;
        tx.rollback().await.unwrap();
        // An open link removed while Mercury was answering must be ignored.
        if gate.is_ok() && !per_bill {
            commit(
                &db.state,
                &person("robert"),
                "vendor.unlink_card",
                json!({"vendor_id":v,"reason":"Vendor stopped using this card"}),
            )
            .await
            .unwrap();
        }
        resume.send(()).unwrap();
        let result = syncing.await.unwrap();
        gate.expect("card.sync held the payment gate during a bank read");
        assert_eq!(result["result"]["cards"], if per_bill { 1 } else { 0 });
    }
    db.drop().await;
}

#[tokio::test]
async fn open_card_bill_work_takes_the_payment_gate_when_closing() {
    use payvy_server::commands::{Mode, run};
    use tokio::time::{Duration, timeout};
    let Some((db, _)) = db().await else { return };
    let v = local_bin(&db).await;
    link(&db, &v).await;
    let id = bill(&db, &v, "UNCHARGED", 1000, "2027-01-20").await;
    release(&db, &id).await;
    let admin = person("robert");
    let mut tx = db.state.store.begin(admin.org_id).await.unwrap();
    payvy_store::purchase_orders::lock_outside_payments(&mut tx, admin.org_id)
        .await
        .unwrap();
    let second = timeout(
        Duration::from_secs(2),
        bill(&db, &v, "NEXT", 2000, "2027-01-20"),
    )
    .await
    .expect("bill.create waited for the payment gate");
    assert_eq!(
        timeout(Duration::from_secs(2), sync(&db))
            .await
            .expect("open-card sync waited for the payment gate")["cards"],
        1
    );
    let missing = uuid::Uuid::new_v4();
    for (name, input) in [
        (
            "bill.dispute",
            json!({"bill_id":second,"disputed_cents":100,"reason":"Incorrect tax"}),
        ),
        (
            "bill.mark_paid",
            json!({"bill_id":id,"paid_on":"2027-01-20","method":"other"}),
        ),
        (
            "document.create_bills",
            json!({"document_id":missing,"request_id":missing,"expected_version":1,"groups":[[1]]}),
        ),
    ] {
        let result = timeout(
            Duration::from_secs(2),
            run(&db.state, &admin, name, input, Mode::Preview),
        )
        .await
        .unwrap_or_else(|_| panic!("{name} waited for the payment gate"));
        if name == "document.create_bills" {
            assert!(matches!(result, Err(CommandError::NotFound("document"))));
        } else {
            result.unwrap_or_else(|e| panic!("{name}: {e}"));
        }
    }
    // A concurrent credit application may be invisible until the gate holder commits.
    // Both close commands must wait there before either takes the bill row.
    let close = json!({"bill_id":id, "reason":"Duplicate"});
    let (reject, void, ()) =
        tokio::join!(
            run(
                &db.state,
                &admin,
                "bill.reject",
                close.clone(),
                Mode::Preview
            ),
            run(&db.state, &admin, "bill.void", close, Mode::Preview),
            async {
                timeout(Duration::from_secs(5), async {
                    loop {
                        let waiting: i64 = sqlx::query_scalar(
                        "SELECT count(*) FROM pg_locks WHERE locktype='advisory' AND NOT granted
                         AND pg_backend_pid()=ANY(pg_blocking_pids(pid))",
                    ).fetch_one(&mut *tx).await.unwrap();
                        if waiting == 2 {
                            break;
                        }
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .expect("reject and void must both wait for the payment gate");
                tx.rollback().await.unwrap();
            }
        );
    reject.unwrap();
    void.unwrap();
    db.drop().await;
}

#[tokio::test]
async fn a_delayed_sync_cannot_replace_a_newer_charge_correction() {
    use tokio::time::{Duration, timeout};
    let Some((db, bank)) = db().await else { return };
    let (v, _) = managed_vendor(&db, "manual").await;
    let id = bill(&db, &v, "CORRECTED", 10000, "2027-01-20").await;
    release(&db, &id).await;
    let mercury_id = bank.0.lock().unwrap().issued[0]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    bank.charge("purchase", &mercury_id, -100.0, "sent", "2027-01-20");

    // The slow sync has the original $100 in hand and is waiting for the limit read.
    let (entered, reading) = tokio::sync::oneshot::channel();
    let (resume, wait) = tokio::sync::oneshot::channel();
    bank.0.lock().unwrap().pause_card_read = Some((entered, wait));
    let state = db.state.clone();
    let slow =
        tokio::spawn(async move { commit(&state, &agent("bank"), "card.sync", json!({})).await });
    timeout(Duration::from_secs(5), reading)
        .await
        .unwrap()
        .unwrap();
    bank.charge("purchase", &mercury_id, -30.0, "sent", "2027-01-20");
    let corrected = timeout(Duration::from_secs(2), sync(&db)).await;
    resume.send(()).unwrap();
    let late = slow.await.unwrap().unwrap();
    assert_eq!(corrected.unwrap()["recorded"], 1);
    assert_eq!(late["result"]["recorded"], 0);
    assert_eq!(get_bill(&db, &id).await["progress"]["status"], "released");
    assert_eq!(
        bank.0.lock().unwrap().issued[0]["spendLimit"]["amountCents"],
        10000
    );
    db.drop().await;
}

#[tokio::test]
async fn enabling_the_first_funded_card_serializes_with_an_in_flight_bill_change() {
    use tokio::time::{Duration, timeout};
    let Some((db, _)) = db().await else { return };
    let (v, card) = managed_vendor(&db, "manual").await;
    let admin = person("robert");
    let input = json!({"vendor_card_id":card["id"],"funding":"open"});
    confirm(&db.state, &admin, "vendor.card_set_funding", input)
        .await
        .unwrap();

    // Hold the same shared mode lock as an ordinary bill writer. A second bill
    // proceeds concurrently, while a real conversion must wait for the first.
    let mut writer = db.state.store.begin(admin.org_id).await.unwrap();
    payvy_store::cards::funding::lock_payments_if_funded(&mut writer, admin.org_id)
        .await
        .unwrap();
    timeout(
        Duration::from_secs(2),
        bill(&db, &v, "CONCURRENT", 1000, "2027-01-20"),
    )
    .await
    .expect("two ordinary bill writers serialized");
    let state = db.state.clone();
    let converting = tokio::spawn(async move {
        commit(
            &state,
            &admin,
            "vendor.card_set_funding",
            json!({"vendor_card_id":card["id"],"funding":"per_bill"}),
        )
        .await
    });
    timeout(Duration::from_secs(5), async {
        loop {
            let blocked: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT FROM pg_locks
                WHERE NOT granted AND pg_backend_pid()=ANY(pg_blocking_pids(pid)))",
            )
            .fetch_one(&mut *writer)
            .await
            .unwrap();
            if blocked {
                break;
            }
            assert!(
                !converting.is_finished(),
                "conversion passed an active bill writer"
            );
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("conversion did not reach the mode lock");
    writer.commit().await.unwrap();
    assert_eq!(
        converting.await.unwrap().unwrap()["result"]["funding"],
        "per_bill"
    );
    db.drop().await;
}

#[tokio::test]
async fn history_only_charges_are_not_a_persons_to_decide_and_do_not_show_as_payments() {
    let Some((db, bank)) = db().await else { return };
    let (vendor, _card) = managed_vendor(&db, "manual").await;
    let admin = person("robert");
    let mercury = bank.0.lock().unwrap().issued[0]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    // Before the day this issued card counts charges from, so the sync
    // records it history-only for the yearly offset.
    bank.charge("history-1", &mercury, -75.0, "sent", "2026-12-01");
    sync(&db).await;
    let mut tx = db
        .state
        .store
        .begin(payvy_store::DEFAULT_ORG)
        .await
        .unwrap();
    let charge_id: uuid::Uuid = sqlx::query_scalar(
        "SELECT id FROM card_charges WHERE transaction_id = 'history-1' AND history_only",
    )
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    tx.rollback().await.unwrap();

    // Not listed as waiting on a person, and not a vendor payment.
    let listed = commit(
        &db.state,
        &admin,
        "card.charges",
        json!({"vendor_id": vendor}),
    )
    .await
    .unwrap();
    assert!(
        listed["result"]["charges"]
            .as_array()
            .unwrap()
            .iter()
            .all(|c| c["id"] != charge_id.to_string())
    );
    let payments = commit(
        &db.state,
        &admin,
        "vendor.payments",
        json!({"vendor_id": vendor}),
    )
    .await
    .unwrap();
    assert!(
        payments["result"]["payments"]
            .as_array()
            .unwrap()
            .iter()
            .all(|p| p["id"] != charge_id.to_string())
    );

    // Matching or dismissing it answers exactly as a missing charge does.
    let bill_id = bill(&db, &vendor, "HISTORY-BILL", 7500, "2027-01-15").await;
    let missing = uuid::Uuid::new_v4();
    for (name, input) in [
        (
            "card.match_charge",
            json!({"charge_id": charge_id, "bill_id": bill_id}),
        ),
        (
            "card.dismiss_charge",
            json!({"charge_id": charge_id, "reason": "not ours"}),
        ),
    ] {
        let history_err = commit(&db.state, &admin, name, input.clone())
            .await
            .unwrap_err();
        let mut missing_input = input.clone();
        missing_input["charge_id"] = json!(missing);
        let missing_err = commit(&db.state, &admin, name, missing_input)
            .await
            .unwrap_err();
        assert_eq!(history_err.to_string(), missing_err.to_string(), "{name}");
        assert!(
            matches!(history_err, CommandError::NotFound(_)),
            "{name}: {history_err}"
        );
    }
    db.drop().await;
}

#[tokio::test]
async fn a_posted_refund_reduces_the_offset_in_the_yearly_limit() {
    let Some((db, bank)) = db().await else { return };
    let (vendor, _) = managed_vendor(&db, "manual").await;
    let first = bill(&db, &vendor, "REFUND-FIRST", 10000, "2027-01-20").await;
    release(&db, &first).await;
    let mercury = bank.0.lock().unwrap().issued[0]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(bank.authorize("invoice-charge", &mercury, 10000, *db.clock.lock().unwrap()));
    sync(&db).await;
    assert_eq!(get_bill(&db, &first).await["bill"]["state"], "paid");
    let second = bill(&db, &vendor, "REFUND-SECOND", 10000, "2027-01-20").await;
    release(&db, &second).await;
    assert_eq!(
        bank.0.lock().unwrap().issued[0]["spendLimit"],
        json!({"amountCents":20000,"interval":"yearly"})
    );
    db.advance(1);
    bank.charge("refund-1", &mercury, 30.0, "sent", "2027-01-20");
    sync(&db).await;
    // The $30 posted refund is subtracted from the $100 offset.
    assert_eq!(
        bank.0.lock().unwrap().issued[0]["spendLimit"],
        json!({"amountCents":17000,"interval":"yearly"})
    );
    db.drop().await;
}

#[tokio::test]
async fn one_card_without_a_recorded_start_does_not_break_sync_or_the_vendor_page() {
    let Some((db, bank)) = db().await else { return };
    let admin = person("robert");
    let (good_vendor, _good_card) = managed_vendor(&db, "manual").await;
    let (bad_vendor, bad_card) = managed_vendor(&db, "manual").await;
    let bad_id = bad_card["id"].as_str().unwrap().to_owned();
    // The good card releases $100, so sync has a real limit to repair.
    let bill_id = bill(&db, &good_vendor, "GOOD-1", 10000, "2027-01-20").await;
    release(&db, &bill_id).await;
    assert_eq!(
        bank.0.lock().unwrap().issued[0]["spendLimit"]["amountCents"],
        10000
    );
    // Simulate a legacy card the 0087 CHECK would now refuse: drop the
    // constraint in this test database only, then clear its start.
    let org = admin.org_id;
    let mut tx = db.state.store.begin(org).await.unwrap();
    sqlx::query("ALTER TABLE vendor_cards DROP CONSTRAINT vendor_cards_per_bill_since_check")
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("UPDATE vendor_cards SET per_bill_since = NULL WHERE id = $1")
        .bind(uuid::Uuid::parse_str(&bad_id).unwrap())
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    // Someone raised the good card's limit at the bank; sync must still
    // repair it even though the bad card's limit cannot be worked out.
    bank.0.lock().unwrap().issued[0]["spendLimit"]["amountCents"] = json!(50000);
    let synced = sync(&db).await;
    assert_eq!(
        bank.0.lock().unwrap().issued[0]["spendLimit"]["amountCents"],
        10000,
        "the good card's limit is repaired despite the broken card"
    );
    let skipped = synced["card_limit_skipped"].as_array().unwrap().clone();
    assert_eq!(skipped.len(), 1, "{synced}");
    assert_eq!(skipped[0]["vendor_card_id"], bad_id);
    assert!(
        skipped[0]["reason"]
            .as_str()
            .unwrap()
            .contains("not recorded"),
        "{skipped:?}"
    );
    // The broken vendor's page still loads, with the reason on its card.
    let shown = commit(
        &db.state,
        &admin,
        "vendor.get",
        json!({ "vendor_id": bad_vendor }),
    )
    .await
    .unwrap();
    let cards = shown["result"]["cards"].as_array().unwrap().clone();
    assert_eq!(cards.len(), 1, "{shown}");
    assert!(cards[0]["target"].is_null(), "{cards:?}");
    assert!(
        cards[0]["limit_error"]
            .as_str()
            .unwrap()
            .contains("not recorded"),
        "{cards:?}"
    );
    // And the good vendor's page still shows its target.
    let shown = commit(
        &db.state,
        &admin,
        "vendor.get",
        json!({ "vendor_id": good_vendor }),
    )
    .await
    .unwrap();
    assert_eq!(
        shown["result"]["cards"][0]["target"]["chargeable_cents"],
        10000
    );
    db.drop().await;
}

async fn insert_inbox_pdf(db: &TestDb, filename: &str) -> String {
    let now = *db.clock.lock().unwrap();
    let org = payvy_store::DEFAULT_ORG;
    let mut tx = db.state.store.begin(org).await.unwrap();
    let sha = uuid::Uuid::new_v4().simple().to_string();
    let doc = payvy_store::insert_document(
        &mut tx,
        org,
        &payvy_store::NewDocument {
            sha256: &sha,
            content_type: "application/pdf",
            size_bytes: 64,
            filename,
            storage_key: &format!("{org}/{sha}.pdf"),
            source: "upload",
            email_id: None,
            received_at: now,
            created_by: "robert",
            page_count: Some(1),
        },
    )
    .await
    .unwrap()
    .unwrap();
    tx.commit().await.unwrap();
    doc.id.to_string()
}

fn receipt_reading(vendor_name: &str, date: &str, total: &str) -> Value {
    json!({
        "kind": "receipt",
        "vendor_name": vendor_name,
        "vendor_email": null,
        "vendor_address": null,
        "account_number": null,
        "invoice_number": null,
        "invoice_date": date,
        "due_date": null,
        "terms": null,
        "currency": "USD",
        "po_number": null,
        "service_address": null,
        "subtotal": total,
        "tax": null,
        "total": total,
        "lines": [],
        "notes": null,
        "invoices": []
    })
}

#[tokio::test]
async fn one_charge_automatically_pairs_a_unique_set_of_released_bills_with_one_remittance_and_portal_payment()
 {
    let Some((mut db, bank)) = db().await else {
        return;
    };
    let sent = Arc::new(Mutex::new(vec![]));
    db.state = db
        .state
        .clone()
        .with_auth(payvy_server::auth::Auth::new(
            "https://payvy.example",
            payvy_server::mailer::Mailer::Memory(sent.clone()),
        ))
        .with_portal(payvy_server::portal::Portal::new("https://vendors.example").unwrap());
    let robert = person("robert");
    let v = local_bin(&db).await;
    link(&db, &v).await;

    // Enable remittances and vendor portal so we verify both on a set-paired charge.
    commit(
        &db.state,
        &robert,
        "remittance.configure",
        json!({ "enabled": true, "reply_to": "ap@example.com" }),
    )
    .await
    .unwrap();
    commit(
        &db.state,
        &robert,
        "vendor.set_remittance_email",
        json!({ "vendor_id": v, "email": "ar@localbin.example" }),
    )
    .await
    .unwrap();
    commit(
        &db.state,
        &robert,
        "vendor_portal.configure",
        json!({ "enabled": true }),
    )
    .await
    .unwrap();
    let contact_id = commit(
        &db.state,
        &robert,
        "vendor.contact_add",
        json!({ "vendor_id": v, "email": "ar@localbin.example", "name": "Sam" }),
    )
    .await
    .unwrap()["result"]["contact"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let contact = payvy_server::Actor::vendor_contact(
        payvy_store::DEFAULT_ORG,
        v.parse().unwrap(),
        contact_id.parse().unwrap(),
    );

    // Three $229.95 released bills -> one $689.85 posted charge.
    let b1 = bill(&db, &v, "SET-1", 22995, "2027-01-18").await;
    let b2 = bill(&db, &v, "SET-2", 22995, "2027-01-19").await;
    let b3 = bill(&db, &v, "SET-3", 22995, "2027-01-20").await;
    for id in [&b1, &b2, &b3] {
        release(&db, id).await;
    }
    bank.charge("txn-set-3", CARD, -689.85, "sent", "2027-01-21");
    let synced = sync(&db).await;
    assert_eq!(synced["matched"], 1);
    assert_eq!(synced["paid"], 3);

    // Every bill is paid and points to the same charge listing all 3 bills.
    for id in [&b1, &b2, &b3] {
        let got = get_bill(&db, id).await;
        assert_eq!(got["bill"]["state"], "paid");
        assert_eq!(got["card_charge"]["rule"], "set");
        assert_eq!(got["card_charge"]["amount_cents"], 68985);
        assert_eq!(got["card_charge"]["bills"].as_array().unwrap().len(), 3);
    }

    // card.charges { open: true } must no longer list the set-paired charge.
    let open = commit(
        &db.state,
        &robert,
        "card.charges",
        json!({ "vendor_id": v, "open": true }),
    )
    .await
    .unwrap();
    assert!(open["result"]["charges"].as_array().unwrap().is_empty());

    // One remittance email listing all three invoices.
    payvy_server::notification_worker::tick(&db.state)
        .await
        .unwrap();
    let mails = sent.lock().unwrap().clone();
    assert_eq!(
        mails.len(),
        1,
        "expected exactly one remittance email: {mails:?}"
    );
    let body = &mails[0].text;
    assert!(body.contains("SET-1"), "{body}");
    assert!(body.contains("SET-2"), "{body}");
    assert!(body.contains("SET-3"), "{body}");
    assert!(body.contains("$689.85"), "{body}");

    // Vendor portal shows ONE payment covering all 3 invoices.
    let portal_list = commit(&db.state, &contact, "portal.payments", json!({}))
        .await
        .unwrap();
    let payments = portal_list["result"]["payments"].as_array().unwrap();
    assert_eq!(payments.len(), 1, "{portal_list}");
    assert_eq!(payments[0]["amount_cents"], 68985);
    let invs: Vec<&str> = payments[0]["invoices"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["number"].as_str().unwrap())
        .collect();
    assert_eq!(invs, vec!["SET-1", "SET-2", "SET-3"]);

    // Reversal reopens EVERY bill the charge paid.
    bank.charge("txn-set-3", CARD, -689.85, "cancelled", "2027-01-21");
    let rev = sync(&db).await;
    assert_eq!(rev["recorded"], 1);
    for id in [&b1, &b2, &b3] {
        let got = get_bill(&db, id).await;
        assert_eq!(got["bill"]["state"], "open");
        assert!(got["card_charge"].is_null());
    }
    db.drop().await;
}

#[tokio::test]
async fn ambiguous_set_and_candidate_bound_are_left_for_a_person() {
    let Some((db, bank)) = db().await else { return };
    let robert = person("robert");
    let v = local_bin(&db).await;
    link(&db, &v).await;

    // Two different subsets sum to $600 ({100,200,300a}, {100,200,300b}, {300a,300b}).
    let b1 = bill(&db, &v, "AMB-100", 10_000, "2027-01-18").await;
    let b2 = bill(&db, &v, "AMB-200", 20_000, "2027-01-18").await;
    let b3 = bill(&db, &v, "AMB-300A", 30_000, "2027-01-18").await;
    let b4 = bill(&db, &v, "AMB-300B", 30_000, "2027-01-18").await;
    for id in [&b1, &b2, &b3, &b4] {
        release(&db, id).await;
    }
    bank.charge("txn-amb", CARD, -600.0, "sent", "2027-01-20");
    let synced = sync(&db).await;
    assert_eq!(synced["matched"], 0);
    for id in [&b1, &b2, &b3, &b4] {
        assert_eq!(get_bill(&db, id).await["bill"]["state"], "open");
    }
    let open = commit(
        &db.state,
        &robert,
        "card.charges",
        json!({ "vendor_id": v, "open": true }),
    )
    .await
    .unwrap();
    assert_eq!(open["result"]["charges"].as_array().unwrap().len(), 1);

    // >20 candidate bills: skip set search and say so in `needs`.
    let v2 = vendor(&db.state, &robert, "Many Bills Hauling").await;
    set_workflow(
        &db.state,
        &robert,
        Some(&v2),
        json!([{ "id": "pay", "type": "pay", "release": "manual" }]),
    )
    .await;
    commit(
        &db.state,
        &robert,
        "vendor.link_card",
        json!({ "vendor_id": v2, "card_id": "card-other", "charges_from": "2027-01-01" }),
    )
    .await
    .unwrap();
    for i in 0..21 {
        let amt = if i < 20 { 1000 } else { 1500 };
        let b = bill(&db, &v2, &format!("MANY-{i}"), amt, "2027-01-18").await;
        release(&db, &b).await;
    }
    bank.charge("txn-many", "card-other", -25.0, "sent", "2027-01-20");
    let synced2 = sync(&db).await;
    assert_eq!(synced2["matched"], 0);
    let open2 = commit(
        &db.state,
        &robert,
        "card.charges",
        json!({ "vendor_id": v2, "open": true }),
    )
    .await
    .unwrap();
    let needs = open2["result"]["charges"][0]["needs"].as_str().unwrap();
    assert!(
        needs.contains("too many open released bills"),
        "expected candidate-bound message in needs, got: {needs}"
    );
    db.drop().await;
}

#[tokio::test]
async fn manual_match_charge_with_bill_ids_and_refusals() {
    let Some((mut db, bank)) = db().await else {
        return;
    };
    let sent = Arc::new(Mutex::new(vec![]));
    db.state = db
        .state
        .clone()
        .with_auth(payvy_server::auth::Auth::new(
            "https://payvy.example",
            payvy_server::mailer::Mailer::Memory(sent.clone()),
        ))
        .with_portal(payvy_server::portal::Portal::new("https://vendors.example").unwrap());
    let robert = person("robert");
    let v = local_bin(&db).await;
    link(&db, &v).await;
    commit(
        &db.state,
        &robert,
        "remittance.configure",
        json!({ "enabled": true, "reply_to": "ap@example.com" }),
    )
    .await
    .unwrap();
    commit(
        &db.state,
        &robert,
        "vendor.set_remittance_email",
        json!({ "vendor_id": v, "email": "ar@localbin.example" }),
    )
    .await
    .unwrap();

    let other_v = vendor(&db.state, &robert, "Other Hauler").await;
    let other_bill = bill(&db, &other_v, "OTH-1", 68985, "2027-01-19").await;

    // Two unreleased bills adding up to $689.85.
    let b1 = bill(&db, &v, "MAN-1", 22995, "2027-01-19").await;
    let b2 = bill(&db, &v, "MAN-2", 45990, "2027-01-19").await;
    let b3 = bill(&db, &v, "MAN-3", 22995, "2027-01-19").await;

    bank.charge("txn-man-1", CARD, -689.85, "sent", "2027-01-21");
    bank.charge("txn-man-2", CARD, -229.95, "sent", "2027-01-21");
    sync(&db).await;
    let charges = commit(
        &db.state,
        &robert,
        "card.charges",
        json!({ "vendor_id": v, "open": true }),
    )
    .await
    .unwrap()["result"]["charges"]
        .as_array()
        .unwrap()
        .clone();
    let big = charges
        .iter()
        .find(|c| c["transaction_id"] == "txn-man-1")
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let small = charges
        .iter()
        .find(|c| c["transaction_id"] == "txn-man-2")
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();

    // Agent is refused.
    assert!(
        commit(
            &db.state,
            &agent("claude-ap"),
            "card.match_charge",
            json!({ "charge_id": big, "bill_ids": [b1, b2] }),
        )
        .await
        .is_err()
    );
    // Both bill_id and bill_ids refused.
    assert!(
        commit(
            &db.state,
            &robert,
            "card.match_charge",
            json!({ "charge_id": big, "bill_id": b1, "bill_ids": [b1, b2] }),
        )
        .await
        .is_err()
    );
    // Duplicate bill_ids refused.
    assert!(
        commit(
            &db.state,
            &robert,
            "card.match_charge",
            json!({ "charge_id": big, "bill_ids": [b1, b1] }),
        )
        .await
        .is_err()
    );
    // Wrong sum names both totals.
    let err = commit(
        &db.state,
        &robert,
        "card.match_charge",
        json!({ "charge_id": big, "bill_ids": [b1, b3] }),
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(
        err.contains("$459.90") && err.contains("$689.85"),
        "expected both sums in refusal, got: {err}"
    );
    // Wrong vendor refused.
    assert!(
        commit(
            &db.state,
            &robert,
            "card.match_charge",
            json!({ "charge_id": big, "bill_ids": [other_bill] }),
        )
        .await
        .is_err()
    );

    // Valid manual match with send_remittance: false; unreleased bills wait on release.
    let matched = commit(
        &db.state,
        &robert,
        "card.match_charge",
        json!({ "charge_id": big, "bill_ids": [b1, b2], "send_remittance": false }),
    )
    .await
    .unwrap();
    assert_eq!(matched["result"]["charge"]["rule"], "person");
    assert_eq!(
        matched["result"]["charge"]["bills"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert_eq!(get_bill(&db, &b1).await["bill"]["state"], "open");
    assert_eq!(get_bill(&db, &b2).await["bill"]["state"], "open");

    // Bill already paired cannot be paired to another charge.
    assert!(
        commit(
            &db.state,
            &robert,
            "card.match_charge",
            json!({ "charge_id": small, "bill_id": b1 }),
        )
        .await
        .is_err()
    );

    // Releasing settles each bill; send_remittance: false suppresses the charge's remittance.
    release(&db, &b1).await;
    assert_eq!(get_bill(&db, &b1).await["bill"]["state"], "paid");
    assert_eq!(get_bill(&db, &b2).await["bill"]["state"], "open");
    release(&db, &b2).await;
    assert_eq!(get_bill(&db, &b2).await["bill"]["state"], "paid");
    payvy_server::notification_worker::tick(&db.state)
        .await
        .unwrap();
    assert!(
        sent.lock().unwrap().is_empty(),
        "send_remittance: false must suppress remittance for the whole charge"
    );
    db.drop().await;
}

#[tokio::test]
async fn per_bill_yearly_limit_with_set_paired_charge_matches_single_bill_math() {
    let Some((db, bank)) = db().await else { return };
    let robert = person("robert");
    let (v_set, _) = managed_vendor(&db, "manual").await;
    let card_set = bank.0.lock().unwrap().issued[0]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let (v_one, _) = managed_vendor(&db, "manual").await;
    let card_one = bank.0.lock().unwrap().issued[1]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    // Three $229.95 bills vs one $689.85 bill.
    let s1 = bill(&db, &v_set, "LIM-1", 22995, "2027-01-19").await;
    let s2 = bill(&db, &v_set, "LIM-2", 22995, "2027-01-19").await;
    let s3 = bill(&db, &v_set, "LIM-3", 22995, "2027-01-19").await;
    for id in [&s1, &s2, &s3] {
        release(&db, id).await;
    }
    let single = bill(&db, &v_one, "LIM-ONE", 68985, "2027-01-19").await;
    release(&db, &single).await;

    let now = *db.clock.lock().unwrap();
    assert!(bank.authorize("chg-set", &card_set, 68985, now));
    assert!(bank.authorize("chg-one", &card_one, 68985, now));
    sync(&db).await;

    // Both settle completely and rest at $0 yearly limit.
    for id in [&s1, &s2, &s3, &single] {
        assert_eq!(get_bill(&db, id).await["bill"]["state"], "paid");
    }
    let t_set = commit(
        &db.state,
        &robert,
        "vendor.get",
        json!({ "vendor_id": v_set }),
    )
    .await
    .unwrap()["result"]["cards"][0]["target"]
        .clone();
    let t_one = commit(
        &db.state,
        &robert,
        "vendor.get",
        json!({ "vendor_id": v_one }),
    )
    .await
    .unwrap()["result"]["cards"][0]["target"]
        .clone();
    assert_eq!(t_set, t_one);
    assert_eq!(t_set["limit_cents"], 0);
    assert_eq!(t_set["chargeable_cents"], 0);

    // Release an identical $100 bill on each: yearly limit & chargeable_cents must match.
    let next_set = bill(&db, &v_set, "LIM-NEXT-S", 10000, "2027-01-20").await;
    let next_one = bill(&db, &v_one, "LIM-NEXT-O", 10000, "2027-01-20").await;
    release(&db, &next_set).await;
    release(&db, &next_one).await;

    let t_set_after = commit(
        &db.state,
        &robert,
        "vendor.get",
        json!({ "vendor_id": v_set }),
    )
    .await
    .unwrap()["result"]["cards"][0]["target"]
        .clone();
    let t_one_after = commit(
        &db.state,
        &robert,
        "vendor.get",
        json!({ "vendor_id": v_one }),
    )
    .await
    .unwrap()["result"]["cards"][0]["target"]
        .clone();
    assert_eq!(t_set_after, t_one_after);
    assert_eq!(t_set_after["limit_cents"], 78985);
    assert_eq!(t_set_after["chargeable_cents"], 10000);
    db.drop().await;
}

#[tokio::test]
async fn receipts_auto_file_on_plain_answer_and_manual_attach_detach() {
    let Some((mut db, bank)) = db().await else {
        return;
    };
    let storage = payvy_storage::Storage::new(&payvy_storage::Config {
        endpoint: "http://127.0.0.1:8336".into(),
        bucket: "payvy-test-cards".into(),
        region: "us-east-1".into(),
        access_key: "test".into(),
        secret_key: "test".into(),
        path_style: true,
    })
    .unwrap();
    db.state = db.state.clone().with_storage(storage);
    let robert = person("robert");
    let ap = agent("claude-ap");
    let v = local_bin(&db).await;
    link(&db, &v).await;

    // 1. Receipt arrives BEFORE the charge: stays in inbox until card.sync sees the charge.
    let r1 = insert_inbox_pdf(&db, "receipt-689.pdf").await;
    commit(
        &db.state,
        &ap,
        "document.submit_reading",
        json!({
            "document_id": r1,
            "reading": receipt_reading("Local Bin Rentals", "2027-01-21", "$689.85"),
            "model": "test"
        }),
    )
    .await
    .unwrap();
    let before = commit(
        &db.state,
        &robert,
        "document.get",
        json!({ "document_id": r1 }),
    )
    .await
    .unwrap()["result"]
        .clone();
    assert_eq!(before["document"]["status"], "inbox");
    assert!(before["receipt_for_charge_id"].is_null());

    // Three released bills + matching charge: sync pairs the bills AND auto-files the receipt.
    let b1 = bill(&db, &v, "RCPT-1", 22995, "2027-01-19").await;
    let b2 = bill(&db, &v, "RCPT-2", 22995, "2027-01-19").await;
    let b3 = bill(&db, &v, "RCPT-3", 22995, "2027-01-19").await;
    for id in [&b1, &b2, &b3] {
        release(&db, id).await;
    }
    bank.charge("txn-rcpt-1", CARD, -689.85, "sent", "2027-01-21");
    let synced = sync(&db).await;
    assert_eq!(synced["matched"], 1);

    // Document is filed with the charge, and every bill in the set shows the receipt under card_charge.
    let after = commit(
        &db.state,
        &robert,
        "document.get",
        json!({ "document_id": r1 }),
    )
    .await
    .unwrap()["result"]
        .clone();
    assert_eq!(after["document"]["status"], "filed");
    let charge_id = after["receipt_for_charge_id"].as_str().unwrap().to_owned();
    for id in [&b1, &b2, &b3] {
        let got = get_bill(&db, id).await;
        assert_eq!(got["card_charge"]["id"], charge_id);
        assert_eq!(got["card_charge"]["receipt_document_id"], r1);
        assert_eq!(got["card_charge"]["receipt_filename"], "receipt-689.pdf");
    }

    // 2. Detach is person-only; returns receipt to inbox; repeating detach fails.
    assert!(
        commit(
            &db.state,
            &ap,
            "card.detach_receipt",
            json!({ "charge_id": charge_id, "document_id": r1 }),
        )
        .await
        .is_err()
    );
    commit(
        &db.state,
        &robert,
        "card.detach_receipt",
        json!({ "charge_id": charge_id, "document_id": r1 }),
    )
    .await
    .unwrap();
    let detached = commit(
        &db.state,
        &robert,
        "document.get",
        json!({ "document_id": r1 }),
    )
    .await
    .unwrap()["result"]
        .clone();
    assert_eq!(detached["document"]["status"], "inbox");
    assert!(detached["receipt_for_charge_id"].is_null());
    assert!(
        commit(
            &db.state,
            &robert,
            "card.detach_receipt",
            json!({ "charge_id": charge_id, "document_id": r1 }),
        )
        .await
        .is_err()
    );

    // 3. Receipt arrives AFTER the charge (within 3 days): first set aside r1
    // so r2 is the sole inbox receipt fitting this charge, then submit r2's
    // reading and verify it auto-files immediately as workflow.
    commit(
        &db.state,
        &robert,
        "document.trash",
        json!({ "document_id": r1, "reason": "duplicate scan" }),
    )
    .await
    .unwrap();
    let r2 = insert_inbox_pdf(&db, "receipt-after.pdf").await;
    commit(
        &db.state,
        &ap,
        "document.submit_reading",
        json!({
            "document_id": r2,
            "reading": receipt_reading("Local Bin Rentals", "2027-01-23", "$689.85"),
            "model": "test"
        }),
    )
    .await
    .unwrap();
    let r2_got = commit(
        &db.state,
        &robert,
        "document.get",
        json!({ "document_id": r2 }),
    )
    .await
    .unwrap()["result"]
        .clone();
    assert_eq!(r2_got["document"]["status"], "filed");
    assert_eq!(r2_got["receipt_for_charge_id"], charge_id);

    // 4. Two charges fit within 3 days -> new receipt stays in inbox.
    commit(
        &db.state,
        &robert,
        "card.detach_receipt",
        json!({ "charge_id": charge_id, "document_id": r2 }),
    )
    .await
    .unwrap();
    commit(
        &db.state,
        &robert,
        "document.trash",
        json!({ "document_id": r2, "reason": "replaced" }),
    )
    .await
    .unwrap();
    bank.charge("txn-rcpt-2", CARD, -689.85, "sent", "2027-01-22");
    sync(&db).await;
    let r3 = insert_inbox_pdf(&db, "receipt-ambig.pdf").await;
    commit(
        &db.state,
        &ap,
        "document.submit_reading",
        json!({
            "document_id": r3,
            "reading": receipt_reading("Local Bin Rentals", "2027-01-21", "$689.85"),
            "model": "test"
        }),
    )
    .await
    .unwrap();
    let r3_got = commit(
        &db.state,
        &robert,
        "document.get",
        json!({ "document_id": r3 }),
    )
    .await
    .unwrap()["result"]
        .clone();
    assert_eq!(r3_got["document"]["status"], "inbox");
    assert!(r3_got["receipt_for_charge_id"].is_null());

    // 5. Manual card.attach_receipt (agents allowed, Routine): attaches once, refuses duplicate.
    commit(
        &db.state,
        &ap,
        "card.attach_receipt",
        json!({ "charge_id": charge_id, "document_id": r3 }),
    )
    .await
    .unwrap();
    let r3_filed = commit(
        &db.state,
        &robert,
        "document.get",
        json!({ "document_id": r3 }),
    )
    .await
    .unwrap()["result"]
        .clone();
    assert_eq!(r3_filed["document"]["status"], "filed");
    assert_eq!(r3_filed["receipt_for_charge_id"], charge_id);
    // Attaching a second inbox receipt to the same charge is refused.
    let r4 = insert_inbox_pdf(&db, "receipt-extra.pdf").await;
    assert!(
        commit(
            &db.state,
            &robert,
            "card.attach_receipt",
            json!({ "charge_id": charge_id, "document_id": r4 }),
        )
        .await
        .is_err()
    );
    db.drop().await;
}
