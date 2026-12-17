//! Held customer funding (`status: "held"`), the pinned `funding_counts` PO
//! policy (company default or per vendor), per-bill card room withdrawal when
//! funding drops before the vendor charges, and automatic card release under
//! `funding_counts: "held"`. Against a real database and a fake Mercury bank.

use std::sync::{Arc, Mutex};

use axum::Json;
use axum::extract::{RawQuery, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use payvy_server::commands::CommandError;
use payvy_server::secrets::Sealer;
use payvy_server::{Bank, payment_worker};
use payvy_store::{DEFAULT_ORG, purchase_orders as po_store};
use serde_json::{Value, json};
use uuid::Uuid;

mod common;
use common::{TestDb, agent, commit, confirm, person, set_workflow, vendor};

const TOKEN: &str = "secret-token:mercury_sandbox_held";
const HOLDER: &str = "00000000-0000-4000-8000-000000000042";
const CHECKING: &str = "00000000-0000-4000-8000-000000000007";

#[derive(Default)]
struct BankState {
    issued: Vec<Value>,
    transactions: Vec<Value>,
    transfers: Vec<Value>,
    limit_writes: usize,
    lose_update_response: bool,
}

#[derive(Clone, Default)]
struct FakeBank(Arc<Mutex<BankState>>);

type Reply = (StatusCode, Json<Value>);

impl FakeBank {
    fn limit_cents(&self, card_id: &str) -> i64 {
        self.0
            .lock()
            .unwrap()
            .issued
            .iter()
            .find(|c| c["id"] == card_id)
            .unwrap()["spendLimit"]["amountCents"]
            .as_i64()
            .unwrap()
    }

    fn limit_writes(&self) -> usize {
        self.0.lock().unwrap().limit_writes
    }

    fn authorize(
        &self,
        id: &str,
        card: &str,
        cents: i64,
        status: &str,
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
        b.transactions.push(json!({
            "id": id,
            "cardId": card,
            "amount": -(cents as f64) / 100.0,
            "kind": "creditCardTransaction",
            "status": status,
            "counterpartyName": "PINECREST HAULING",
            "createdAt": at,
            "postedAt": if status == "sent" { json!(at) } else { json!(null) },
        }));
        true
    }

    fn set_tx_status(&self, id: &str, status: &str, at: chrono::DateTime<chrono::Utc>) {
        let mut b = self.0.lock().unwrap();
        let tx = b
            .transactions
            .iter_mut()
            .find(|t| t["id"] == id)
            .expect("transaction exists");
        tx["status"] = json!(status);
        if status == "sent" {
            tx["postedAt"] = json!(at);
        }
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
            { "id": CHECKING, "name": "Checking ••2393", "status": "active", "kind": "checking",
              "availableBalance": 100_000.0, "canSendRealTimePayments": false }
        ], "page": {} })),
    )
}

fn recipient_json() -> Value {
    json!({
        "id": "rec-1",
        "name": "Cedar Ridge Supply",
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
            "accountId": CHECKING,
            "recipientId": body["recipientId"],
            "paymentMethod": body["paymentMethod"],
            "amount": body["amount"],
            "status": "pendingApproval",
            "reviews": [],
            "requestedByUserId": HOLDER,
            "createdAt": "2027-01-15T12:00:00Z"
        })),
    )
}

async fn users() -> Json<Value> {
    Json(json!({"users":[{"userId":HOLDER,"firstName":"Test","lastName":"Holder"}],"page":{}}))
}

async fn list_cards(State(f): State<FakeBank>, h: HeaderMap) -> Reply {
    if !authed(&h) {
        return (StatusCode::UNAUTHORIZED, Json(json!({})));
    }
    let cards = f.0.lock().unwrap().issued.clone();
    (StatusCode::OK, Json(json!({ "cards": cards, "page": {} })))
}

async fn issue_card(
    State(f): State<FakeBank>,
    h: HeaderMap,
    Json(mut input): Json<Value>,
) -> Reply {
    assert!(authed(&h));
    let mut bank = f.0.lock().unwrap();
    let id = Uuid::new_v4().to_string();
    let last_four = format!("{:04}", 8400 + bank.issued.len());
    for (key, value) in [
        ("id", json!(id)),
        ("lastFour", json!(last_four)),
        ("status", json!("active")),
        ("accountId", json!(CHECKING)),
        ("spendLimitType", json!("cardLimit")),
        ("isAgentCard", json!(false)),
        ("isSingleUse", json!(false)),
    ] {
        input[key] = value;
    }
    bank.issued.push(input.clone());
    (StatusCode::OK, Json(input))
}

async fn get_card(
    State(f): State<FakeBank>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Reply {
    f.0.lock()
        .unwrap()
        .issued
        .iter()
        .find(|card| card["id"] == id)
        .map(|card| (StatusCode::OK, Json(card.clone())))
        .unwrap_or((StatusCode::NOT_FOUND, Json(json!({}))))
}

async fn set_card_limit(
    State(f): State<FakeBank>,
    axum::extract::Path(id): axum::extract::Path<String>,
    h: HeaderMap,
    Json(input): Json<Value>,
) -> Reply {
    assert!(authed(&h));
    let mut state = f.0.lock().unwrap();
    state.limit_writes += 1;
    let lose = state.lose_update_response;
    let card = state.issued.iter_mut().find(|c| c["id"] == id).unwrap();
    card["spendLimit"] = input["spendLimit"].clone();
    if lose {
        (StatusCode::BAD_GATEWAY, Json(json!({})))
    } else {
        (StatusCode::OK, Json(card.clone()))
    }
}

async fn transactions(State(f): State<FakeBank>, RawQuery(q): RawQuery) -> Reply {
    let q = q.unwrap_or_default();
    let b = f.0.lock().unwrap();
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

async fn setup() -> Option<(TestDb, FakeBank)> {
    let mut db = TestDb::new().await?;
    let bank = FakeBank::default();
    let app = axum::Router::new()
        .route("/accounts", get(accounts))
        .route("/recipients", get(recipients))
        .route("/recipient/{id}", get(recipient))
        .route(
            "/account/{account}/request-send-money",
            post(request_send_money),
        )
        .route("/users", get(users))
        .route("/cards", get(list_cards).post(issue_card))
        .route("/cards/{id}", get(get_card).post(set_card_limit))
        .route("/transactions", get(transactions))
        .with_state(bank.clone());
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
    Some((db, bank))
}

async fn setup_card_vendor(
    db: &TestDb,
    bank: &FakeBank,
    name: &str,
    auto_pay: bool,
) -> (String, String, String) {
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
    commit(
        &db.state,
        &robert,
        "po.set_vendor_settings",
        json!({ "vendor_id": v, "require_po": true, "require_funding": true }),
    )
    .await
    .unwrap();
    let issued = confirm(
        &db.state,
        &robert,
        "vendor.issue_card",
        json!({ "vendor_id": v, "user_id": HOLDER, "kind": "debit", "account_id": CHECKING }),
    )
    .await
    .unwrap();
    assert_eq!(issued["result"]["state"], "applied");
    let vendor_card_id = issued["result"]["card"]["id"].as_str().unwrap().to_owned();
    let mercury_card_id = bank.0.lock().unwrap().issued.last().unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    (v, vendor_card_id, mercury_card_id)
}

async fn active_po(db: &TestDb, vendor_id: &str, po_number: &str, cents: i64) -> String {
    let robert = person("robert");
    let created = commit(
        &db.state,
        &robert,
        "po.create",
        json!({
            "vendor_id": vendor_id,
            "po_number": po_number,
            "owner": "robert",
            "authorized_cents": cents,
            "lines": [{ "description": "Service", "amount_cents": cents }],
        }),
    )
    .await
    .unwrap();
    let po_id = created["result"]["id"].as_str().unwrap().to_owned();
    commit(&db.state, &robert, "po.activate", json!({ "po_id": po_id }))
        .await
        .unwrap();
    po_id
}

async fn make_matched_bill(
    db: &TestDb,
    vendor_id: &str,
    po_id: &str,
    inv: &str,
    cents: i64,
) -> String {
    let b = commit(
        &db.state,
        &agent("ap-bot"),
        "bill.create",
        json!({
            "vendor_id": vendor_id,
            "invoice_number": inv,
            "invoice_date": "2027-01-15",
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

async fn get_po(db: &TestDb, po_id: &str) -> Value {
    commit(
        &db.state,
        &person("robert"),
        "po.get",
        json!({ "po_id": po_id }),
    )
    .await
    .unwrap()["result"]
        .clone()
}

/// Requirement 1: third funding level `held`, upgrades/downgrades, display
/// distinctness across `po.get`, `bill.get`, `inbox.get`, never comparing
/// customer amounts with PO/bill amounts, unchanged/withdrawn key invariants.
#[tokio::test]
async fn held_status_transitions_display_and_invariants() {
    let Some((db, _bank)) = setup().await else {
        return;
    };
    let robert = person("robert");
    let v = vendor(&db.state, &robert, "Pinecrest Hauling").await;
    set_workflow(
        &db.state,
        &robert,
        Some(&v),
        json!([{ "id": "pay", "type": "pay", "release": "manual" }]),
    )
    .await;
    commit(
        &db.state,
        &robert,
        "po.set_vendor_settings",
        json!({ "vendor_id": v, "require_po": true, "require_funding": true }),
    )
    .await
    .unwrap();
    let po_id = active_po(&db, &v, "PO-HELD-1", 100_000).await;
    let bill_id = make_matched_bill(&db, &v, &po_id, "INV-HELD-1", 100_000).await;

    // Invalid status is refused.
    let err = commit(
        &db.state,
        &robert,
        "po.declare_funded",
        json!({
            "po_id": po_id,
            "event_key": "hold-1",
            "status": "pending",
            "received_cents": 500,
            "funded_on": "2027-01-15",
        }),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, CommandError::Invalid(_)), "{err}");

    // Declare `held` with a customer amount smaller than the PO: amounts are never compared.
    let declared = commit(
        &db.state,
        &robert,
        "po.declare_funded",
        json!({
            "po_id": po_id,
            "event_key": "hold-1",
            "status": "held",
            "received_cents": 500,
            "due_cents": 200_000,
            "funded_on": "2027-01-15",
            "method": "card",
            "reference": "AUTH-991",
        }),
    )
    .await
    .unwrap();
    assert_eq!(declared["result"]["funding"]["status"], "held");
    assert!(declared["result"]["funding"]["downgraded_at"].is_null());

    // Display: PO shows state = "held" (distinct from "funded" and "partial").
    let po = get_po(&db, &po_id).await;
    assert_eq!(po["funding"]["state"], "held");
    assert_eq!(po["funding"]["funded"], false); // default policy is settled

    // Display: bill.get and inbox.get show "held" distinctly.
    let bill = get_bill(&db, &bill_id).await;
    assert_eq!(bill["purchase_orders"]["funding_state"], "held");
    assert_eq!(
        bill["purchase_orders"]["allocations"][0]["po_funding_state"],
        "held"
    );
    assert_eq!(bill["purchase_orders"]["customer_funded"], false);
    assert_eq!(
        bill["purchase_orders"]["exception"]["kind"],
        "funding_not_verified"
    );
    let inbox = commit(&db.state, &robert, "inbox.get", json!({}))
        .await
        .unwrap();
    let inbox_bill = inbox["result"]["bills"]
        .as_array()
        .unwrap()
        .iter()
        .find(|b| b["bill"]["id"] == bill_id)
        .expect("bill in inbox");
    assert_eq!(inbox_bill["funding_state"], "held");

    // Exact repeat refuses with `po_funding_unchanged:`.
    let dup = commit(
        &db.state,
        &robert,
        "po.declare_funded",
        json!({
            "po_id": po_id,
            "event_key": "hold-1",
            "status": "held",
            "received_cents": 500,
            "due_cents": 200_000,
            "funded_on": "2027-01-15",
            "method": "card",
            "reference": "AUTH-991",
        }),
    )
    .await
    .unwrap_err();
    assert!(
        dup.to_string().starts_with("po_funding_unchanged:"),
        "{dup}"
    );

    // Upgrade held -> full: not a downgrade; state becomes "funded".
    let upgraded = commit(
        &db.state,
        &robert,
        "po.declare_funded",
        json!({
            "po_id": po_id,
            "event_key": "hold-1",
            "status": "full",
            "received_cents": 500,
            "due_cents": 200_000,
            "funded_on": "2027-01-15",
            "method": "card",
            "reference": "AUTH-991",
        }),
    )
    .await
    .unwrap();
    assert_eq!(upgraded["result"]["funding"]["status"], "full");
    assert!(upgraded["result"]["funding"]["downgraded_at"].is_null());
    assert_eq!(
        upgraded["result"]["purchase_order"]["funding"]["state"],
        "funded"
    );

    // Downgrade full -> held records downgraded_at.
    let down_held = commit(
        &db.state,
        &robert,
        "po.declare_funded",
        json!({
            "po_id": po_id,
            "event_key": "hold-1",
            "status": "held",
            "received_cents": 500,
            "due_cents": 200_000,
            "funded_on": "2027-01-15",
            "method": "card",
            "reference": "AUTH-991",
        }),
    )
    .await
    .unwrap();
    assert_eq!(down_held["result"]["funding"]["status"], "held");
    let first_downgrade = down_held["result"]["funding"]["downgraded_at"]
        .as_str()
        .expect("full -> held records downgraded_at")
        .to_owned();

    // Advance clock; downgrade held -> partial updates downgraded_at and shows "partial".
    db.advance(1);
    let down_partial = commit(
        &db.state,
        &robert,
        "po.declare_funded",
        json!({
            "po_id": po_id,
            "event_key": "hold-1",
            "status": "partial",
            "received_cents": 500,
            "due_cents": 200_000,
            "funded_on": "2027-01-15",
            "method": "card",
            "reference": "AUTH-991",
        }),
    )
    .await
    .unwrap();
    assert_eq!(down_partial["result"]["funding"]["status"], "partial");
    assert_eq!(
        down_partial["result"]["purchase_order"]["funding"]["state"],
        "partial"
    );
    let second_downgrade = down_partial["result"]["funding"]["downgraded_at"]
        .as_str()
        .unwrap();
    assert_ne!(second_downgrade, first_downgrade);

    // Withdraw and prove never-revived key.
    commit(
        &db.state,
        &robert,
        "po.withdraw_funded",
        json!({ "po_id": po_id, "event_key": "hold-1", "reason": "authorization expired" }),
    )
    .await
    .unwrap();
    let revive = commit(
        &db.state,
        &robert,
        "po.declare_funded",
        json!({
            "po_id": po_id,
            "event_key": "hold-1",
            "status": "held",
            "received_cents": 500,
            "funded_on": "2027-01-15",
        }),
    )
    .await
    .unwrap_err();
    assert!(
        revive.to_string().starts_with("po_funding_withdrawn:"),
        "{revive}"
    );
    db.drop().await;
}

/// Requirement 2: `funding_counts` policy (company default or per vendor),
/// versioned and pinned on bills, agent-refused, shared helper across
/// exceptions, `wait_for customer_funded`, reads, and payment gate.
#[tokio::test]
async fn funding_counts_policy_company_default_vendor_override_pinning_and_agent_gate() {
    let Some((db, _bank)) = setup().await else {
        return;
    };
    let robert = person("robert");
    let v_inherit = vendor(&db.state, &robert, "Cedar Ridge Supply").await;
    let v_override = vendor(&db.state, &robert, "Harborline Freight").await;
    for v in [&v_inherit, &v_override] {
        set_workflow(
            &db.state,
            &robert,
            Some(v),
            json!([
                { "id": "wait", "type": "wait_for", "signal": "customer_funded" },
                { "id": "pay", "type": "pay", "release": "manual" }
            ]),
        )
        .await;
        commit(
            &db.state,
            &robert,
            "po.set_vendor_settings",
            json!({ "vendor_id": v, "require_po": true, "require_funding": true }),
        )
        .await
        .unwrap();
    }

    // Default company policy is settled, version 0.
    let def = commit(&db.state, &robert, "po.policy_get", json!({}))
        .await
        .unwrap();
    assert_eq!(def["result"]["version"], 0);
    assert_eq!(def["result"]["funding_counts"], "settled");
    assert_eq!(def["result"]["source"], "default");

    // Agents cannot set funding_counts (vendor or company default) or mix it with period_rule.
    for payload in [
        json!({ "vendor_id": v_inherit, "funding_counts": "held", "reason": "agent try" }),
        json!({ "funding_counts": "held", "reason": "company default try" }),
        json!({ "vendor_id": v_inherit, "period_rule": "nearest_start", "funding_counts": "settled", "reason": "mixed" }),
        json!({ "period_rule": "nearest_start", "reason": "no vendor" }),
    ] {
        let err = commit(&db.state, &agent("ap-bot"), "po.policy_set", payload)
            .await
            .unwrap_err();
        assert!(matches!(err, CommandError::Forbidden(_)), "{err}");
    }

    // Create bill_before while default is settled (unpinned / version 0).
    let po1 = active_po(&db, &v_inherit, "PO-POL-1", 50_000).await;
    let bill_before = make_matched_bill(&db, &v_inherit, &po1, "INV-BEFORE", 50_000).await;
    commit(
        &db.state,
        &robert,
        "po.declare_funded",
        json!({
            "po_id": po1,
            "event_key": "hold-po1",
            "status": "held",
            "received_cents": 50_000,
            "funded_on": "2027-01-15",
        }),
    )
    .await
    .unwrap();

    // Person sets company default funding_counts: "held".
    let company_set = commit(
        &db.state,
        &robert,
        "po.policy_set",
        json!({ "funding_counts": "held", "reason": "card holds accepted company-wide" }),
    )
    .await
    .unwrap();
    assert_eq!(company_set["result"]["version"], 1);
    assert_eq!(company_set["result"]["funding_counts"], "held");
    assert_eq!(company_set["result"]["source"], "company");

    // Vendor without its own policy inherits company default.
    let v_pol = commit(
        &db.state,
        &robert,
        "po.policy_get",
        json!({ "vendor_id": v_inherit }),
    )
    .await
    .unwrap();
    assert_eq!(v_pol["result"]["funding_counts"], "held");
    assert_eq!(v_pol["result"]["source"], "company");

    // Vendor override sets funding_counts back to settled for v_override only.
    let v_over = commit(
        &db.state,
        &robert,
        "po.policy_set",
        json!({ "vendor_id": v_override, "funding_counts": "settled", "reason": "settled only for this vendor" }),
    )
    .await
    .unwrap();
    assert_eq!(v_over["result"]["version"], 1);
    assert_eq!(v_over["result"]["funding_counts"], "settled");
    assert_eq!(v_over["result"]["source"], "vendor");

    // bill_before pinned nothing (settled): still waits on wait_for and has funding_not_verified!
    let before_detail = get_bill(&db, &bill_before).await;
    assert_eq!(before_detail["purchase_orders"]["customer_funded"], false);
    assert_eq!(before_detail["progress"]["status"], "waiting_for");
    assert_eq!(
        before_detail["purchase_orders"]["exception"]["kind"],
        "funding_not_verified"
    );

    // bill_after created on v_inherit pins company default (held): wait_for passes, no exception!
    let po2 = active_po(&db, &v_inherit, "PO-POL-2", 50_000).await;
    commit(
        &db.state,
        &robert,
        "po.declare_funded",
        json!({
            "po_id": po2,
            "event_key": "hold-po2",
            "status": "held",
            "received_cents": 50_000,
            "funded_on": "2027-01-15",
        }),
    )
    .await
    .unwrap();
    let bill_after = make_matched_bill(&db, &v_inherit, &po2, "INV-AFTER", 50_000).await;
    let after_detail = get_bill(&db, &bill_after).await;
    assert_eq!(after_detail["purchase_orders"]["customer_funded"], true);
    assert_eq!(after_detail["purchase_orders"]["funding_state"], "held");
    assert_eq!(
        after_detail["purchase_orders"]["policy"]["funding_counts"],
        "held"
    );
    assert!(after_detail["purchase_orders"]["exception"].is_null());
    assert_eq!(after_detail["progress"]["status"], "awaiting_release");

    // Changing company default back to settled does NOT rewrite bill_after (it pinned v1)!
    commit(
        &db.state,
        &robert,
        "po.policy_set",
        json!({ "funding_counts": "settled" }),
    )
    .await
    .unwrap();
    let after_still = get_bill(&db, &bill_after).await;
    assert_eq!(after_still["purchase_orders"]["customer_funded"], true);
    assert_eq!(after_still["progress"]["status"], "awaiting_release");

    // Bill on v_override (pinned settled) with a held PO still waits!
    let po3 = active_po(&db, &v_override, "PO-POL-3", 50_000).await;
    commit(
        &db.state,
        &robert,
        "po.declare_funded",
        json!({
            "po_id": po3,
            "event_key": "hold-po3",
            "status": "held",
            "received_cents": 50_000,
            "funded_on": "2027-01-15",
        }),
    )
    .await
    .unwrap();
    let bill_settled = make_matched_bill(&db, &v_override, &po3, "INV-SETTLED", 50_000).await;
    let settled_detail = get_bill(&db, &bill_settled).await;
    assert_eq!(settled_detail["purchase_orders"]["customer_funded"], false);
    assert_eq!(settled_detail["progress"]["status"], "waiting_for");
    assert_eq!(
        settled_detail["purchase_orders"]["exception"]["kind"],
        "funding_not_verified"
    );
    db.drop().await;
}

/// Requirement 3 (loss before charge): withdrawing or downgrading funding on a
/// PO before the vendor charges lowers the per-bill card's room under the lock
/// via the unknown-instruction-first path, and the bill waits for a person with
/// a reason naming the lost funding.
#[tokio::test]
async fn per_bill_card_withdraw_or_downgrade_before_charge_lowers_room_and_waits_for_person() {
    let Some((db, bank)) = setup().await else {
        return;
    };
    let robert = person("robert");
    let (v, vendor_card_id, mercury_card_id) =
        setup_card_vendor(&db, &bank, "Pinecrest Hauling", true).await;

    // Set vendor policy to funding_counts: "held".
    commit(
        &db.state,
        &robert,
        "po.policy_set",
        json!({ "vendor_id": v, "funding_counts": "held" }),
    )
    .await
    .unwrap();

    let po_id = active_po(&db, &v, "PO-CARD-1", 10_000).await;
    let bill_id = make_matched_bill(&db, &v, &po_id, "INV-CARD-1", 10_000).await;
    commit(
        &db.state,
        &robert,
        "po.declare_funded",
        json!({
            "po_id": po_id,
            "event_key": "hold-1",
            "status": "held",
            "received_cents": 10_000,
            "funded_on": "2027-01-15",
        }),
    )
    .await
    .unwrap();

    // Auto-pay releases the bill to the per-bill card, raising bank limit to $100.
    let paid_count = payment_worker::auto_pay(&db.state).await.unwrap();
    assert_eq!(paid_count, 1);
    assert_eq!(bank.limit_cents(&mercury_card_id), 10_000);
    assert_eq!(
        get_bill(&db, &bill_id).await["progress"]["status"],
        "released"
    );

    // Withdraw held funding BEFORE the vendor charges -> card room drops to $0!
    let withdrawn = commit(
        &db.state,
        &robert,
        "po.withdraw_funded",
        json!({ "po_id": po_id, "event_key": "hold-1", "reason": "customer hold reversed" }),
    )
    .await
    .unwrap();
    assert!(
        withdrawn["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e == "card.funding_recalled"),
        "{withdrawn}"
    );
    assert_eq!(bank.limit_cents(&mercury_card_id), 0);
    // Vendor cannot authorize now because room was withdrawn.
    assert!(!bank.authorize(
        "late-attempt",
        &mercury_card_id,
        10_000,
        "pending",
        *db.clock.lock().unwrap()
    ));

    // Bill now derives awaiting_release with a reason naming the lost funding.
    let detail = get_bill(&db, &bill_id).await;
    assert_eq!(detail["progress"]["status"], "awaiting_release");
    let reason = detail["progress"]["reason"]
        .as_str()
        .expect("lost funding reason");
    assert!(reason.contains("PO-CARD-1"), "{reason}");
    assert!(reason.contains("customer hold reversed"), "{reason}");
    assert!(detail["bill"]["released_at"].is_null());
    assert_eq!(detail["bill"]["release_by_person"], true);
    assert!(detail["card_funding_recall"].is_object());
    assert!(detail["purchase_orders"]["funding_withdrawn"].is_null());

    // Inbox lists the bill waiting for release (not a passive funding_withdrawn notice).
    let inbox = commit(&db.state, &robert, "inbox.get", json!({}))
        .await
        .unwrap();
    assert_eq!(inbox["result"]["funding_withdrawn"], json!([]));
    let row = inbox["result"]["bills"]
        .as_array()
        .unwrap()
        .iter()
        .find(|b| b["bill"]["id"] == bill_id)
        .expect("bill in inbox");
    assert_eq!(row["action"], "release");
    assert!(
        row["progress"]["reason"]
            .as_str()
            .unwrap()
            .contains("PO-CARD-1")
    );

    // Even after funding is re-declared `full`, the bill STILL waits for a person
    // (auto-pay never retries without a person).
    commit(
        &db.state,
        &robert,
        "po.declare_funded",
        json!({
            "po_id": po_id,
            "event_key": "settled-2",
            "status": "full",
            "received_cents": 10_000,
            "funded_on": "2027-01-15",
        }),
    )
    .await
    .unwrap();
    let after_refund = get_bill(&db, &bill_id).await;
    assert_eq!(after_refund["progress"]["status"], "awaiting_release");
    assert_eq!(payment_worker::auto_pay(&db.state).await.unwrap(), 0);
    assert_eq!(bank.limit_cents(&mercury_card_id), 0);

    // Person manually releases -> card room rises back to $100 and recall clears!
    let rel = confirm(
        &db.state,
        &robert,
        "bill.release",
        json!({ "bill_id": bill_id }),
    )
    .await
    .unwrap();
    assert_eq!(rel["result"]["card_plan"]["state"], "applied");
    assert_eq!(bank.limit_cents(&mercury_card_id), 10_000);
    let after_rel = get_bill(&db, &bill_id).await;
    assert_eq!(after_rel["progress"]["status"], "released");
    assert!(after_rel["card_funding_recall"].is_null());

    // Downgrade full -> held under `funding_counts: held`: STILL counts, room stays $100!
    commit(
        &db.state,
        &robert,
        "po.declare_funded",
        json!({
            "po_id": po_id,
            "event_key": "settled-2",
            "status": "held",
            "received_cents": 10_000,
            "funded_on": "2027-01-15",
        }),
    )
    .await
    .unwrap();
    assert_eq!(bank.limit_cents(&mercury_card_id), 10_000);
    assert_eq!(
        get_bill(&db, &bill_id).await["progress"]["status"],
        "released"
    );

    // Downgrade held -> partial with an unclear bank response:
    // unknown-instruction-first checkpoint records the intent, bank limit drops
    // to 0, and `card.reconcile` settles the unknown attempt cleanly.
    bank.0.lock().unwrap().lose_update_response = true;
    commit(
        &db.state,
        &robert,
        "po.declare_funded",
        json!({
            "po_id": po_id,
            "event_key": "settled-2",
            "status": "partial",
            "received_cents": 5_000,
            "funded_on": "2027-01-15",
        }),
    )
    .await
    .unwrap();
    bank.0.lock().unwrap().lose_update_response = false;
    assert_eq!(bank.limit_cents(&mercury_card_id), 0);
    let after_down = get_bill(&db, &bill_id).await;
    assert_eq!(after_down["progress"]["status"], "awaiting_release");
    assert!(
        after_down["progress"]["reason"]
            .as_str()
            .unwrap()
            .contains("downgraded from held to partial")
    );
    let writes_before = bank.limit_writes();
    commit(
        &db.state,
        &robert,
        "card.reconcile",
        json!({ "vendor_card_id": vendor_card_id }),
    )
    .await
    .unwrap();
    // Reconcile observed the bank already at $0 and settled the unknown checkpoint without rewriting.
    assert_eq!(bank.limit_writes(), writes_before);

    // Under `funding_counts: settled`, downgrading full -> held DOES lower the card room!
    let (v_settled, _, card_settled) =
        setup_card_vendor(&db, &bank, "Settled Card Vendor", false).await;
    let po_s = active_po(&db, &v_settled, "PO-SET-1", 12_000).await;
    let bill_s = make_matched_bill(&db, &v_settled, &po_s, "INV-SET-1", 12_000).await;
    commit(
        &db.state,
        &robert,
        "po.declare_funded",
        json!({
            "po_id": po_s,
            "event_key": "set-1",
            "status": "full",
            "received_cents": 12_000,
            "funded_on": "2027-01-15",
        }),
    )
    .await
    .unwrap();
    confirm(
        &db.state,
        &robert,
        "bill.release",
        json!({ "bill_id": bill_s }),
    )
    .await
    .unwrap();
    assert_eq!(bank.limit_cents(&card_settled), 12_000);
    commit(
        &db.state,
        &robert,
        "po.declare_funded",
        json!({
            "po_id": po_s,
            "event_key": "set-1",
            "status": "held",
            "received_cents": 12_000,
            "funded_on": "2027-01-15",
        }),
    )
    .await
    .unwrap();
    assert_eq!(bank.limit_cents(&card_settled), 0);
    let detail_s = get_bill(&db, &bill_s).await;
    assert_eq!(detail_s["progress"]["status"], "awaiting_release");
    assert!(
        detail_s["progress"]["reason"]
            .as_str()
            .unwrap()
            .contains("downgraded from full to held")
    );
    db.drop().await;
}

/// Requirement 3 (withdraw after charge + bank payments unchanged):
/// withdrawing funding after a paired posted or paired pending charge leaves
/// the card room untouched and shows the existing `funding_withdrawn` notice.
#[tokio::test]
async fn per_bill_card_withdraw_after_paired_charge_leaves_room_and_shows_notice() {
    let Some((db, bank)) = setup().await else {
        return;
    };
    let robert = person("robert");
    let (v, _vendor_card_id, mercury_card_id) =
        setup_card_vendor(&db, &bank, "Harborline Freight", false).await;
    commit(
        &db.state,
        &robert,
        "po.policy_set",
        json!({ "vendor_id": v, "funding_counts": "held" }),
    )
    .await
    .unwrap();

    // Case A: paired POSTED charge (marks bill paid), then withdraw funding.
    let po_posted = active_po(&db, &v, "PO-CHG-POST", 15_000).await;
    let bill_posted = make_matched_bill(&db, &v, &po_posted, "INV-CHG-POST", 15_000).await;
    commit(
        &db.state,
        &robert,
        "po.declare_funded",
        json!({
            "po_id": po_posted,
            "event_key": "hold-post",
            "status": "held",
            "received_cents": 15_000,
            "funded_on": "2027-01-15",
        }),
    )
    .await
    .unwrap();
    confirm(
        &db.state,
        &robert,
        "bill.release",
        json!({ "bill_id": bill_posted }),
    )
    .await
    .unwrap();
    assert_eq!(bank.limit_cents(&mercury_card_id), 15_000);
    assert!(bank.authorize(
        "tx-posted",
        &mercury_card_id,
        15_000,
        "sent",
        *db.clock.lock().unwrap()
    ));
    commit(&db.state, &agent("bank"), "card.sync", json!({}))
        .await
        .unwrap();
    assert_eq!(get_bill(&db, &bill_posted).await["bill"]["state"], "paid");
    let writes_before = bank.limit_writes();
    commit(
        &db.state,
        &robert,
        "po.withdraw_funded",
        json!({ "po_id": po_posted, "event_key": "hold-post", "reason": "post-charge dispute" }),
    )
    .await
    .unwrap();
    assert_eq!(bank.limit_writes(), writes_before);
    let detail_posted = get_bill(&db, &bill_posted).await;
    assert_eq!(
        detail_posted["purchase_orders"]["funding_withdrawn"]["reason"],
        "post-charge dispute"
    );

    // Case B: paired PENDING charge (bill still open & released), then withdraw funding.
    let po_pend = active_po(&db, &v, "PO-CHG-PEND", 20_000).await;
    let bill_pend = make_matched_bill(&db, &v, &po_pend, "INV-CHG-PEND", 20_000).await;
    commit(
        &db.state,
        &robert,
        "po.declare_funded",
        json!({
            "po_id": po_pend,
            "event_key": "hold-pend",
            "status": "held",
            "received_cents": 20_000,
            "funded_on": "2027-01-15",
        }),
    )
    .await
    .unwrap();
    confirm(
        &db.state,
        &robert,
        "bill.release",
        json!({ "bill_id": bill_pend }),
    )
    .await
    .unwrap();
    assert!(bank.authorize(
        "tx-pend",
        &mercury_card_id,
        20_000,
        "pending",
        *db.clock.lock().unwrap()
    ));
    commit(&db.state, &agent("bank"), "card.sync", json!({}))
        .await
        .unwrap();
    let charges = commit(
        &db.state,
        &robert,
        "card.charges",
        json!({ "vendor_id": v, "open": true }),
    )
    .await
    .unwrap();
    let pend_charge_id = charges["result"]["charges"][0]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    commit(
        &db.state,
        &robert,
        "card.match_charge",
        json!({ "charge_id": pend_charge_id, "bill_id": bill_pend }),
    )
    .await
    .unwrap();
    let writes_before = bank.limit_writes();
    let limit_before = bank.limit_cents(&mercury_card_id);
    commit(
        &db.state,
        &robert,
        "po.withdraw_funded",
        json!({ "po_id": po_pend, "event_key": "hold-pend", "reason": "ach returned" }),
    )
    .await
    .unwrap();
    // Card room is untouched; bill stays released; funding_withdrawn notice shows!
    assert_eq!(bank.limit_writes(), writes_before);
    assert_eq!(bank.limit_cents(&mercury_card_id), limit_before);
    let detail_pend = get_bill(&db, &bill_pend).await;
    assert_eq!(detail_pend["progress"]["status"], "released");
    assert_eq!(
        detail_pend["purchase_orders"]["funding_withdrawn"]["reason"],
        "ach returned"
    );
    let inbox = commit(&db.state, &robert, "inbox.get", json!({}))
        .await
        .unwrap();
    assert!(
        inbox["result"]["funding_withdrawn"]
            .as_array()
            .unwrap()
            .iter()
            .any(|n| n["bill_id"] == bill_pend),
        "{inbox}"
    );

    // If that paired pending charge later reverses at the bank, card room must
    // NOT be restored because PO funding was already withdrawn!
    bank.set_tx_status("tx-pend", "cancelled", *db.clock.lock().unwrap());
    commit(&db.state, &agent("bank"), "card.sync", json!({}))
        .await
        .unwrap();
    assert_eq!(bank.limit_cents(&mercury_card_id), 0);
    let after_rev = get_bill(&db, &bill_pend).await;
    assert_eq!(after_rev["progress"]["status"], "awaiting_release");
    assert!(after_rev["card_funding_recall"].is_object());

    // Case C: bank payment (not a card) keeps existing behaviour — nothing reversed, notice shows.
    let v_bank = vendor(&db.state, &robert, "Cedar Ridge Supply").await;
    set_workflow(
        &db.state,
        &robert,
        Some(&v_bank),
        json!([{ "id": "pay", "type": "pay", "release": "manual" }]),
    )
    .await;
    commit(
        &db.state,
        &robert,
        "po.set_vendor_settings",
        json!({ "vendor_id": v_bank, "require_po": true, "require_funding": true }),
    )
    .await
    .unwrap();
    commit(
        &db.state,
        &robert,
        "po.policy_set",
        json!({ "vendor_id": v_bank, "funding_counts": "held" }),
    )
    .await
    .unwrap();
    let prop = commit(
        &db.state,
        &robert,
        "vendor.propose_payee",
        json!({ "vendor_id": v_bank, "recipient_id": "rec-1", "method": "ach" }),
    )
    .await
    .unwrap();
    commit(
        &db.state,
        &person("alice"),
        "vendor.accept_payee",
        json!({ "proposal_id": prop["result"]["proposal"]["id"] }),
    )
    .await
    .unwrap();
    let po_bank = active_po(&db, &v_bank, "PO-BANK-1", 30_000).await;
    let bill_bank = make_matched_bill(&db, &v_bank, &po_bank, "INV-BANK-1", 30_000).await;
    commit(
        &db.state,
        &robert,
        "po.declare_funded",
        json!({
            "po_id": po_bank,
            "event_key": "hold-bank",
            "status": "held",
            "received_cents": 30_000,
            "funded_on": "2027-01-15",
        }),
    )
    .await
    .unwrap();
    confirm(
        &db.state,
        &robert,
        "bill.release",
        json!({ "bill_id": bill_bank }),
    )
    .await
    .unwrap();
    commit(
        &db.state,
        &robert,
        "po.withdraw_funded",
        json!({ "po_id": po_bank, "event_key": "hold-bank", "reason": "customer refund" }),
    )
    .await
    .unwrap();
    let detail_bank = get_bill(&db, &bill_bank).await;
    assert_eq!(detail_bank["progress"]["status"], "released");
    assert_eq!(
        detail_bank["purchase_orders"]["funding_withdrawn"]["reason"],
        "customer refund"
    );
    db.drop().await;
}

/// Requirement 3 (race test): a pending charge pairing racing a funding
/// withdrawal resolves deterministically under the payment gate's advisory lock
/// in both orderings.
#[tokio::test]
async fn pending_charge_racing_withdrawal_resolves_deterministically_under_lock() {
    let Some((db, bank)) = setup().await else {
        return;
    };
    let robert = person("robert");
    let (v, _vendor_card_id, mercury_card_id) =
        setup_card_vendor(&db, &bank, "Oakwood Logistics", false).await;
    commit(
        &db.state,
        &robert,
        "po.policy_set",
        json!({ "vendor_id": v, "funding_counts": "held" }),
    )
    .await
    .unwrap();

    // Ordering 1: pending charge wins the lock and pairs -> waiting withdrawal
    // observes the paired charge, leaves room untouched, shows notice.
    {
        let po_id = active_po(&db, &v, "PO-RACE-1", 10_000).await;
        let bill_id = make_matched_bill(&db, &v, &po_id, "INV-RACE-1", 10_000).await;
        commit(
            &db.state,
            &robert,
            "po.declare_funded",
            json!({
                "po_id": po_id,
                "event_key": "race-1",
                "status": "held",
                "received_cents": 10_000,
                "funded_on": "2027-01-15",
            }),
        )
        .await
        .unwrap();
        confirm(
            &db.state,
            &robert,
            "bill.release",
            json!({ "bill_id": bill_id }),
        )
        .await
        .unwrap();
        assert_eq!(bank.limit_cents(&mercury_card_id), 10_000);
        // Pending charge arrives and is synced into Payvy (not yet paired).
        assert!(bank.authorize(
            "tx-race-1",
            &mercury_card_id,
            10_000,
            "pending",
            *db.clock.lock().unwrap()
        ));
        commit(&db.state, &agent("bank"), "card.sync", json!({}))
            .await
            .unwrap();
        let charge_id: Uuid = commit(
            &db.state,
            &robert,
            "card.charges",
            json!({ "vendor_id": v, "open": true }),
        )
        .await
        .unwrap()["result"]["charges"][0]["id"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();

        // Hold the payment gate lock; spawn po.withdraw_funded and prove it waits!
        let mut hold = db.state.store.begin(DEFAULT_ORG).await.unwrap();
        po_store::lock_outside_payments(&mut hold, DEFAULT_ORG)
            .await
            .unwrap();
        let state = db.state.clone();
        let po_clone = po_id.clone();
        let withdrawing = tokio::spawn(async move {
            commit(
                &state,
                &person("robert"),
                "po.withdraw_funded",
                json!({ "po_id": po_clone, "event_key": "race-1", "reason": "raced hold drop" }),
            )
            .await
        });
        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        assert!(
            !withdrawing.is_finished(),
            "po.withdraw_funded must wait while the payment gate lock is held"
        );

        // Inside the lock (charge wins): pair the pending charge to the bill and commit!
        let bill_uuid: Uuid = bill_id.parse().unwrap();
        let now = *db.clock.lock().unwrap();
        payvy_store::cards::set_charge_bills(
            &mut hold,
            DEFAULT_ORG,
            charge_id,
            &[(bill_uuid, 10_000)],
            "person",
            "robert",
            now,
        )
        .await
        .unwrap();
        hold.commit().await.unwrap();

        // Waiting withdrawal now finishes, sees the paired pending charge, and does NOT recall!
        let writes_before = bank.limit_writes();
        withdrawing.await.unwrap().unwrap();
        assert_eq!(bank.limit_writes(), writes_before);
        let detail = get_bill(&db, &bill_id).await;
        assert_eq!(detail["progress"]["status"], "released");
        assert!(detail["card_funding_recall"].is_null());
        assert_eq!(
            detail["purchase_orders"]["funding_withdrawn"]["reason"],
            "raced hold drop"
        );
        // Settle tx-race-1 so it's out of open charges for Ordering 2.
        bank.set_tx_status("tx-race-1", "sent", *db.clock.lock().unwrap());
        commit(&db.state, &agent("bank"), "card.sync", json!({}))
            .await
            .unwrap();
    }

    // Ordering 2: withdrawal wins the lock -> lowers room to $0 and recalls the
    // bill; waiting `card.match_charge` pairs the pending charge to the now-unreleased
    // bill, which stays waiting for a person (never auto-settles even when posted).
    {
        let po_id = active_po(&db, &v, "PO-RACE-2", 18_000).await;
        let bill_id = make_matched_bill(&db, &v, &po_id, "INV-RACE-2", 18_000).await;
        commit(
            &db.state,
            &robert,
            "po.declare_funded",
            json!({
                "po_id": po_id,
                "event_key": "race-2",
                "status": "held",
                "received_cents": 18_000,
                "funded_on": "2027-01-15",
            }),
        )
        .await
        .unwrap();
        confirm(
            &db.state,
            &robert,
            "bill.release",
            json!({ "bill_id": bill_id }),
        )
        .await
        .unwrap();
        // Pending charge arrives at the bank before limit drops.
        assert!(bank.authorize(
            "tx-race-2",
            &mercury_card_id,
            18_000,
            "pending",
            *db.clock.lock().unwrap()
        ));
        commit(&db.state, &agent("bank"), "card.sync", json!({}))
            .await
            .unwrap();
        let charge_id = commit(
            &db.state,
            &robert,
            "card.charges",
            json!({ "vendor_id": v, "open": true }),
        )
        .await
        .unwrap()["result"]["charges"][0]["id"]
            .as_str()
            .unwrap()
            .to_owned();

        // Hold the payment gate lock; spawn `card.match_charge` and prove it waits!
        let mut hold = db.state.store.begin(DEFAULT_ORG).await.unwrap();
        po_store::lock_outside_payments(&mut hold, DEFAULT_ORG)
            .await
            .unwrap();
        let state = db.state.clone();
        let bill_clone = bill_id.clone();
        let charge_clone = charge_id.clone();
        let matching = tokio::spawn(async move {
            commit(
                &state,
                &person("robert"),
                "card.match_charge",
                json!({ "charge_id": charge_clone, "bill_id": bill_clone }),
            )
            .await
        });
        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        assert!(
            !matching.is_finished(),
            "card.match_charge must wait while the payment gate lock is held"
        );

        // Inside the lock (withdrawal wins): withdraw funding & recall the bill, then release lock!
        let po_uuid: Uuid = po_id.parse().unwrap();
        let bill_uuid: Uuid = bill_id.parse().unwrap();
        let card_uuid = payvy_store::cards::funding::active_card_for_release(&mut hold, bill_uuid)
            .await
            .unwrap()
            .unwrap();
        let row = po_store::funding_by_key(&mut hold, po_uuid, "race-2", true)
            .await
            .unwrap()
            .unwrap();
        let now = *db.clock.lock().unwrap();
        po_store::withdraw_funding(&mut hold, row.id, "robert", now, "raced withdrawal won")
            .await
            .unwrap();
        payvy_store::unrelease_bill(&mut hold, bill_uuid)
            .await
            .unwrap();
        payvy_store::cards::funding::insert_recall(
            &mut hold,
            DEFAULT_ORG,
            bill_uuid,
            card_uuid,
            po_uuid,
            "PO-RACE-2",
            row.id,
            "Card room withdrawn: customer funding on PO PO-RACE-2 was withdrawn (raced withdrawal won)",
            "robert",
            now,
        )
        .await
        .unwrap();
        hold.commit().await.unwrap();

        // Waiting match_charge finishes: pairs the pending charge, reconciles limit to $0!
        matching.await.unwrap().unwrap();
        assert_eq!(bank.limit_cents(&mercury_card_id), 0);
        // Even if that charge posts later, the bill stays open & awaiting_release for a person!
        bank.set_tx_status("tx-race-2", "sent", *db.clock.lock().unwrap());
        commit(&db.state, &agent("bank"), "card.sync", json!({}))
            .await
            .unwrap();
        let detail = get_bill(&db, &bill_id).await;
        assert_eq!(detail["bill"]["state"], "open");
        assert_eq!(detail["progress"]["status"], "awaiting_release");
        assert!(
            detail["progress"]["reason"]
                .as_str()
                .unwrap()
                .contains("PO-RACE-2")
        );
    }
    db.drop().await;
}

/// Requirement 4: end-to-end auto-pay test — vendor with a per-bill card on
/// file, `require_po` and `require_funding` on, automatic pay step. Under
/// `funding_counts: held`, a bill matched to a PO with a `held` row
/// auto-releases to the card (no override); the same bill under `settled` waits
/// with `funding_not_verified`.
#[tokio::test]
async fn auto_pay_card_on_file_with_held_vs_settled_policy() {
    let Some((db, bank)) = setup().await else {
        return;
    };
    let robert = person("robert");
    let (v, _vendor_card_id, mercury_card_id) =
        setup_card_vendor(&db, &bank, "Summit Disposal", true).await;

    // 1. Under default `settled` policy: bill matched to a PO with a `held` row
    //    carries `funding_not_verified` and does NOT auto-release.
    let po_settled = active_po(&db, &v, "PO-AUTO-S", 25_000).await;
    commit(
        &db.state,
        &robert,
        "po.declare_funded",
        json!({
            "po_id": po_settled,
            "event_key": "hold-s",
            "status": "held",
            "received_cents": 25_000,
            "funded_on": "2027-01-15",
        }),
    )
    .await
    .unwrap();
    let bill_settled = make_matched_bill(&db, &v, &po_settled, "INV-AUTO-S", 25_000).await;
    let detail_s = get_bill(&db, &bill_settled).await;
    assert_eq!(
        detail_s["purchase_orders"]["exception"]["kind"],
        "funding_not_verified"
    );
    assert_eq!(detail_s["purchase_orders"]["funding_state"], "held");
    // Payment worker skips it (or bill.auto_pay refuses on funding_not_verified) and limit stays $0.
    let _ = payment_worker::auto_pay(&db.state).await.unwrap();
    assert_eq!(bank.limit_cents(&mercury_card_id), 0);
    assert_eq!(
        get_bill(&db, &bill_settled).await["bill"]["released_at"],
        Value::Null
    );

    // 2. Switch vendor policy to `funding_counts: held`: a new bill matched to
    //    a PO with a `held` row has no exception, needs no override, evaluates
    //    to `ready_to_pay`, and auto-releases to the card!
    commit(
        &db.state,
        &robert,
        "po.policy_set",
        json!({ "vendor_id": v, "funding_counts": "held" }),
    )
    .await
    .unwrap();
    let po_held = active_po(&db, &v, "PO-AUTO-H", 40_000).await;
    commit(
        &db.state,
        &robert,
        "po.declare_funded",
        json!({
            "po_id": po_held,
            "event_key": "hold-h",
            "status": "held",
            "received_cents": 40_000,
            "funded_on": "2027-01-15",
        }),
    )
    .await
    .unwrap();
    let bill_held = make_matched_bill(&db, &v, &po_held, "INV-AUTO-H", 40_000).await;
    let detail_h = get_bill(&db, &bill_held).await;
    assert!(detail_h["purchase_orders"]["exception"].is_null());
    assert_eq!(detail_h["purchase_orders"]["customer_funded"], true);
    assert_eq!(detail_h["purchase_orders"]["funding_state"], "held");
    assert_eq!(detail_h["progress"]["status"], "ready_to_pay");

    // Payment worker auto-releases bill_held to the card and raises the limit to $400.
    let released = payment_worker::auto_pay(&db.state).await.unwrap();
    assert_eq!(released, 1);
    assert_eq!(bank.limit_cents(&mercury_card_id), 40_000);
    let after_h = get_bill(&db, &bill_held).await;
    assert_eq!(after_h["progress"]["status"], "released");
    assert_eq!(after_h["card_funding"]["state"], "applied");
    assert_eq!(after_h["card_funding"]["purpose"], "auto_release");
    // Meanwhile bill_settled (which pinned `settled`) is STILL unreleased.
    assert!(get_bill(&db, &bill_settled).await["bill"]["released_at"].is_null());
    db.drop().await;
}
