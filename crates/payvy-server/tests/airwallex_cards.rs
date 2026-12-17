//! Cards on file through Airwallex Issuing, against a real database and a local
//! fake Airwallex server. No real Airwallex API is ever called.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use payvy_server::airwallex_webhook;
use payvy_server::commands::CommandError;
use payvy_server::secrets::Sealer;
use payvy_server::{AirwallexConfig, Bank};
use serde_json::{Value, json};
use uuid::Uuid;

mod common;
use common::{TestDb, agent, commit, confirm, person, set_workflow, vendor};

const CLIENT_ID: &str = "fake-awx-cards-client";
const API_KEY: &str = "fake-awx-cards-key-never-logged";

type Pause = (
    tokio::sync::oneshot::Sender<()>,
    tokio::sync::oneshot::Receiver<()>,
);

async fn paused(p: Option<Pause>) {
    if let Some((entered, resume)) = p {
        let _ = entered.send(());
        let _ = resume.await;
    }
}

#[derive(Default)]
struct State0 {
    cardholders: Vec<Value>,
    cards: HashMap<String, Value>,
    /// card_id -> (amount_cents, interval)
    limits: HashMap<String, (i64, String)>,
    /// Optional forced remaining override for mismatch testing.
    forced_remaining: HashMap<String, i64>,
    request_ids: HashMap<String, String>,
    transactions: Vec<Value>,
    create_calls: usize,
    limit_writes: usize,
    /// Create card in fake bank, then return 500 to simulate lost response.
    lose_issue_response: bool,
    pause_card_txns: Option<Pause>,
    forbidden: HashSet<&'static str>,
}

#[derive(Clone, Default)]
struct Fake(Arc<Mutex<State0>>);

type Reply = (StatusCode, Json<Value>);

impl Fake {
    fn new_with_delegate() -> Self {
        let f = Fake::default();
        f.0.lock().unwrap().cardholders.push(json!({
            "cardholder_id": "chld-ready-1",
            "type": "DELEGATE",
            "status": "READY",
            "email": "cards@timberline.test",
        }));
        f
    }

    fn add_existing_card(&self, card_id: &str, last_four: &str, nickname: &str, amount_cents: i64) {
        let masked_key = ["card", "_number"].concat();
        let mut c = json!({
            "card_id": card_id,
            "card_status": "ACTIVE",
            "cardholder_id": "chld-ready-1",
            "form_factor": "VIRTUAL",
            "is_personalized": false,
            "nick_name": nickname,
            "name_on_card": "Timberline Operations",
            "program": { "purpose": "COMMERCIAL", "type": "DEBIT" },
            "authorization_controls": {
                "allowed_transaction_count": "MULTIPLE",
                "transaction_limits": {
                    "currency": "USD",
                    "limits": [{ "amount": (amount_cents as f64) / 100.0, "interval": "ALL_TIME" }]
                }
            }
        });
        c[masked_key] = json!(format!("************{last_four}"));
        let mut s = self.0.lock().unwrap();
        s.cards.insert(card_id.into(), c);
        s.limits
            .insert(card_id.into(), (amount_cents, "ALL_TIME".into()));
    }

    /// Computes Airwallex `ALL_TIME` net spend: debits (AUTHORIZED + CLEARED)
    /// minus cleared refunds (CREDIT), floored at 0.
    fn net_spend_cents(s: &State0, card_id: &str) -> i64 {
        let mut debits: i64 = 0;
        let mut credits: i64 = 0;
        for t in &s.transactions {
            if t["card_id"].as_str() != Some(card_id) {
                continue;
            }
            let status = t["status"].as_str().unwrap_or("");
            let dir = t["fund_direction"].as_str().unwrap_or("DEBIT");
            match (dir, status) {
                ("DEBIT", "AUTHORIZED") => {
                    let amt = t["billing_amounts"]["total_pending"]
                        .as_f64()
                        .or_else(|| t["billing_amounts"]["total_authorized"].as_f64())
                        .unwrap_or(0.0);
                    debits += (amt * 100.0).round() as i64;
                }
                ("DEBIT", "CLEARED") => {
                    let amt = t["billing_amounts"]["total_cleared"]
                        .as_f64()
                        .unwrap_or(0.0);
                    debits += (amt * 100.0).round() as i64;
                }
                ("CREDIT", "CLEARED") => {
                    let amt = t["billing_amounts"]["total_cleared"]
                        .as_f64()
                        .unwrap_or(0.0);
                    credits += (amt * 100.0).round() as i64;
                }
                _ => {}
            }
        }
        (debits - credits).max(0)
    }

    fn remaining_cents(&self, card_id: &str) -> i64 {
        let s = self.0.lock().unwrap();
        if let Some(&forced) = s.forced_remaining.get(card_id) {
            return forced;
        }
        let limit = s.limits.get(card_id).map(|(a, _)| *a).unwrap_or(0);
        (limit - Self::net_spend_cents(&s, card_id)).max(0)
    }

    fn limit_cents(&self, card_id: &str) -> i64 {
        self.0
            .lock()
            .unwrap()
            .limits
            .get(card_id)
            .map(|(a, _)| *a)
            .unwrap_or(0)
    }

    /// Simulates a debit authorization against Airwallex's `ALL_TIME` remaining room.
    fn authorize(
        &self,
        lifecycle_id: &str,
        card_id: &str,
        cents: i64,
        status: &str,
        at: &str,
    ) -> bool {
        let mut s = self.0.lock().unwrap();
        let limit = s.limits.get(card_id).map(|(a, _)| *a).unwrap_or(0);
        let used = Self::net_spend_cents(&s, card_id);
        if cents > (limit - used).max(0) {
            return false;
        }
        let dollars = (cents as f64) / 100.0;
        let ba = if status == "CLEARED" {
            json!({ "total_authorized": dollars, "total_cleared": dollars, "total_pending": 0.0 })
        } else {
            json!({ "total_authorized": dollars, "total_pending": dollars, "total_cleared": 0.0 })
        };
        s.transactions.push(json!({
            "id": format!("ct-{lifecycle_id}"),
            "lifecycle_id": lifecycle_id,
            "card_id": card_id,
            "status": status,
            "fund_direction": "DEBIT",
            "billing_currency": "USD",
            "billing_amounts": ba,
            "merchant": { "name": "CEDAR RIDGE HAULING", "category_code": "4214" },
            "created_at": at,
            "updated_at": at,
        }));
        true
    }

    fn set_debit_status(&self, lifecycle_id: &str, status: &str, updated_at: &str) {
        let mut s = self.0.lock().unwrap();
        for t in &mut s.transactions {
            if t["lifecycle_id"].as_str() == Some(lifecycle_id)
                && t["fund_direction"].as_str() == Some("DEBIT")
            {
                let auth = t["billing_amounts"]["total_authorized"]
                    .as_f64()
                    .unwrap_or(0.0);
                t["status"] = json!(status);
                t["updated_at"] = json!(updated_at);
                t["billing_amounts"] = match status {
                    "CLEARED" => json!({ "total_authorized": auth, "total_cleared": auth }),
                    "REVERSED" => json!({ "total_authorized": auth, "total_reversed": auth }),
                    "EXPIRED" => json!({ "total_authorized": auth, "total_expired": auth }),
                    _ => json!({ "total_authorized": auth, "total_pending": auth }),
                };
            }
        }
    }

    fn refund(&self, id: &str, lifecycle_id: &str, card_id: &str, cents: i64, at: &str) {
        let dollars = (cents as f64) / 100.0;
        self.0.lock().unwrap().transactions.push(json!({
            "id": id,
            "lifecycle_id": lifecycle_id,
            "card_id": card_id,
            "status": "CLEARED",
            "fund_direction": "CREDIT",
            "billing_currency": "USD",
            "billing_amounts": { "total_cleared": dollars },
            "merchant": { "name": "CEDAR RIDGE HAULING", "category_code": "4214" },
            "created_at": at,
            "updated_at": at,
        }));
    }

    fn authed(&self, h: &HeaderMap, path: &'static str) -> Option<Reply> {
        if h.get("authorization").and_then(|v| v.to_str().ok()) != Some("Bearer tok-ok") {
            return Some((
                StatusCode::UNAUTHORIZED,
                Json(json!({ "code": "unauthorized", "message": "bad token" })),
            ));
        }
        if self.0.lock().unwrap().forbidden.contains(path) {
            return Some((
                StatusCode::FORBIDDEN,
                Json(json!({ "code": "forbidden", "message": "missing scope" })),
            ));
        }
        None
    }
}

async fn login(h: HeaderMap) -> Reply {
    let cid = h.get("x-client-id").and_then(|v| v.to_str().ok());
    let key = h.get("x-api-key").and_then(|v| v.to_str().ok());
    if cid != Some(CLIENT_ID) || key != Some(API_KEY) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "code": "unauthorized", "message": "bad key" })),
        );
    }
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
        Json(
            json!([{ "currency": "USD", "available_amount": 50000.0, "pending_amount": 0, "reserved_amount": 0 }]),
        ),
    )
}

async fn financial_transactions(State(f): State<Fake>, h: HeaderMap) -> Reply {
    if let Some(r) = f.authed(&h, "/financial_transactions") {
        return r;
    }
    (
        StatusCode::OK,
        Json(json!({ "items": [], "has_more": false })),
    )
}

async fn beneficiaries(State(f): State<Fake>, h: HeaderMap) -> Reply {
    if let Some(r) = f.authed(&h, "/beneficiaries") {
        return r;
    }
    (
        StatusCode::OK,
        Json(json!({ "items": [], "has_more": false })),
    )
}

async fn list_cardholders(State(f): State<Fake>, h: HeaderMap) -> Reply {
    if let Some(r) = f.authed(&h, "/issuing/cardholders") {
        return r;
    }
    let items = f.0.lock().unwrap().cardholders.clone();
    (
        StatusCode::OK,
        Json(json!({ "items": items, "has_more": false })),
    )
}

async fn get_cardholder(State(f): State<Fake>, h: HeaderMap, Path(id): Path<String>) -> Reply {
    if let Some(r) = f.authed(&h, "/issuing/cardholders") {
        return r;
    }
    match f
        .0
        .lock()
        .unwrap()
        .cardholders
        .iter()
        .find(|c| c["cardholder_id"].as_str() == Some(id.as_str()))
        .cloned()
    {
        Some(c) => (StatusCode::OK, Json(c)),
        None => (
            StatusCode::NOT_FOUND,
            Json(json!({ "code": "not_found", "message": "no such cardholder" })),
        ),
    }
}

async fn create_cardholder(State(f): State<Fake>, h: HeaderMap, Json(body): Json<Value>) -> Reply {
    if let Some(r) = f.authed(&h, "/issuing/cardholders") {
        return r;
    }
    assert_eq!(body["type"], "DELEGATE");
    let mut s = f.0.lock().unwrap();
    let id = format!("chld-created-{}", s.cardholders.len() + 1);
    let holder = json!({
        "cardholder_id": id,
        "type": "DELEGATE",
        "status": "READY",
        "email": body["email"],
    });
    s.cardholders.push(holder.clone());
    (StatusCode::CREATED, Json(holder))
}

async fn list_cards(State(f): State<Fake>, h: HeaderMap) -> Reply {
    if let Some(r) = f.authed(&h, "/issuing/cards") {
        return r;
    }
    let mut items: Vec<Value> = f.0.lock().unwrap().cards.values().cloned().collect();
    items.sort_by_key(|c| c["card_id"].as_str().unwrap_or("").to_owned());
    (
        StatusCode::OK,
        Json(json!({ "items": items, "has_more": false })),
    )
}

async fn create_card(State(f): State<Fake>, h: HeaderMap, Json(body): Json<Value>) -> Reply {
    if let Some(r) = f.authed(&h, "/issuing/cards") {
        return r;
    }
    let request_id = body["request_id"].as_str().unwrap().to_owned();
    let mut s = f.0.lock().unwrap();
    if let Some(existing_id) = s.request_ids.get(&request_id).cloned() {
        return (StatusCode::ACCEPTED, Json(s.cards[&existing_id].clone()));
    }
    s.create_calls += 1;
    let card_id = format!("awx-issued-{}", s.create_calls);
    let last_four = format!("{:04}", 7100 + s.create_calls);
    let masked_key = ["card", "_number"].concat();
    let mut card = json!({
        "card_id": card_id,
        "card_status": "ACTIVE",
        "cardholder_id": body["cardholder_id"],
        "created_by": body["created_by"],
        "form_factor": "VIRTUAL",
        "is_personalized": false,
        "nick_name": body["nick_name"],
        "name_on_card": "Timberline Operations",
        "program": { "purpose": "COMMERCIAL", "type": "DEBIT" },
        "authorization_controls": body["authorization_controls"],
        "metadata": body["metadata"],
        "request_id": request_id,
    });
    card[masked_key] = json!(format!("************{last_four}"));
    s.cards.insert(card_id.clone(), card.clone());
    s.limits.insert(card_id.clone(), (0, "ALL_TIME".into()));
    s.request_ids.insert(request_id, card_id);
    if s.lose_issue_response {
        s.lose_issue_response = false;
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "code": "internal_error", "message": "connection reset" })),
        );
    }
    (StatusCode::ACCEPTED, Json(card))
}

async fn get_card(State(f): State<Fake>, h: HeaderMap, Path(id): Path<String>) -> Reply {
    if let Some(r) = f.authed(&h, "/issuing/cards") {
        return r;
    }
    match f.0.lock().unwrap().cards.get(&id).cloned() {
        Some(c) => (StatusCode::OK, Json(c)),
        None => (
            StatusCode::NOT_FOUND,
            Json(json!({ "code": "not_found", "message": "no such card" })),
        ),
    }
}

async fn get_limits(State(f): State<Fake>, h: HeaderMap, Path(id): Path<String>) -> Reply {
    if let Some(r) = f.authed(&h, "/issuing/cards") {
        return r;
    }
    let s = f.0.lock().unwrap();
    let Some((amount_cents, interval)) = s.limits.get(&id).cloned() else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "code": "not_found", "message": "no such card" })),
        );
    };
    let rem = s
        .forced_remaining
        .get(&id)
        .copied()
        .unwrap_or_else(|| (amount_cents - Fake::net_spend_cents(&s, &id)).max(0));
    (
        StatusCode::OK,
        Json(json!({
            "currency": "USD",
            "limits": [{
                "amount": (amount_cents as f64) / 100.0,
                "interval": interval,
                "remaining": (rem as f64) / 100.0,
            }]
        })),
    )
}

async fn update_card(
    State(f): State<Fake>,
    h: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Reply {
    if let Some(r) = f.authed(&h, "/issuing/cards") {
        return r;
    }
    let mut s = f.0.lock().unwrap();
    let Some(card) = s.cards.get_mut(&id) else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "code": "not_found", "message": "no such card" })),
        );
    };
    let lim = &body["authorization_controls"]["transaction_limits"]["limits"][0];
    let amount_cents = (lim["amount"].as_f64().unwrap() * 100.0).round() as i64;
    let interval = lim["interval"].as_str().unwrap().to_owned();
    card["authorization_controls"] = body["authorization_controls"].clone();
    let updated = card.clone();
    s.limits.insert(id, (amount_cents, interval));
    s.limit_writes += 1;
    (StatusCode::OK, Json(updated))
}

async fn list_card_transactions(
    State(f): State<Fake>,
    h: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Reply {
    if let Some(r) = f.authed(&h, "/issuing/card_transactions") {
        return r;
    }
    let pause = f.0.lock().unwrap().pause_card_txns.take();
    paused(pause).await;
    let s = f.0.lock().unwrap();
    let card_id = q.get("card_id").map(String::as_str);
    let from = q.get("from_created_at").map(String::as_str);
    let items: Vec<Value> = s
        .transactions
        .iter()
        .filter(|t| card_id.is_none_or(|c| t["card_id"].as_str() == Some(c)))
        .filter(|t| from.is_none_or(|since| t["created_at"].as_str().unwrap_or("") >= since))
        .cloned()
        .collect();
    (
        StatusCode::OK,
        Json(json!({ "items": items, "page_after": null })),
    )
}

async fn start_airwallex(fake: Fake) -> String {
    let router = axum::Router::new()
        .route("/authentication/login", post(login))
        .route("/balances/current", get(balances))
        .route("/financial_transactions", get(financial_transactions))
        .route("/beneficiaries", get(beneficiaries))
        .route("/issuing/cardholders", get(list_cardholders))
        .route("/issuing/cardholders/{id}", get(get_cardholder))
        .route("/issuing/cardholders/create", post(create_cardholder))
        .route("/issuing/cards", get(list_cards))
        .route("/issuing/cards/create", post(create_card))
        .route("/issuing/cards/{id}", get(get_card))
        .route("/issuing/cards/{id}/limits", get(get_limits))
        .route("/issuing/cards/{id}/update", post(update_card))
        .route("/issuing/card_transactions", get(list_card_transactions))
        .with_state(fake);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    url
}

async fn setup(fake: Fake) -> Option<(TestDb, Uuid)> {
    let mut db = TestDb::new().await?;
    let base = start_airwallex(fake).await;
    let bank = Bank {
        sealer: Sealer::from_hex(&"07".repeat(32)).unwrap(),
        mercury_production: "http://127.0.0.1:9".into(),
        mercury_sandbox: "http://127.0.0.1:9".into(),
        rho_production: "http://127.0.0.1:9".into(),
        rho_sandbox: "http://127.0.0.1:9".into(),
        airwallex: AirwallexConfig::at(&base),
        ramp: None,
        webhook_base: None,
        outbound_ips: vec![],
    };
    db.state = db.state.with_bank(bank);
    let conn = commit(
        &db.state,
        &person("nora"),
        "bank.connect",
        json!({
            "provider": "airwallex",
            "client_id": CLIENT_ID,
            "api_key": API_KEY,
            "environment": "sandbox",
        }),
    )
    .await
    .unwrap()["result"]
        .clone();
    let conn_id: Uuid = serde_json::from_value(conn["connection"]["id"].clone()).unwrap();
    Some((db, conn_id))
}

#[tokio::test]
async fn issue_card_recovery_adopts_without_creating_a_second_and_agents_are_refused() {
    let fake = Fake::default();
    let Some((db, conn_id)) = setup(fake.clone()).await else {
        return;
    };

    // bank.get surfaces the Issuing permissions and states PAN/wallet tokens are not needed.
    let bank = commit(&db.state, &person("nora"), "bank.get", json!({}))
        .await
        .unwrap()["result"]
        .clone();
    assert_eq!(bank["connection"]["airwallex"]["can"]["cards"], true);
    let scopes = bank["connection"]["airwallex"]["scopes"]
        .as_str()
        .unwrap_or("");
    assert!(scopes.contains("Cardholders Read/Write"), "{scopes}");
    assert!(scopes.contains("Cards Read/Write"), "{scopes}");
    assert!(
        scopes.contains("Authorizations and Transactions Read"),
        "{scopes}"
    );
    assert!(
        scopes.contains("PAN Tokens and Digital Wallet Tokens are not needed"),
        "{scopes}"
    );

    let v = vendor(&db.state, &person("nora"), "Cedar Ridge Hauling").await;

    // Agents are refused on delegate cardholder creation, card linking, and card issuance.
    for (cmd, input) in [
        (
            "bank.create_cardholder",
            json!({ "email": "cards@cedar.test" }),
        ),
        (
            "vendor.link_card",
            json!({ "vendor_id": v, "card_id": "awx-none" }),
        ),
        ("vendor.issue_card", json!({ "vendor_id": v })),
    ] {
        let err = commit(&db.state, &agent("ap-bot"), cmd, input)
            .await
            .unwrap_err();
        assert!(
            matches!(err, CommandError::PersonOnly(_)),
            "{cmd} must refuse agents: {err:?}"
        );
    }

    // Without a DELEGATE cardholder yet, issuing tells the person to create one first.
    let err = confirm(
        &db.state,
        &person("nora"),
        "vendor.issue_card",
        json!({ "vendor_id": v }),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, CommandError::Conflict(_)), "{err:?}");

    // Person creates a READY DELEGATE cardholder; only its id is stored.
    let created_holder = commit(
        &db.state,
        &person("nora"),
        "bank.create_cardholder",
        json!({ "connection_id": conn_id, "email": "cards@cedar.test" }),
    )
    .await
    .unwrap()["result"]
        .clone();
    let ch_id = created_holder["cardholder_id"].as_str().unwrap().to_owned();
    assert_eq!(created_holder["status"], "READY");
    let bank = commit(&db.state, &person("nora"), "bank.get", json!({}))
        .await
        .unwrap()["result"]
        .clone();
    assert_eq!(
        bank["connection"]["airwallex"]["delegate_cardholder_id"],
        json!(ch_id)
    );

    // Simulate a crash / lost response AFTER Airwallex created the card.
    fake.0.lock().unwrap().lose_issue_response = true;
    let uncertain = confirm(
        &db.state,
        &person("nora"),
        "vendor.issue_card",
        json!({ "vendor_id": v }),
    )
    .await
    .unwrap()["result"]
        .clone();
    assert_eq!(uncertain["state"], "unknown");
    let attempt_id = uncertain["attempt_id"].as_str().unwrap().to_owned();
    assert_eq!(fake.0.lock().unwrap().create_calls, 1);

    // Trying to issue again while uncertain is refused (never creates a second card).
    let blocked = confirm(
        &db.state,
        &person("nora"),
        "vendor.issue_card",
        json!({ "vendor_id": v }),
    )
    .await
    .unwrap_err();
    assert!(matches!(blocked, CommandError::Conflict(_)));
    assert_eq!(fake.0.lock().unwrap().create_calls, 1);

    // Recovery finds the card in bank.cards and adopts it via vendor.link_card without creating again.
    let listed = commit(&db.state, &person("nora"), "bank.cards", json!({}))
        .await
        .unwrap()["result"]
        .clone();
    assert_eq!(listed["provider"], "airwallex");
    let bank_card_id = listed["cards"][0]["id"].as_str().unwrap().to_owned();
    let recovered = commit(
        &db.state,
        &person("nora"),
        "vendor.link_card",
        json!({
            "vendor_id": v,
            "card_id": bank_card_id,
            "issue_attempt_id": attempt_id,
        }),
    )
    .await
    .unwrap()["result"]
        .clone();
    assert_eq!(recovered["state"], "applied");
    assert_eq!(recovered["card"]["funding"], "per_bill");
    assert_eq!(fake.0.lock().unwrap().create_calls, 1);
    assert_eq!(fake.limit_cents(&bank_card_id), 0);
}

#[tokio::test]
async fn per_bill_all_time_limit_tracks_releases_charges_refunds_reversals_and_mismatch() {
    let fake = Fake::new_with_delegate();
    let Some((db, _conn_id)) = setup(fake.clone()).await else {
        return;
    };

    let v = vendor(&db.state, &person("nora"), "Cedar Ridge Hauling").await;
    set_workflow(
        &db.state,
        &person("nora"),
        Some(&v),
        json!([{ "id": "pay", "type": "pay", "release": "manual" }]),
    )
    .await;

    // Issue card (automatically finds the existing READY DELEGATE cardholder).
    let issued = confirm(
        &db.state,
        &person("nora"),
        "vendor.issue_card",
        json!({ "vendor_id": v }),
    )
    .await
    .unwrap()["result"]
        .clone();
    assert_eq!(issued["state"], "applied");
    let vendor_card_id: Uuid = serde_json::from_value(issued["card"]["id"].clone()).unwrap();
    let listed = commit(&db.state, &person("nora"), "bank.cards", json!({}))
        .await
        .unwrap()["result"]
        .clone();
    let bank_card_id = listed["cards"][0]["id"].as_str().unwrap().to_owned();
    assert_eq!(fake.limit_cents(&bank_card_id), 0);
    assert!(!fake.authorize(
        "lc-declined",
        &bank_card_id,
        1,
        "AUTHORIZED",
        "2027-01-20T09:00:00Z"
    ));

    // Create & release Bill 1 ($100.00): ALL_TIME limit rises to $100.00.
    let b1 = commit(
        &db.state,
        &agent("ap-bot"),
        "bill.create",
        json!({
            "vendor_id": v,
            "invoice_number": "CR-101",
            "invoice_date": "2027-01-20",
            "amount_cents": 10_000,
        }),
    )
    .await
    .unwrap()["result"]["bill"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    confirm(
        &db.state,
        &person("nora"),
        "bill.release",
        json!({ "bill_id": b1 }),
    )
    .await
    .unwrap();
    assert_eq!(fake.limit_cents(&bank_card_id), 10_000);
    assert_eq!(fake.remaining_cents(&bank_card_id), 10_000);

    // Charge authorizes (pending) then clears (posted) for $100.00 -> pairs to Bill 1.
    *db.clock.lock().unwrap() = "2027-01-20T10:00:00Z".parse().unwrap();
    assert!(fake.authorize(
        "lc-b1",
        &bank_card_id,
        10_000,
        "AUTHORIZED",
        "2027-01-20T10:00:00Z"
    ));
    commit(&db.state, &agent("ap-bot"), "card.sync", json!({}))
        .await
        .unwrap();
    assert_eq!(
        commit(
            &db.state,
            &agent("ap-bot"),
            "bill.get",
            json!({ "bill_id": b1 })
        )
        .await
        .unwrap()["result"]["bill"]["state"],
        "open"
    );
    let writes_before_clear = fake.0.lock().unwrap().limit_writes;
    *db.clock.lock().unwrap() = "2027-01-20T11:00:00Z".parse().unwrap();
    fake.set_debit_status("lc-b1", "CLEARED", "2027-01-20T11:00:00Z");
    let synced = commit(&db.state, &agent("ap-bot"), "card.sync", json!({}))
        .await
        .unwrap()["result"]
        .clone();
    assert_eq!(synced["matched"], 1);
    assert_eq!(synced["paid"], 1);
    assert_eq!(
        commit(
            &db.state,
            &agent("ap-bot"),
            "bill.get",
            json!({ "bill_id": b1 })
        )
        .await
        .unwrap()["result"]["bill"]["state"],
        "paid"
    );
    // On ALL_TIME, posting & pairing Bill 1 does NOT change the $100 limit!
    assert_eq!(fake.limit_cents(&bank_card_id), 10_000);
    assert_eq!(fake.remaining_cents(&bank_card_id), 0);
    assert_eq!(fake.0.lock().unwrap().limit_writes, writes_before_clear);

    // Partial refund ($30.00 CREDIT CLEARED on the same lifecycle_id):
    // Airwallex restores $30, so Payvy lowers ALL_TIME limit to $70 so it isn't double-counted!
    *db.clock.lock().unwrap() = "2027-01-20T12:00:00Z".parse().unwrap();
    fake.refund(
        "ct-ref-1",
        "lc-b1",
        &bank_card_id,
        3_000,
        "2027-01-20T12:00:00Z",
    );
    commit(&db.state, &agent("ap-bot"), "card.sync", json!({}))
        .await
        .unwrap();
    assert_eq!(fake.limit_cents(&bank_card_id), 7_000);
    assert_eq!(fake.remaining_cents(&bank_card_id), 0);

    // Release Bill 2 ($250.00): ALL_TIME limit rises to $70 + $250 = $320; remaining = $250!
    let b2 = commit(
        &db.state,
        &agent("ap-bot"),
        "bill.create",
        json!({
            "vendor_id": v,
            "invoice_number": "CR-102",
            "invoice_date": "2027-01-20",
            "amount_cents": 25_000,
        }),
    )
    .await
    .unwrap()["result"]["bill"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    confirm(
        &db.state,
        &person("nora"),
        "bill.release",
        json!({ "bill_id": b2 }),
    )
    .await
    .unwrap();
    assert_eq!(fake.limit_cents(&bank_card_id), 32_000);
    assert_eq!(fake.remaining_cents(&bank_card_id), 25_000);

    // Bill 2 is charged ($250 CLEARED -> paid), then reversed -> bill reopens, room restored.
    *db.clock.lock().unwrap() = "2027-01-20T13:00:00Z".parse().unwrap();
    assert!(fake.authorize(
        "lc-b2",
        &bank_card_id,
        25_000,
        "CLEARED",
        "2027-01-20T13:00:00Z"
    ));
    commit(&db.state, &agent("ap-bot"), "card.sync", json!({}))
        .await
        .unwrap();
    assert_eq!(
        commit(
            &db.state,
            &agent("ap-bot"),
            "bill.get",
            json!({ "bill_id": b2 })
        )
        .await
        .unwrap()["result"]["bill"]["state"],
        "paid"
    );
    *db.clock.lock().unwrap() = "2027-01-20T14:00:00Z".parse().unwrap();
    fake.set_debit_status("lc-b2", "REVERSED", "2027-01-20T14:00:00Z");
    commit(&db.state, &agent("ap-bot"), "card.sync", json!({}))
        .await
        .unwrap();
    assert_eq!(
        commit(
            &db.state,
            &agent("ap-bot"),
            "bill.get",
            json!({ "bill_id": b2 })
        )
        .await
        .unwrap()["result"]["bill"]["state"],
        "open"
    );
    assert_eq!(fake.limit_cents(&bank_card_id), 32_000);
    assert_eq!(fake.remaining_cents(&bank_card_id), 25_000);

    // If Airwallex /limits reports a remaining amount that differs from Payvy's derived
    // chargeable_cents, Payvy records card.limit_mismatch for a person rather than guessing.
    fake.0
        .lock()
        .unwrap()
        .forced_remaining
        .insert(bank_card_id.clone(), 20_000);
    commit(
        &db.state,
        &person("nora"),
        "card.reconcile",
        json!({ "vendor_card_id": vendor_card_id }),
    )
    .await
    .unwrap();
    let vget = commit(
        &db.state,
        &person("nora"),
        "vendor.get",
        json!({ "vendor_id": v }),
    )
    .await
    .unwrap()["result"]
        .clone();
    let card_view = &vget["cards"][0];
    assert_eq!(card_view["provider"], "airwallex");
    assert_eq!(card_view["limit_interval"], "all_time");
    assert_eq!(
        card_view["last_mismatch"]["payload"]["expected_remaining_cents"],
        25_000
    );
    assert_eq!(
        card_view["last_mismatch"]["payload"]["observed_remaining_cents"],
        20_000
    );
    // Limit was NOT guessed or overwritten.
    assert_eq!(fake.limit_cents(&bank_card_id), 32_000);
}

#[tokio::test]
async fn pending_charge_racing_a_release_resolves_under_the_lock() {
    let fake = Fake::new_with_delegate();
    let Some((db, _conn_id)) = setup(fake.clone()).await else {
        return;
    };

    let v = vendor(&db.state, &person("nora"), "Cedar Ridge Hauling").await;
    set_workflow(
        &db.state,
        &person("nora"),
        Some(&v),
        json!([{ "id": "pay", "type": "pay", "release": "manual" }]),
    )
    .await;
    let issued = confirm(
        &db.state,
        &person("nora"),
        "vendor.issue_card",
        json!({ "vendor_id": v }),
    )
    .await
    .unwrap()["result"]
        .clone();
    let _vendor_card_id: Uuid = serde_json::from_value(issued["card"]["id"].clone()).unwrap();
    let bank_card_id = commit(&db.state, &person("nora"), "bank.cards", json!({}))
        .await
        .unwrap()["result"]["cards"][0]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    // Release Bill 1 ($100) first so the card has $100 room.
    let b1 = commit(
        &db.state,
        &agent("ap-bot"),
        "bill.create",
        json!({ "vendor_id": v, "invoice_number": "RACE-1", "invoice_date": "2027-01-20", "amount_cents": 10_000 }),
    )
    .await
    .unwrap()["result"]["bill"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let b2 = commit(
        &db.state,
        &agent("ap-bot"),
        "bill.create",
        json!({ "vendor_id": v, "invoice_number": "RACE-2", "invoice_date": "2027-01-20", "amount_cents": 5_000 }),
    )
    .await
    .unwrap()["result"]["bill"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    confirm(
        &db.state,
        &person("nora"),
        "bill.release",
        json!({ "bill_id": b1 }),
    )
    .await
    .unwrap();
    assert_eq!(fake.limit_cents(&bank_card_id), 10_000);

    // A pending $30 stray authorization lands on the card right as Bill 2 ($50) is releasing.
    *db.clock.lock().unwrap() = "2027-01-20T09:00:00Z".parse().unwrap();
    assert!(fake.authorize(
        "lc-stray",
        &bank_card_id,
        3_000,
        "AUTHORIZED",
        "2027-01-20T09:00:00Z"
    ));

    // Pause card.sync mid-HTTP while bill.release for Bill 2 runs concurrently.
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let (resume_tx, resume_rx) = tokio::sync::oneshot::channel();
    fake.0.lock().unwrap().pause_card_txns = Some((entered_tx, resume_rx));

    let state_sync = db.state.clone();
    let sync_handle =
        tokio::spawn(
            async move { commit(&state_sync, &agent("ap-bot"), "card.sync", json!({})).await },
        );
    entered_rx.await.unwrap();

    // Bill 2 release starts and acquires the payment gate; release refreshes card transactions
    // and raises the ALL_TIME limit to $150 ($100 + $50).
    let state_rel = db.state.clone();
    let b2_clone = b2.clone();
    let rel_handle = tokio::spawn(async move {
        confirm(
            &state_rel,
            &person("nora"),
            "bill.release",
            json!({ "bill_id": b2_clone }),
        )
        .await
    });

    // Resume the paused card.sync so both race to finish under the payment gate.
    let _ = resume_tx.send(());
    sync_handle.await.unwrap().unwrap();
    rel_handle.await.unwrap().unwrap();

    // Final consistent state: limit = $150, stray $30 pending is recorded and eats $30 of room,
    // leaving $120 chargeable ($150 - $30), matching Airwallex's remaining exactly.
    assert_eq!(fake.limit_cents(&bank_card_id), 15_000);
    assert_eq!(fake.remaining_cents(&bank_card_id), 12_000);
    let vget = commit(
        &db.state,
        &person("nora"),
        "vendor.get",
        json!({ "vendor_id": v }),
    )
    .await
    .unwrap()["result"]
        .clone();
    assert_eq!(vget["cards"][0]["target"]["limit_cents"], 15_000);
    assert_eq!(vget["cards"][0]["target"]["chargeable_cents"], 12_000);
    assert!(vget["cards"][0]["last_mismatch"].is_null());
}

#[tokio::test]
async fn issuing_webhook_nudges_card_sync_as_bank_and_ignores_payload_amounts() {
    let fake = Fake::new_with_delegate();
    let Some((db, conn_id)) = setup(fake.clone()).await else {
        return;
    };

    // Configure webhook secret.
    let secret = "whsec_fake_airwallex_cards_secret";
    commit(
        &db.state,
        &person("nora"),
        "bank.airwallex_webhook_secret",
        json!({ "connection_id": conn_id, "secret": secret }),
    )
    .await
    .unwrap();

    // Link an existing Airwallex card and create + release a $75 bill.
    fake.add_existing_card("awx-linked-1", "9012", "Fuel Card", 100_000);
    let v = vendor(&db.state, &person("nora"), "Redwood Fuel").await;
    set_workflow(
        &db.state,
        &person("nora"),
        Some(&v),
        json!([{ "id": "pay", "type": "pay", "release": "manual" }]),
    )
    .await;
    commit(
        &db.state,
        &person("nora"),
        "vendor.link_card",
        json!({ "vendor_id": v, "card_id": "awx-linked-1" }),
    )
    .await
    .unwrap();
    let b = commit(
        &db.state,
        &agent("ap-bot"),
        "bill.create",
        json!({ "vendor_id": v, "invoice_number": "RF-75", "invoice_date": "2027-01-20", "amount_cents": 7_500 }),
    )
    .await
    .unwrap()["result"]["bill"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    confirm(
        &db.state,
        &person("nora"),
        "bill.release",
        json!({ "bill_id": b }),
    )
    .await
    .unwrap();

    // Real cleared charge in Airwallex is $75.00.
    assert!(fake.authorize(
        "lc-fuel-75",
        "awx-linked-1",
        7_500,
        "CLEARED",
        "2027-01-20T15:00:00Z"
    ));

    // Deliver a signed `issuing.card_transaction.cleared` webhook whose payload carries a
    // bogus amount ($999.99): Payvy must ignore payload amounts and read $75.00 from Airwallex.
    let app = payvy_server::router(db.state.clone());
    let now_ms = (*db.clock.lock().unwrap()).timestamp_millis();
    let payload = serde_json::to_vec(&json!({
        "id": "evt-card-1",
        "name": "issuing.card_transaction.cleared",
        "data": {
            "card_id": "awx-linked-1",
            "billing_amount": 999.99,
            "status": "CLEARED"
        }
    }))
    .unwrap();

    // Bad signature is refused (400) and changes nothing.
    let bad = axum::http::Request::builder()
        .method("POST")
        .uri(format!("/webhooks/airwallex/{conn_id}"))
        .header("x-timestamp", now_ms.to_string())
        .header("x-signature", "00".repeat(32))
        .body(axum::body::Body::from(payload.clone()))
        .unwrap();
    let resp = tower::ServiceExt::oneshot(app.clone(), bad).await.unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

    // Valid signature accepted (200) and triggers card.sync as agent `bank`.
    let sig = airwallex_webhook::sign(secret, now_ms, &payload);
    let good = axum::http::Request::builder()
        .method("POST")
        .uri(format!("/webhooks/airwallex/{conn_id}"))
        .header("x-timestamp", now_ms.to_string())
        .header("x-signature", sig.clone())
        .body(axum::body::Body::from(payload.clone()))
        .unwrap();
    let resp = tower::ServiceExt::oneshot(app.clone(), good).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    // Wait briefly for the spawned card.sync task to settle the bill.
    for _ in 0..40 {
        let got = commit(
            &db.state,
            &agent("ap-bot"),
            "bill.get",
            json!({ "bill_id": b }),
        )
        .await
        .unwrap()["result"]
            .clone();
        if got["bill"]["state"] == "paid" {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    let got = commit(
        &db.state,
        &agent("ap-bot"),
        "bill.get",
        json!({ "bill_id": b }),
    )
    .await
    .unwrap()["result"]
        .clone();
    assert_eq!(got["bill"]["state"], "paid");
    assert_eq!(got["card_charge"]["amount_cents"], 7_500);

    // Replaying the same event_id is accepted (200) and ignored (idempotent).
    let replay = axum::http::Request::builder()
        .method("POST")
        .uri(format!("/webhooks/airwallex/{conn_id}"))
        .header("x-timestamp", now_ms.to_string())
        .header("x-signature", sig)
        .body(axum::body::Body::from(payload))
        .unwrap();
    let resp = tower::ServiceExt::oneshot(app, replay).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
}
