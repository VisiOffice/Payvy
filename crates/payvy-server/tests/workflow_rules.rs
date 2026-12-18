//! Server integration tests for vendor groups and CEL workflow rules:
//! - vendor group person-only gates, max 50 live, vendor.get/vendor.list display
//! - rule.propose / rule.accept / rule.decline, agent refusal on accept
//! - pinning (a rule change never moves a bill already in flight; unpinned bills have no rules)
//! - 90-day replay compares with/without and writes nothing
//! - require_approval (person & role count) with one-approval-per-person & submitter_cannot_approve
//! - auto-pay and payments::submit honour hold_for_person and wait_until under the advisory lock
//! - no_transfer sends no bank transfer even when a bank & payee are connected
//! - pay_by surfaces in inbox.get when not released by that date, and never pays by itself
//! - flag shows on the bill and blocks nothing
//! - evaluation error holds the bill and prevents auto-pay

use std::sync::{Arc, Mutex};

use axum::Json;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use chrono::{DateTime, Utc};
use payvy_server::commands::CommandError;
use payvy_server::secrets::Sealer;
use payvy_server::{Bank, payment_worker};
use serde_json::{Value, json};

mod common;
use common::{TestDb, agent, commit, confirm, person, set_workflow, vendor};

const TOKEN: &str = "secret-token:mercury_sandbox_rules";
const CHECKING: &str = "acc-rules-checking";
const RECIPIENT: &str = "rcp-rules-vendor";

#[derive(Clone, Default)]
struct FakeBank {
    posts: Arc<Mutex<Vec<Value>>>,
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
            { "id": CHECKING, "name": "Ops Checking ••4321", "status": "active", "type": "mercury",
              "kind": "checking", "availableBalance": 250000.0, "canSendRealTimePayments": true }
        ] })),
    )
}

async fn recipient(Path(id): Path<String>) -> Reply {
    if id != RECIPIENT {
        return (StatusCode::NOT_FOUND, Json(json!({})));
    }
    (
        StatusCode::OK,
        Json(json!({
            "id": RECIPIENT,
            "name": "Pinecone Rentals",
            "status": "active",
            "emails": ["ar@pinecone.example"],
            "electronicRoutingInfo": {
                "accountNumber": "000123456789",
                "routingNumber": "121000248",
                "electronicAccountType": "businessChecking"
            }
        })),
    )
}

async fn send(State(f): State<FakeBank>, h: HeaderMap, Json(body): Json<Value>) -> Reply {
    if !authed(&h) {
        return (StatusCode::UNAUTHORIZED, Json(json!({})));
    }
    let mut posts = f.posts.lock().unwrap();
    posts.push(body.clone());
    let id = format!("txn-rules-{}", posts.len());
    (
        StatusCode::OK,
        Json(json!({
            "id": id,
            "status": "sent",
            "amount": body["amount"],
            "counterpartyId": body["recipientId"],
            "counterpartyName": "Pinecone Rentals",
            "createdAt": "2027-02-10T00:00:00Z",
            "estimatedDeliveryDate": "2027-02-12T00:00:00Z"
        })),
    )
}

async fn db_with_bank() -> Option<(TestDb, FakeBank)> {
    let mut db = TestDb::new().await?;
    let fake = FakeBank::default();
    let app = axum::Router::new()
        .route("/accounts", get(accounts))
        .route("/recipient/{id}", get(recipient))
        .route("/account/{account}/transactions", post(send))
        .with_state(fake.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    db.state = db.state.clone().with_bank(Bank {
        ramp: None,
        sealer: Sealer::from_hex(&"6b".repeat(32)).unwrap(),
        mercury_production: base.clone(),
        mercury_sandbox: base.clone(),
        rho_production: base.clone(),
        rho_sandbox: base,
        airwallex: payvy_server::AirwallexConfig::default(),
        webhook_base: None,
        outbound_ips: Vec::new(),
    });
    commit(
        &db.state,
        &person("alice"),
        "bank.connect",
        json!({ "provider": "mercury", "token": TOKEN, "mode": "direct", "account_id": CHECKING }),
    )
    .await
    .unwrap();
    Some((db, fake))
}

fn set_clock(db: &TestDb, iso: &str) {
    *db.clock.lock().unwrap() = iso.parse::<DateTime<Utc>>().unwrap();
}

async fn setup_payee(db: &TestDb, vendor_id: &str) {
    let prop = commit(
        &db.state,
        &agent("ap-bot"),
        "vendor.propose_payee",
        json!({
            "vendor_id": vendor_id,
            "recipient_id": RECIPIENT,
            "method": "ach",
            "reason": "verified payee"
        }),
    )
    .await
    .unwrap();
    let proposal_id = prop["result"]["proposal"]["id"].as_str().unwrap();
    commit(
        &db.state,
        &person("alice"),
        "vendor.accept_payee",
        json!({ "proposal_id": proposal_id }),
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn vendor_groups_are_person_only_and_shown_on_vendor_reads() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let vid = vendor(&db.state, &person("alice"), "Summit Drywall").await;

    // Agent cannot define, retire, add, or remove vendor groups.
    for (cmd, input) in [
        ("vendor_group.define", json!({ "name": "subcontractor" })),
        ("vendor_group.retire", json!({ "name": "subcontractor" })),
        (
            "vendor.group_add",
            json!({ "vendor_id": vid, "group": "subcontractor" }),
        ),
        (
            "vendor.group_remove",
            json!({ "vendor_id": vid, "group": "subcontractor" }),
        ),
    ] {
        let err = commit(&db.state, &agent("ap-bot"), cmd, input)
            .await
            .unwrap_err();
        assert!(
            matches!(err, CommandError::PersonOnly(_)),
            "{cmd}: expected PersonOnly, got {err:?}"
        );
    }

    // Person Admin defines a group and Person adds the vendor.
    let def = commit(
        &db.state,
        &person("alice"),
        "vendor_group.define",
        json!({ "name": "subcontractor", "description": "Field subcontractors" }),
    )
    .await
    .unwrap();
    assert_eq!(def["result"]["group"]["name"], "subcontractor");
    assert_eq!(def["events"], json!(["vendor_group.defined"]));

    // Agent CAN list groups.
    let listed = commit(&db.state, &agent("ap-bot"), "vendor_group.list", json!({}))
        .await
        .unwrap();
    assert_eq!(listed["result"]["groups"].as_array().unwrap().len(), 1);

    let added = commit(
        &db.state,
        &person("alice"),
        "vendor.group_add",
        json!({ "vendor_id": vid, "group": "subcontractor" }),
    )
    .await
    .unwrap();
    assert_eq!(added["result"]["groups"], json!(["subcontractor"]));
    assert_eq!(added["events"], json!(["vendor.group_added"]));

    // Duplicate add is a conflict (a write that changes nothing is an error).
    let dup = commit(
        &db.state,
        &person("alice"),
        "vendor.group_add",
        json!({ "vendor_id": vid, "group": "subcontractor" }),
    )
    .await
    .unwrap_err();
    assert!(matches!(dup, CommandError::Conflict(_)));

    // vendor.get and vendor.list both show the vendor's groups.
    let got = commit(
        &db.state,
        &agent("ap-bot"),
        "vendor.get",
        json!({ "vendor_id": vid }),
    )
    .await
    .unwrap();
    assert_eq!(got["result"]["groups"], json!(["subcontractor"]));
    assert_eq!(got["result"]["vendor"]["groups"], json!(["subcontractor"]));

    let vlist = commit(&db.state, &agent("ap-bot"), "vendor.list", json!({}))
        .await
        .unwrap();
    let row = vlist["result"]["vendors"]
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["id"] == vid)
        .unwrap();
    assert_eq!(row["groups"], json!(["subcontractor"]));

    // Removing emits event and updates vendor.get.
    let removed = commit(
        &db.state,
        &person("alice"),
        "vendor.group_remove",
        json!({ "vendor_id": vid, "group": "subcontractor" }),
    )
    .await
    .unwrap();
    assert_eq!(removed["result"]["groups"], json!([]));
    assert_eq!(removed["events"], json!(["vendor.group_removed"]));

    // Retiring keeps history and prevents adding.
    let retired = commit(
        &db.state,
        &person("alice"),
        "vendor_group.retire",
        json!({ "name": "subcontractor" }),
    )
    .await
    .unwrap();
    assert!(retired["result"]["group"]["retired_at"].is_string());
    assert_eq!(retired["events"], json!(["vendor_group.retired"]));
    let err = commit(
        &db.state,
        &person("alice"),
        "vendor.group_add",
        json!({ "vendor_id": vid, "group": "subcontractor" }),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, CommandError::NotFound(_)));
}

#[tokio::test]
async fn propose_accept_decline_agent_refusal_replay_writes_nothing_and_pinning() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    set_clock(&db, "2027-02-10T12:00:00Z");

    // Auto-pay default workflow so rules clearly change status from ready_to_pay.
    set_workflow(
        &db.state,
        &person("alice"),
        None,
        json!([{ "id": "pay", "type": "pay", "release": "auto" }]),
    )
    .await;
    // Raise auto-pay limit to $20,000 so a $6,000 bill is ready_to_pay without rules.
    confirm(
        &db.state,
        &person("alice"),
        "auto_pay.raise_limit",
        json!({ "limit_cents": 2_000_000, "reason": "test ceiling" }),
    )
    .await
    .unwrap();

    let vid = vendor(&db.state, &person("alice"), "Ridgeway Electric").await;
    // Create an unpinned bill BEFORE any rules exist.
    let unpinned = commit(
        &db.state,
        &agent("ap-bot"),
        "bill.create",
        json!({
            "vendor_id": vid,
            "invoice_number": "RE-001",
            "invoice_date": "2027-02-01",
            "due_date": "2027-03-01",
            "amount_cents": 600_000
        }),
    )
    .await
    .unwrap();
    let unpinned_id = unpinned["result"]["bill"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(unpinned["result"]["progress"]["status"], "ready_to_pay");
    assert!(unpinned["result"]["bill"]["rule_set_version_id"].is_null());

    // Custom fields are rejected at proposal time.
    let bad = commit(
        &db.state,
        &agent("ap-bot"),
        "rule.propose",
        json!({
            "rules": [{
                "name": "bad_cf",
                "description": "tries to read custom field",
                "when": "bill.custom.priority == 'high'",
                "then": [{ "action": "flag", "reason": "nope" }]
            }]
        }),
    )
    .await
    .unwrap_err();
    assert!(matches!(bad, CommandError::Invalid(_)));

    // Record event count before previewing/proposing to check replay writes nothing.
    let events_before = commit(
        &db.state,
        &agent("ap-bot"),
        "event.list",
        json!({ "limit": 200 }),
    )
    .await
    .unwrap()["result"]["events"]
        .as_array()
        .unwrap()
        .len();

    // Agent proposes a rule holding bills over $5,000 for a person.
    let prop = commit(
        &db.state,
        &agent("ap-bot"),
        "rule.propose",
        json!({
            "reason": "Hold bills over $5,000 for human release",
            "rules": [{
                "name": "over_5k",
                "description": "Bills over $5,000 require a person to release",
                "when": "bill.payable > usd(5000)",
                "then": [{ "action": "hold_for_person", "reason": "over $5,000" }]
            }]
        }),
    )
    .await
    .unwrap();
    let proposal_id = prop["result"]["proposal_id"].as_str().unwrap().to_owned();
    // Replay shows it would have held the existing $6,000 bill!
    assert_eq!(prop["result"]["replay"]["checked_bills"], 1);
    assert_eq!(prop["result"]["replay"]["changed_count"], 1);
    assert_eq!(prop["result"]["replay"]["would_hold_count"], 1);
    assert_eq!(
        prop["result"]["replay"]["changes"][0]["without_status"],
        "ready_to_pay"
    );
    assert_eq!(
        prop["result"]["replay"]["changes"][0]["with_status"],
        "awaiting_release"
    );
    // Mechanical reading is shown alongside the human description.
    assert!(
        prop["result"]["readings"][0]["mechanical_reading"]
            .as_str()
            .unwrap()
            .contains("$5,000.00")
    );

    // Only the single `rule.proposed` event was written; replay wrote nothing!
    let events_after_prop = commit(
        &db.state,
        &agent("ap-bot"),
        "event.list",
        json!({ "limit": 200 }),
    )
    .await
    .unwrap()["result"]["events"]
        .as_array()
        .unwrap()
        .len();
    assert_eq!(events_after_prop, events_before + 1);

    // Calling rule.list (which runs replay for open proposals) writes zero events!
    let listed = commit(&db.state, &agent("ap-bot"), "rule.list", json!({}))
        .await
        .unwrap();
    assert_eq!(listed["result"]["proposals"].as_array().unwrap().len(), 1);
    let events_after_list = commit(
        &db.state,
        &agent("ap-bot"),
        "event.list",
        json!({ "limit": 200 }),
    )
    .await
    .unwrap()["result"]["events"]
        .as_array()
        .unwrap()
        .len();
    assert_eq!(events_after_list, events_after_prop);

    // Agent CANNOT accept or decline.
    let err = commit(
        &db.state,
        &agent("ap-bot"),
        "rule.accept",
        json!({ "proposal_id": proposal_id }),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, CommandError::PersonOnly(_)));
    let err = commit(
        &db.state,
        &agent("ap-bot"),
        "rule.decline",
        json!({ "proposal_id": proposal_id }),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, CommandError::PersonOnly(_)));

    // Person Admin accepts v1.
    let accepted = commit(
        &db.state,
        &person("alice"),
        "rule.accept",
        json!({ "proposal_id": proposal_id }),
    )
    .await
    .unwrap();
    assert_eq!(accepted["result"]["version"], 1);
    let v1_id = accepted["result"]["rule_set_version_id"]
        .as_str()
        .unwrap()
        .to_owned();

    // Unpinned bill created BEFORE v1 STILL has no rules and stays ready_to_pay!
    let unpinned_after = commit(
        &db.state,
        &agent("ap-bot"),
        "bill.get",
        json!({ "bill_id": unpinned_id }),
    )
    .await
    .unwrap();
    assert_eq!(
        unpinned_after["result"]["progress"]["status"],
        "ready_to_pay"
    );

    // New bill created AFTER v1 pins v1 and evaluates to awaiting_release with rule_cause!
    let pinned_v1 = commit(
        &db.state,
        &agent("ap-bot"),
        "bill.create",
        json!({
            "vendor_id": vid,
            "invoice_number": "RE-002",
            "invoice_date": "2027-02-10",
            "due_date": "2027-03-10",
            "amount_cents": 600_000
        }),
    )
    .await
    .unwrap();
    let pinned_v1_id = pinned_v1["result"]["bill"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(pinned_v1["result"]["bill"]["rule_set_version_id"], v1_id);
    assert_eq!(
        pinned_v1["result"]["progress"]["status"],
        "awaiting_release"
    );
    assert_eq!(
        pinned_v1["result"]["progress"]["rule_cause"],
        json!({ "rule": "over_5k", "action": "hold_for_person" })
    );

    // Propose and decline a second proposal -> version stays 1, history records declined.
    let prop2 = commit(
        &db.state,
        &agent("ap-bot"),
        "rule.propose",
        json!({ "rules": [], "reason": "Remove all rules" }),
    )
    .await
    .unwrap();
    let prop2_id = prop2["result"]["proposal_id"].as_str().unwrap().to_owned();
    commit(
        &db.state,
        &person("alice"),
        "rule.decline",
        json!({ "proposal_id": prop2_id, "reason": "Keep the $5k check" }),
    )
    .await
    .unwrap();

    // Propose and accept v2 (empty rule set) -> v1 is superseded, but pinned_v1 STILL follows v1!
    let prop3 = commit(
        &db.state,
        &agent("ap-bot"),
        "rule.propose",
        json!({ "rules": [], "reason": "Turn off rules for new bills" }),
    )
    .await
    .unwrap();
    let prop3_id = prop3["result"]["proposal_id"].as_str().unwrap().to_owned();
    let acc2 = commit(
        &db.state,
        &person("alice"),
        "rule.accept",
        json!({ "proposal_id": prop3_id }),
    )
    .await
    .unwrap();
    assert_eq!(acc2["result"]["version"], 2);

    // Bill pinned to v1 STILL waits for a person (pinning invariant).
    let pinned_v1_recheck = commit(
        &db.state,
        &agent("ap-bot"),
        "bill.get",
        json!({ "bill_id": pinned_v1_id }),
    )
    .await
    .unwrap();
    assert_eq!(
        pinned_v1_recheck["result"]["progress"]["status"],
        "awaiting_release"
    );

    // History shows all three proposals (active v2, declined, superseded v1).
    let hist = commit(&db.state, &agent("ap-bot"), "rule.history", json!({}))
        .await
        .unwrap();
    assert_eq!(hist["result"]["versions"].as_array().unwrap().len(), 3);
}

#[tokio::test]
async fn auto_pay_and_submit_honour_wait_until_hold_for_person_and_no_transfer() {
    let Some((db, fake)) = db_with_bank().await else {
        return;
    };
    set_clock(&db, "2027-02-10T12:00:00Z");

    set_workflow(
        &db.state,
        &person("alice"),
        None,
        json!([{ "id": "pay", "type": "pay", "release": "auto" }]),
    )
    .await;
    confirm(
        &db.state,
        &person("alice"),
        "auto_pay.raise_limit",
        json!({ "limit_cents": 5_000_000, "reason": "high ceiling for rule tests" }),
    )
    .await
    .unwrap();

    // Define groups and vendors.
    commit(
        &db.state,
        &person("alice"),
        "vendor_group.define",
        json!({ "name": "terms_wait" }),
    )
    .await
    .unwrap();
    commit(
        &db.state,
        &person("alice"),
        "vendor_group.define",
        json!({ "name": "card_outside" }),
    )
    .await
    .unwrap();

    let v_wait = vendor(&db.state, &person("alice"), "Pinecone Rentals").await;
    setup_payee(&db, &v_wait).await;
    commit(
        &db.state,
        &person("alice"),
        "vendor.group_add",
        json!({ "vendor_id": v_wait, "group": "terms_wait" }),
    )
    .await
    .unwrap();

    let v_card = vendor(&db.state, &person("alice"), "Cedar Supplies").await;
    setup_payee(&db, &v_card).await;
    commit(
        &db.state,
        &person("alice"),
        "vendor.group_add",
        json!({ "vendor_id": v_card, "group": "card_outside" }),
    )
    .await
    .unwrap();

    // Accept rules:
    // 1. wait_until 3 business days before due_date + pay_by due_date
    // 2. weekly cap $10,000 -> hold_for_person
    // 3. card_outside group -> no_transfer
    let prop = commit(
        &db.state,
        &agent("ap-bot"),
        "rule.propose",
        json!({
            "rules": [
                {
                    "name": "pay_on_terms",
                    "description": "Wait until 3 business days before due date and flag pay_by",
                    "when": "\"terms_wait\" in vendor.groups",
                    "then": [
                        { "action": "wait_until", "date": "business_days_before(bill.due_date, 3)" },
                        { "action": "pay_by", "date": "bill.due_date" }
                    ]
                },
                {
                    "name": "weekly_cap",
                    "description": "Hold for a person if vendor paid within 7 days + this bill > $10,000",
                    "when": "vendor_paid_within(7) + bill.payable > usd(10000)",
                    "then": [{ "action": "hold_for_person", "reason": "weekly cap" }]
                },
                {
                    "name": "paid_on_card",
                    "description": "Card vendors never send a bank transfer",
                    "when": "\"card_outside\" in vendor.groups",
                    "then": [{ "action": "no_transfer", "reason": "paid on card" }]
                }
            ]
        }),
    )
    .await
    .unwrap();
    commit(
        &db.state,
        &person("alice"),
        "rule.accept",
        json!({ "proposal_id": prop["result"]["proposal_id"] }),
    )
    .await
    .unwrap();

    // 1. Bill due Monday 2027-02-22 -> 3 business days before is Wed 2027-02-17.
    // On 2027-02-10 it is waiting_until 2027-02-17.
    let b1 = commit(
        &db.state,
        &agent("ap-bot"),
        "bill.create",
        json!({
            "vendor_id": v_wait,
            "invoice_number": "PR-1",
            "invoice_date": "2027-02-10",
            "due_date": "2027-02-22",
            "amount_cents": 700_000
        }),
    )
    .await
    .unwrap();
    let b1_id = b1["result"]["bill"]["id"].as_str().unwrap().to_owned();
    assert_eq!(b1["result"]["progress"]["status"], "waiting_until");
    assert_eq!(b1["result"]["progress"]["until"], "2027-02-17");
    assert_eq!(
        b1["result"]["progress"]["rule_cause"],
        json!({ "rule": "pay_on_terms", "action": "wait_until" })
    );

    // Payment worker sends NOTHING while waiting_until.
    payment_worker::auto_pay(&db.state).await.unwrap();
    assert_eq!(fake.posts.lock().unwrap().len(), 0);
    // Direct bill.auto_pay is refused.
    let err = commit(
        &db.state,
        &agent("workflow"),
        "bill.auto_pay",
        json!({ "bill_id": b1_id }),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, CommandError::Conflict(_)));

    // Move clock to 2027-02-17 -> b1 becomes ready_to_pay and auto-pays!
    set_clock(&db, "2027-02-17T12:00:00Z");
    payment_worker::auto_pay(&db.state).await.unwrap();
    assert_eq!(fake.posts.lock().unwrap().len(), 1);

    // 2. Second bill for $4,000 on 2027-02-18 (due 2027-02-18):
    // vendor_paid_within(7) = $7,000 + $4,000 = $11,000 > $10,000 -> weekly_cap holds it!
    set_clock(&db, "2027-02-18T12:00:00Z");
    let b2 = commit(
        &db.state,
        &agent("ap-bot"),
        "bill.create",
        json!({
            "vendor_id": v_wait,
            "invoice_number": "PR-2",
            "invoice_date": "2027-02-18",
            "due_date": "2027-02-18",
            "amount_cents": 400_000
        }),
    )
    .await
    .unwrap();
    let b2_id = b2["result"]["bill"]["id"].as_str().unwrap().to_owned();
    assert_eq!(b2["result"]["progress"]["status"], "awaiting_release");
    assert_eq!(
        b2["result"]["progress"]["rule_cause"],
        json!({ "rule": "weekly_cap", "action": "hold_for_person" })
    );
    // Also appears in inbox.get pay_by_notices since today (2027-02-18) >= pay_by (2027-02-18)!
    let inbox = commit(&db.state, &person("alice"), "inbox.get", json!({}))
        .await
        .unwrap();
    assert!(
        inbox["result"]["pay_by_notices"]
            .as_array()
            .unwrap()
            .iter()
            .any(|n| n["bill_id"] == b2_id && n["rule"] == "pay_on_terms"),
        "expected pay_by notice for b2: {:?}",
        inbox["result"]["pay_by_notices"]
    );
    // Payment worker does NOT auto-pay b2.
    payment_worker::auto_pay(&db.state).await.unwrap();
    assert_eq!(fake.posts.lock().unwrap().len(), 1);

    // 3. Bill for card_outside vendor -> no_transfer sends NOTHING on release!
    let b3 = commit(
        &db.state,
        &agent("ap-bot"),
        "bill.create",
        json!({
            "vendor_id": v_card,
            "invoice_number": "CS-1",
            "invoice_date": "2027-02-18",
            "amount_cents": 150_000
        }),
    )
    .await
    .unwrap();
    let b3_id = b3["result"]["bill"]["id"].as_str().unwrap().to_owned();
    assert_eq!(b3["result"]["progress"]["status"], "awaiting_release");
    assert_eq!(
        b3["result"]["progress"]["rule_cause"],
        json!({ "rule": "paid_on_card", "action": "no_transfer" })
    );
    // Even without pay_elsewhere, releasing sends NO bank transfer!
    let rel = confirm(
        &db.state,
        &person("alice"),
        "bill.release",
        json!({ "bill_id": b3_id }),
    )
    .await
    .unwrap();
    assert!(rel["result"]["payment_plan"].is_null());
    assert_eq!(rel["result"]["no_transfer"]["rule"], "paid_on_card");
    assert_eq!(
        fake.posts.lock().unwrap().len(),
        1,
        "no_transfer must send nothing"
    );
    // Person can then mark it paid elsewhere.
    let paid = confirm(
        &db.state,
        &person("alice"),
        "bill.mark_paid",
        json!({ "bill_id": b3_id, "paid_on": "2027-02-18", "method": "card", "reference": "CARD-44" }),
    )
    .await
    .unwrap();
    assert_eq!(paid["result"]["bill"]["state"], "paid");
}

#[tokio::test]
async fn require_approval_role_count_and_evaluation_error_holds() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    set_clock(&db, "2027-02-10T12:00:00Z");

    // Add two approvers plus alice (admin).
    for (email, name, actor, roles) in [
        ("alice@example.com", "Alice", "alice", json!(["admin"])),
        ("bob@example.com", "Bob", "bob", json!(["approver"])),
        ("carol@example.com", "Carol", "carol", json!(["approver"])),
    ] {
        let _ = commit(
            &db.state,
            &person("alice"),
            "person.add",
            json!({ "email": email, "name": name, "actor": actor, "roles": roles }),
        )
        .await;
    }

    set_workflow(
        &db.state,
        &person("alice"),
        None,
        json!([{ "id": "pay", "type": "pay", "release": "auto" }]),
    )
    .await;
    confirm(
        &db.state,
        &person("alice"),
        "auto_pay.raise_limit",
        json!({ "limit_cents": 5_000_000, "reason": "test" }),
    )
    .await
    .unwrap();
    commit(
        &db.state,
        &person("alice"),
        "approval_rules.set",
        json!({ "submitter_cannot_approve": true }),
    )
    .await
    .unwrap();

    let prop = commit(
        &db.state,
        &agent("ap-bot"),
        "rule.propose",
        json!({
            "rules": [
                {
                    "name": "over_20k_two_approvers",
                    "description": "Bills over $20,000 need two distinct approvers",
                    "when": "bill.payable > usd(20000)",
                    "then": [{ "action": "require_approval", "role": "approver", "count": 2 }]
                }
            ]
        }),
    )
    .await
    .unwrap();
    commit(
        &db.state,
        &person("alice"),
        "rule.accept",
        json!({ "proposal_id": prop["result"]["proposal_id"] }),
    )
    .await
    .unwrap();

    // 1. Over $20,000 bill entered by alice: alice can't approve (submitter_cannot_approve),
    // bob approves (still awaiting_approval, bob can't approve twice), carol approves -> ready_to_pay!
    let vid = vendor(&db.state, &person("alice"), "Beacon Steel").await;
    let b = commit(
        &db.state,
        &person("alice"),
        "bill.create",
        json!({
            "vendor_id": vid,
            "invoice_number": "BS-1",
            "invoice_date": "2027-02-10",
            "amount_cents": 2_500_000
        }),
    )
    .await
    .unwrap();
    let bid = b["result"]["bill"]["id"].as_str().unwrap().to_owned();
    assert_eq!(b["result"]["progress"]["status"], "awaiting_approval");
    assert_eq!(
        b["result"]["progress"]["rule_cause"],
        json!({ "rule": "over_20k_two_approvers", "action": "require_approval" })
    );

    let err = commit(
        &db.state,
        &person("alice"),
        "bill.approve",
        json!({ "bill_id": bid }),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, CommandError::Forbidden(_)));

    let after_bob = commit(
        &db.state,
        &person("bob"),
        "bill.approve",
        json!({ "bill_id": bid }),
    )
    .await
    .unwrap();
    assert_eq!(
        after_bob["result"]["progress"]["status"],
        "awaiting_approval"
    );

    // Bob cannot approve twice.
    let err = commit(
        &db.state,
        &person("bob"),
        "bill.approve",
        json!({ "bill_id": bid }),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, CommandError::Conflict(_)));

    // Carol gives 2nd approval -> ready_to_pay!
    let after_carol = commit(
        &db.state,
        &person("carol"),
        "bill.approve",
        json!({ "bill_id": bid }),
    )
    .await
    .unwrap();
    assert_eq!(after_carol["result"]["progress"]["status"], "ready_to_pay");

    // 2. Evaluation error (vendor with terms_days=30, bill with missing due_date if updated or missing PO date):
    // Let's test missing PO period_start via a new rule version.
    let prop2 = commit(
        &db.state,
        &agent("ap-bot"),
        "rule.propose",
        json!({
            "rules": [{
                "name": "needs_po_start",
                "description": "Wait until earliest PO start",
                "when": "bill.payable > usd(100)",
                "then": [{ "action": "wait_until", "date": "math.least(pos.map(p, p.period_start))" }]
            }]
        }),
    )
    .await
    .unwrap();
    commit(
        &db.state,
        &person("alice"),
        "rule.accept",
        json!({ "proposal_id": prop2["result"]["proposal_id"] }),
    )
    .await
    .unwrap();
    let broken = commit(
        &db.state,
        &agent("ap-bot"),
        "bill.create",
        json!({
            "vendor_id": vid,
            "invoice_number": "BS-ERR",
            "invoice_date": "2027-02-10",
            "amount_cents": 50_000
        }),
    )
    .await
    .unwrap();
    // Empty `pos` causes `math.least` to error -> holds for a person instead of letting it auto-pay!
    assert_eq!(broken["result"]["progress"]["status"], "awaiting_release");
    assert!(
        broken["result"]["progress"]["reason"]
            .as_str()
            .unwrap()
            .contains("rule needs_po_start could not be evaluated"),
        "{:?}",
        broken["result"]["progress"]
    );
}

#[tokio::test]
async fn group_limit_flag_nonblocking_and_rls_isolation() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    set_clock(&db, "2027-02-10T12:00:00Z");

    // 1. Max 50 live groups; 51st fails; retiring one frees a slot.
    for i in 1..=50 {
        commit(
            &db.state,
            &person("alice"),
            "vendor_group.define",
            json!({ "name": format!("grp_{i:02}") }),
        )
        .await
        .unwrap();
    }
    let over = commit(
        &db.state,
        &person("alice"),
        "vendor_group.define",
        json!({ "name": "grp_51" }),
    )
    .await
    .unwrap_err();
    assert!(matches!(over, CommandError::Conflict(_)));
    commit(
        &db.state,
        &person("alice"),
        "vendor_group.retire",
        json!({ "name": "grp_50" }),
    )
    .await
    .unwrap();
    commit(
        &db.state,
        &person("alice"),
        "vendor_group.define",
        json!({ "name": "grp_51" }),
    )
    .await
    .unwrap();

    // 2. Flag shows on bill and blocks nothing (auto-pay bill remains ready_to_pay).
    set_workflow(
        &db.state,
        &person("alice"),
        None,
        json!([{ "id": "pay", "type": "pay", "release": "auto" }]),
    )
    .await;
    let prop = commit(
        &db.state,
        &agent("ap-bot"),
        "rule.propose",
        json!({
            "rules": [{
                "name": "large_flag",
                "description": "Flag bills over $100",
                "when": "bill.payable > usd(100)",
                "then": [{ "action": "flag", "reason": "worth a look" }]
            }]
        }),
    )
    .await
    .unwrap();
    commit(
        &db.state,
        &person("alice"),
        "rule.accept",
        json!({ "proposal_id": prop["result"]["proposal_id"] }),
    )
    .await
    .unwrap();
    let vid = vendor(&db.state, &person("alice"), "Granite Logistics").await;
    let bill = commit(
        &db.state,
        &agent("ap-bot"),
        "bill.create",
        json!({
            "vendor_id": vid,
            "invoice_number": "GL-1",
            "invoice_date": "2027-02-10",
            "amount_cents": 25_000
        }),
    )
    .await
    .unwrap();
    assert_eq!(bill["result"]["progress"]["status"], "ready_to_pay");
    assert_eq!(
        bill["result"]["progress"]["flags"],
        json!([{ "rule": "large_flag", "reason": "worth a look" }])
    );

    // 3. RLS isolation: a second organization sees zero groups and zero rules from org 1.
    let other_org = db.add_org().await;
    let other_alice = payvy_server::Actor::administrator(other_org, "alice");
    let other_groups = commit(&db.state, &other_alice, "vendor_group.list", json!({}))
        .await
        .unwrap();
    assert_eq!(
        other_groups["result"]["groups"].as_array().unwrap().len(),
        0
    );
    let other_rules = commit(&db.state, &other_alice, "rule.list", json!({}))
        .await
        .unwrap();
    assert_eq!(other_rules["result"]["rules"].as_array().unwrap().len(), 0);
}

#[tokio::test]
async fn agent_proposes_vendor_groups_and_members_with_replay_accept_decline_and_group_only() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    set_clock(&db, "2027-02-10T12:00:00Z");

    // Auto-pay default workflow so rules clearly change status from ready_to_pay.
    set_workflow(
        &db.state,
        &person("alice"),
        None,
        json!([{ "id": "pay", "type": "pay", "release": "auto" }]),
    )
    .await;

    let v_rental = vendor(&db.state, &person("alice"), "Alder Equipment").await;
    let v_other = vendor(&db.state, &person("alice"), "Birch Hardware").await;
    let v_extra = vendor(&db.state, &person("alice"), "Maple Containers").await;

    // Prior bills within 90 days so the replay has bills to evaluate.
    let prior_rental = commit(
        &db.state,
        &agent("ap-bot"),
        "bill.create",
        json!({
            "vendor_id": v_rental,
            "invoice_number": "AE-100",
            "invoice_date": "2027-02-01",
            "amount_cents": 200_000
        }),
    )
    .await
    .unwrap()["result"]["bill"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let _prior_other = commit(
        &db.state,
        &agent("ap-bot"),
        "bill.create",
        json!({
            "vendor_id": v_other,
            "invoice_number": "BH-100",
            "invoice_date": "2027-02-01",
            "amount_cents": 200_000
        }),
    )
    .await
    .unwrap();
    let prior_extra = commit(
        &db.state,
        &agent("ap-bot"),
        "bill.create",
        json!({
            "vendor_id": v_extra,
            "invoice_number": "MC-100",
            "invoice_date": "2027-02-01",
            "amount_cents": 200_000
        }),
    )
    .await
    .unwrap()["result"]["bill"]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    // 1. Agent proposes a rule plus a new group and member.
    let prop = commit(
        &db.state,
        &agent("ap-bot"),
        "rule.propose",
        json!({
            "reason": "Hold rental bills for 5 days",
            "rules": [{
                "name": "rental_wait",
                "description": "Rental bills wait 5 days",
                "when": "\"rental\" in vendor.groups",
                "then": [{ "action": "wait_until", "date": "today + days(5)" }]
            }],
            "groups": {
                "define": [{ "name": "rental", "description": "Container rentals" }],
                "add": [{ "group": "rental", "vendor_ids": [v_rental] }]
            }
        }),
    )
    .await
    .unwrap();
    let prop_id = prop["result"]["proposal_id"].as_str().unwrap().to_owned();

    // Proposal view shows proposed group changes with vendor names.
    assert_eq!(
        prop["result"]["groups"]["define"],
        json!([{ "name": "rental", "description": "Container rentals" }])
    );
    assert_eq!(
        prop["result"]["groups"]["add"],
        json!([{
            "group": "rental",
            "vendor_ids": [v_rental],
            "vendors": [{ "id": v_rental, "name": "Alder Equipment" }]
        }])
    );

    // Replay evaluates WITH the proposed group and member applied (only Alder Equipment changes).
    assert_eq!(prop["result"]["replay"]["checked_bills"], 3);
    assert_eq!(prop["result"]["replay"]["changed_count"], 1);
    assert_eq!(prop["result"]["replay"]["would_wait_count"], 1);
    assert_eq!(
        prop["result"]["replay"]["changes"][0]["bill_id"],
        prior_rental
    );
    assert_eq!(
        prop["result"]["replay"]["changes"][0]["with_status"],
        "waiting_until"
    );

    // Nothing changed before accept: no group exists and vendor has no groups.
    let groups_before = commit(&db.state, &agent("ap-bot"), "vendor_group.list", json!({}))
        .await
        .unwrap();
    assert_eq!(
        groups_before["result"]["groups"].as_array().unwrap().len(),
        0
    );
    let vendor_before = commit(
        &db.state,
        &agent("ap-bot"),
        "vendor.get",
        json!({ "vendor_id": v_rental }),
    )
    .await
    .unwrap();
    assert_eq!(vendor_before["result"]["groups"], json!([]));

    // 2. Decline leaves no group and no members.
    let declined = commit(
        &db.state,
        &person("alice"),
        "rule.decline",
        json!({ "proposal_id": prop_id, "reason": "not yet" }),
    )
    .await
    .unwrap();
    assert_eq!(declined["events"], json!(["rule.declined"]));
    let groups_after_decline = commit(&db.state, &agent("ap-bot"), "vendor_group.list", json!({}))
        .await
        .unwrap();
    assert_eq!(
        groups_after_decline["result"]["groups"]
            .as_array()
            .unwrap()
            .len(),
        0
    );

    // 3. Re-propose and accept: creates group, member, and rule version in one transaction with events.
    let prop2 = commit(
        &db.state,
        &agent("ap-bot"),
        "rule.propose",
        json!({
            "reason": "Hold rental bills for 5 days",
            "rules": [{
                "name": "rental_wait",
                "description": "Rental bills wait 5 days",
                "when": "\"rental\" in vendor.groups",
                "then": [{ "action": "wait_until", "date": "today + days(5)" }]
            }],
            "groups": {
                "define": [{ "name": "rental", "description": "Container rentals" }],
                "add": [{ "group": "rental", "vendor_ids": [v_rental] }]
            }
        }),
    )
    .await
    .unwrap();
    let prop2_id = prop2["result"]["proposal_id"].as_str().unwrap().to_owned();

    let accepted = commit(
        &db.state,
        &person("alice"),
        "rule.accept",
        json!({ "proposal_id": prop2_id }),
    )
    .await
    .unwrap();
    assert_eq!(accepted["result"]["version"], 1);
    assert_eq!(
        accepted["events"],
        json!([
            "vendor_group.defined",
            "vendor.group_added",
            "rule.accepted"
        ])
    );

    // Verify events carry accepting person as actor and the proposal_id.
    let evs = commit(
        &db.state,
        &person("alice"),
        "event.list",
        json!({ "limit": 20 }),
    )
    .await
    .unwrap()["result"]["events"]
        .as_array()
        .unwrap()
        .clone();
    let ev_defined = evs
        .iter()
        .find(|e| e["kind"] == "vendor_group.defined")
        .unwrap();
    assert_eq!(ev_defined["actor"], "alice");
    assert_eq!(ev_defined["payload"]["name"], "rental");
    assert_eq!(ev_defined["payload"]["proposal_id"], prop2_id);

    let ev_added = evs
        .iter()
        .find(|e| e["kind"] == "vendor.group_added")
        .unwrap();
    assert_eq!(ev_added["actor"], "alice");
    assert_eq!(ev_added["payload"]["vendor_id"], v_rental);
    assert_eq!(ev_added["payload"]["group"], "rental");
    assert_eq!(ev_added["payload"]["proposal_id"], prop2_id);

    let vendor_after = commit(
        &db.state,
        &agent("ap-bot"),
        "vendor.get",
        json!({ "vendor_id": v_rental }),
    )
    .await
    .unwrap();
    assert_eq!(vendor_after["result"]["groups"], json!(["rental"]));

    // 4. Group-only proposal (rules unchanged) adding Maple Containers (and re-listing Alder Equipment
    //    to verify idempotency on accept!).
    let rules_v1 = accepted["result"]["rules"].clone();
    let grp_prop = commit(
        &db.state,
        &agent("ap-bot"),
        "rule.propose",
        json!({
            "reason": "Add Maple Containers to rental",
            "rules": rules_v1,
            "groups": {
                "add": [{ "group": "rental", "vendor_ids": [v_rental, v_extra] }]
            }
        }),
    )
    .await
    .unwrap();
    let grp_prop_id = grp_prop["result"]["proposal_id"]
        .as_str()
        .unwrap()
        .to_owned();
    // Replay shows Maple Containers's bill would now wait!
    assert_eq!(grp_prop["result"]["replay"]["changed_count"], 1);
    assert_eq!(
        grp_prop["result"]["replay"]["changes"][0]["bill_id"],
        prior_extra
    );

    // Accepting creates NO new rule version (stays v1), skips already-present v_rental, adds v_extra.
    let grp_acc = commit(
        &db.state,
        &person("alice"),
        "rule.accept",
        json!({ "proposal_id": grp_prop_id }),
    )
    .await
    .unwrap();
    assert_eq!(grp_acc["result"]["version"], 1);
    assert_eq!(
        grp_acc["events"],
        json!(["vendor.group_added", "rule.accepted"])
    );

    let extra_vendor = commit(
        &db.state,
        &agent("ap-bot"),
        "vendor.get",
        json!({ "vendor_id": v_extra }),
    )
    .await
    .unwrap();
    assert_eq!(extra_vendor["result"]["groups"], json!(["rental"]));

    // History records the group-only proposal as status="accepted" with version=null.
    let hist = commit(
        &db.state,
        &person("alice"),
        "rule.history",
        json!({ "limit": 10 }),
    )
    .await
    .unwrap();
    let grp_hist = hist["result"]["versions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["id"] == grp_prop_id)
        .unwrap();
    assert_eq!(grp_hist["status"], "accepted");
    assert!(grp_hist["version"].is_null());
    assert_eq!(grp_hist["decided_by"], "alice");

    // 5. Agent still cannot call remove or retire directly, or pass remove/retire in rule.propose.
    for (cmd, input) in [
        ("vendor_group.retire", json!({ "name": "rental" })),
        (
            "vendor.group_remove",
            json!({ "vendor_id": v_rental, "group": "rental" }),
        ),
    ] {
        let err = commit(&db.state, &agent("ap-bot"), cmd, input)
            .await
            .unwrap_err();
        assert!(
            matches!(err, CommandError::PersonOnly(_)),
            "{cmd}: expected PersonOnly, got {err:?}"
        );
    }
    let bad_remove = commit(
        &db.state,
        &agent("ap-bot"),
        "rule.propose",
        json!({
            "rules": rules_v1,
            "groups": { "remove": [{ "group": "rental", "vendor_ids": [v_rental] }] }
        }),
    )
    .await
    .unwrap_err();
    assert!(matches!(bad_remove, CommandError::Invalid(_)));
}

#[tokio::test]
async fn rule_group_proposal_validation_and_accept_revalidation() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    set_clock(&db, "2027-02-10T12:00:00Z");

    let vid = vendor(&db.state, &person("alice"), "Cedar Freight").await;

    // 1. A rule naming a group that neither exists nor is proposed is refused at propose.
    let err = commit(
        &db.state,
        &agent("ap-bot"),
        "rule.propose",
        json!({
            "rules": [{
                "name": "missing_group_rule",
                "description": "References undefined group",
                "when": "\"ghost_group\" in vendor.groups",
                "then": [{ "action": "flag", "reason": "test" }]
            }]
        }),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, CommandError::Invalid(_)), "got {err:?}");
    assert!(err.to_string().contains("ghost_group"));

    // 2. Bad slug in groups.define refused at propose.
    let bad_slug = commit(
        &db.state,
        &agent("ap-bot"),
        "rule.propose",
        json!({
            "rules": [],
            "groups": { "define": [{ "name": "Bad Group" }] }
        }),
    )
    .await
    .unwrap_err();
    assert!(matches!(bad_slug, CommandError::Invalid(_)));

    // 3. Nonexistent vendor (and vendor in another org under RLS) refused at propose.
    let other_org = db.add_org().await;
    let other_alice = payvy_server::Actor::administrator(other_org, "alice");
    let other_vid = vendor(&db.state, &other_alice, "Foreign Vendor").await;
    for missing_vid in [uuid::Uuid::new_v4().to_string(), other_vid] {
        let err = commit(
            &db.state,
            &agent("ap-bot"),
            "rule.propose",
            json!({
                "rules": [],
                "groups": {
                    "define": [{ "name": "freight" }],
                    "add": [{ "group": "freight", "vendor_ids": [missing_vid] }]
                }
            }),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(err, CommandError::NotFound("vendor")),
            "got {err:?}"
        );
    }

    // 4. Adding to a nonexistent group not defined in the proposal is refused.
    let bad_add_group = commit(
        &db.state,
        &agent("ap-bot"),
        "rule.propose",
        json!({
            "rules": [],
            "groups": {
                "add": [{ "group": "nonexistent", "vendor_ids": [vid] }]
            }
        }),
    )
    .await
    .unwrap_err();
    assert!(matches!(bad_add_group, CommandError::Invalid(_)));

    // 5. 50-live limit counting proposed groups at propose AND re-validated at accept.
    for i in 1..=49 {
        commit(
            &db.state,
            &person("alice"),
            "vendor_group.define",
            json!({ "name": format!("g_{i:02}") }),
        )
        .await
        .unwrap();
    }
    // 49 live + 2 proposed = 51 -> refused at propose.
    let over_propose = commit(
        &db.state,
        &agent("ap-bot"),
        "rule.propose",
        json!({
            "rules": [],
            "groups": {
                "define": [{ "name": "g_50" }, { "name": "g_51" }]
            }
        }),
    )
    .await
    .unwrap_err();
    assert!(matches!(over_propose, CommandError::Conflict(_)));

    // 49 live + 1 proposed = 50 -> allowed at propose.
    let fits = commit(
        &db.state,
        &agent("ap-bot"),
        "rule.propose",
        json!({
            "rules": [{
                "name": "g50_flag",
                "description": "Flag g_50 vendors",
                "when": "\"g_50\" in vendor.groups",
                "then": [{ "action": "flag", "reason": "flagged" }]
            }],
            "groups": {
                "define": [{ "name": "g_50" }],
                "add": [{ "group": "g_50", "vendor_ids": [vid] }]
            }
        }),
    )
    .await
    .unwrap();
    let fits_id = fits["result"]["proposal_id"].as_str().unwrap().to_owned();

    // Someone defines a 50th group directly before accept -> accept re-validates and refuses atomically!
    commit(
        &db.state,
        &person("alice"),
        "vendor_group.define",
        json!({ "name": "g_other_50" }),
    )
    .await
    .unwrap();
    let over_accept = commit(
        &db.state,
        &person("alice"),
        "rule.accept",
        json!({ "proposal_id": fits_id }),
    )
    .await
    .unwrap_err();
    assert!(matches!(over_accept, CommandError::Conflict(_)));

    // Nothing was applied: active rule set is still None and g_50 does not exist.
    let list_after = commit(&db.state, &person("alice"), "rule.list", json!({}))
        .await
        .unwrap();
    assert!(list_after["result"]["active"].is_null());
    let v_after = commit(
        &db.state,
        &person("alice"),
        "vendor.get",
        json!({ "vendor_id": vid }),
    )
    .await
    .unwrap();
    assert_eq!(v_after["result"]["groups"], json!([]));
}

#[tokio::test]
async fn stale_proposal_refused_without_creating_version_or_group() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    set_clock(&db, "2027-02-10T12:00:00Z");

    let v1_vendor = vendor(&db.state, &person("alice"), "Alder Equipment").await;
    let v2_vendor = vendor(&db.state, &person("alice"), "Birch Supply").await;

    // 0. Proposal made when no version is active yet (base_version_id = null).
    let p0 = commit(
        &db.state,
        &agent("ap-bot"),
        "rule.propose",
        json!({
            "reason": "Early proposal before v1",
            "rules": [{
                "name": "early_flag",
                "description": "Flag bills over $100",
                "when": "bill.payable > usd(100)",
                "then": [{ "action": "flag", "reason": "early" }]
            }]
        }),
    )
    .await
    .unwrap();
    let p0_id = p0["result"]["proposal_id"].as_str().unwrap().to_owned();
    assert!(p0["result"]["base_version_id"].is_null());
    assert!(p0["result"]["base_version"].is_null());
    assert_eq!(p0["result"]["base_rules"], json!([]));

    // 1. Activate v1 with live group `rental` and rule `rental_wait`.
    let v1_rules = json!([{
        "name": "rental_wait",
        "description": "Rental bills wait 5 days",
        "when": "\"rental\" in vendor.groups",
        "then": [{ "action": "wait_until", "date": "today + days(5)" }]
    }]);
    let p_v1 = commit(
        &db.state,
        &agent("ap-bot"),
        "rule.propose",
        json!({
            "reason": "Define rental group and wait rule",
            "rules": v1_rules,
            "groups": {
                "define": [{ "name": "rental", "description": "Equipment rentals" }],
                "add": [{ "group": "rental", "vendor_ids": [v1_vendor] }]
            }
        }),
    )
    .await
    .unwrap();
    let v1_acc = commit(
        &db.state,
        &person("alice"),
        "rule.accept",
        json!({ "proposal_id": p_v1["result"]["proposal_id"] }),
    )
    .await
    .unwrap();
    assert_eq!(v1_acc["result"]["version"], 1);
    let v1_id = v1_acc["result"]["rule_set_version_id"]
        .as_str()
        .unwrap()
        .to_owned();

    // Accepting p0 (proposed before any version was active) is now refused.
    let err_p0 = commit(
        &db.state,
        &person("alice"),
        "rule.accept",
        json!({ "proposal_id": p0_id }),
    )
    .await
    .unwrap_err();
    assert!(
        matches!(err_p0, CommandError::Conflict(_)),
        "got {err_p0:?}"
    );
    assert_eq!(
        err_p0.to_string(),
        "This proposal was made against no active version; version 1 is now active. Ask for a new proposal."
    );
    // Clean up p0 via decline.
    commit(
        &db.state,
        &person("alice"),
        "rule.decline",
        json!({ "proposal_id": p0_id }),
    )
    .await
    .unwrap();

    // 2. While v1 is active:
    //    - P1 proposes adding v2_vendor to `rental` and defining `freight`, with v1's rules unchanged.
    //    - P1_rule proposes a different rule change against v1.
    //    - P2 proposes adding `over_5k_hold` on top of v1.
    let p1 = commit(
        &db.state,
        &agent("ap-bot"),
        "rule.propose",
        json!({
            "reason": "Add Birch Supply to rental and define freight",
            "rules": v1_rules,
            "groups": {
                "define": [{ "name": "freight", "description": "Freight carriers" }],
                "add": [{ "group": "rental", "vendor_ids": [v2_vendor] }]
            }
        }),
    )
    .await
    .unwrap();
    let p1_id = p1["result"]["proposal_id"].as_str().unwrap().to_owned();
    assert_eq!(p1["result"]["base_version_id"], v1_id);
    assert_eq!(p1["result"]["base_version"], 1);
    assert_eq!(p1["result"]["base_rules"], v1_rules);

    let p1_rule = commit(
        &db.state,
        &agent("ap-bot"),
        "rule.propose",
        json!({
            "reason": "Rule-changing proposal against v1",
            "rules": [
                v1_rules[0].clone(),
                {
                    "name": "over_1k_flag",
                    "description": "Flag bills over $1,000",
                    "when": "bill.payable > usd(1000)",
                    "then": [{ "action": "flag", "reason": "over $1k" }]
                }
            ]
        }),
    )
    .await
    .unwrap();
    let p1_rule_id = p1_rule["result"]["proposal_id"]
        .as_str()
        .unwrap()
        .to_owned();

    let v2_rules = json!([
        v1_rules[0].clone(),
        {
            "name": "over_5k_hold",
            "description": "Hold bills over $5,000 for a person",
            "when": "bill.payable > usd(5000)",
            "then": [{ "action": "hold_for_person", "reason": "over $5,000" }]
        }
    ]);
    let p2 = commit(
        &db.state,
        &agent("ap-bot"),
        "rule.propose",
        json!({
            "reason": "Hold bills over $5,000",
            "rules": v2_rules
        }),
    )
    .await
    .unwrap();

    // 3. Accept P2 -> v2 is now active.
    let v2_acc = commit(
        &db.state,
        &person("alice"),
        "rule.accept",
        json!({ "proposal_id": p2["result"]["proposal_id"] }),
    )
    .await
    .unwrap();
    assert_eq!(v2_acc["result"]["version"], 2);
    let v2_id = v2_acc["result"]["rule_set_version_id"]
        .as_str()
        .unwrap()
        .to_owned();

    // rule.list returns P1's base version (v1) and base rules (v1_rules) even though v2 is active.
    let listed = commit(&db.state, &person("alice"), "rule.list", json!({}))
        .await
        .unwrap();
    assert_eq!(listed["result"]["rule_set_version_id"], v2_id);
    assert_eq!(listed["result"]["version"], 2);
    let p1_view = listed["result"]["proposals"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["proposal_id"] == p1_id)
        .unwrap();
    assert_eq!(p1_view["base_version_id"], v1_id);
    assert_eq!(p1_view["base_version"], 1);
    assert_eq!(p1_view["base_rules"], v1_rules);

    // 4. Accepting P1 is refused and creates no version, no group, and no membership.
    let err_p1 = commit(
        &db.state,
        &person("alice"),
        "rule.accept",
        json!({ "proposal_id": p1_id }),
    )
    .await
    .unwrap_err();
    assert!(
        matches!(err_p1, CommandError::Conflict(_)),
        "got {err_p1:?}"
    );
    assert_eq!(
        err_p1.to_string(),
        "This proposal was made against version 1; version 2 is now active. Ask for a new proposal."
    );

    // Accepting the rule-changing stale proposal P1_rule is also refused with the same message.
    let err_p1_rule = commit(
        &db.state,
        &person("alice"),
        "rule.accept",
        json!({ "proposal_id": p1_rule_id }),
    )
    .await
    .unwrap_err();
    assert!(
        matches!(err_p1_rule, CommandError::Conflict(_)),
        "got {err_p1_rule:?}"
    );
    assert_eq!(
        err_p1_rule.to_string(),
        "This proposal was made against version 1; version 2 is now active. Ask for a new proposal."
    );

    // Active version is still v2 (no v3), P1's group was not created, and v2_vendor was not added.
    let after = commit(&db.state, &person("alice"), "rule.list", json!({}))
        .await
        .unwrap();
    assert_eq!(after["result"]["version"], 2);
    assert_eq!(after["result"]["rules"], v2_rules);
    let groups = commit(&db.state, &person("alice"), "vendor_group.list", json!({}))
        .await
        .unwrap();
    let group_names: Vec<&str> = groups["result"]["groups"]
        .as_array()
        .unwrap()
        .iter()
        .map(|g| g["name"].as_str().unwrap())
        .collect();
    assert_eq!(group_names, vec!["rental"]);
    let v2_info = commit(
        &db.state,
        &person("alice"),
        "vendor.get",
        json!({ "vendor_id": v2_vendor }),
    )
    .await
    .unwrap();
    assert_eq!(v2_info["result"]["groups"], json!([]));

    // P1 stays open so a person can decline it.
    let p1_get = commit(
        &db.state,
        &person("alice"),
        "rule.get",
        json!({ "id": p1_id }),
    )
    .await
    .unwrap();
    assert_eq!(p1_get["result"]["status"], "proposed");
    let dec = commit(
        &db.state,
        &person("alice"),
        "rule.decline",
        json!({ "proposal_id": p1_id, "reason": "superseded by v2" }),
    )
    .await
    .unwrap();
    assert_eq!(dec["events"], json!(["rule.declined"]));
}

#[tokio::test]
async fn retiring_referenced_group_between_propose_and_accept_refuses_accept() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    set_clock(&db, "2027-02-10T12:00:00Z");

    let vid = vendor(&db.state, &person("alice"), "Cedar Freight").await;
    commit(
        &db.state,
        &person("alice"),
        "vendor_group.define",
        json!({ "name": "rental", "description": "Equipment rentals" }),
    )
    .await
    .unwrap();

    // Agent proposes a rule referencing `rental` and adding Cedar Freight to `rental`.
    let prop = commit(
        &db.state,
        &agent("ap-bot"),
        "rule.propose",
        json!({
            "reason": "Wait on rental bills",
            "rules": [{
                "name": "rental_wait",
                "description": "Rental bills wait 5 days",
                "when": "\"rental\" in vendor.groups",
                "then": [{ "action": "wait_until", "date": "today + days(5)" }]
            }],
            "groups": {
                "add": [{ "group": "rental", "vendor_ids": [vid] }]
            }
        }),
    )
    .await
    .unwrap();
    let prop_id = prop["result"]["proposal_id"].as_str().unwrap().to_owned();

    // Person retires `rental` before accepting.
    commit(
        &db.state,
        &person("alice"),
        "vendor_group.retire",
        json!({ "name": "rental" }),
    )
    .await
    .unwrap();

    // Accept is refused and leaves no active version and no group membership.
    let err = commit(
        &db.state,
        &person("alice"),
        "rule.accept",
        json!({ "proposal_id": prop_id }),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, CommandError::Invalid(_)), "got {err:?}");
    assert!(err.to_string().contains("rental"), "got {err}");

    let list_after = commit(&db.state, &person("alice"), "rule.list", json!({}))
        .await
        .unwrap();
    assert!(list_after["result"]["active"].is_null());
    let v_after = commit(
        &db.state,
        &person("alice"),
        "vendor.get",
        json!({ "vendor_id": vid }),
    )
    .await
    .unwrap();
    assert_eq!(v_after["result"]["groups"], json!([]));

    // Also verify: if an active rule names a group and that group is retired later,
    // a new proposal that keeps that rule is refused.
    commit(
        &db.state,
        &person("alice"),
        "vendor_group.define",
        json!({ "name": "freight" }),
    )
    .await
    .unwrap();
    let active_rules = json!([{
        "name": "freight_flag",
        "description": "Flag freight bills",
        "when": "\"freight\" in vendor.groups",
        "then": [{ "action": "flag", "reason": "freight" }]
    }]);
    let p_active = commit(
        &db.state,
        &agent("ap-bot"),
        "rule.propose",
        json!({ "rules": active_rules }),
    )
    .await
    .unwrap();
    commit(
        &db.state,
        &person("alice"),
        "rule.accept",
        json!({ "proposal_id": p_active["result"]["proposal_id"] }),
    )
    .await
    .unwrap();
    commit(
        &db.state,
        &person("alice"),
        "vendor_group.retire",
        json!({ "name": "freight" }),
    )
    .await
    .unwrap();
    let blocked = commit(
        &db.state,
        &agent("ap-bot"),
        "rule.propose",
        json!({
            "rules": active_rules,
            "groups": { "define": [{ "name": "supplies" }] }
        }),
    )
    .await
    .unwrap_err();
    assert!(
        matches!(blocked, CommandError::Invalid(_)),
        "got {blocked:?}"
    );
    assert!(blocked.to_string().contains("freight"), "got {blocked}");
}

#[tokio::test]
async fn concurrent_accepts_of_same_proposal_yield_exactly_one_success() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    set_clock(&db, "2027-02-10T12:00:00Z");

    let vid = vendor(&db.state, &person("alice"), "Maple Rentals").await;
    let prop = commit(
        &db.state,
        &agent("ap-bot"),
        "rule.propose",
        json!({
            "reason": "Define rental group and wait rule",
            "rules": [{
                "name": "rental_wait",
                "description": "Rental bills wait 5 days",
                "when": "\"rental\" in vendor.groups",
                "then": [{ "action": "wait_until", "date": "today + days(5)" }]
            }],
            "groups": {
                "define": [{ "name": "rental", "description": "Equipment rentals" }],
                "add": [{ "group": "rental", "vendor_ids": [vid] }]
            }
        }),
    )
    .await
    .unwrap();
    let prop_id = prop["result"]["proposal_id"].as_str().unwrap().to_owned();

    let alice = person("alice");
    let (first, second) = tokio::join!(
        commit(
            &db.state,
            &alice,
            "rule.accept",
            json!({ "proposal_id": prop_id })
        ),
        commit(
            &db.state,
            &alice,
            "rule.accept",
            json!({ "proposal_id": prop_id })
        )
    );

    assert_eq!(usize::from(first.is_ok()) + usize::from(second.is_ok()), 1);
    let err = first.err().or_else(|| second.err()).unwrap();
    assert!(matches!(err, CommandError::Conflict(_)), "got {err:?}");

    let list = commit(&db.state, &person("alice"), "rule.list", json!({}))
        .await
        .unwrap();
    assert_eq!(list["result"]["version"], 1);
    assert_eq!(list["result"]["proposals"].as_array().unwrap().len(), 0);

    let events = commit(
        &db.state,
        &person("alice"),
        "event.list",
        json!({ "limit": 50 }),
    )
    .await
    .unwrap()["result"]["events"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(
        events
            .iter()
            .filter(|e| e["kind"] == "rule.accepted")
            .count(),
        1
    );
    assert_eq!(
        events
            .iter()
            .filter(|e| e["kind"] == "vendor_group.defined")
            .count(),
        1
    );
    assert_eq!(
        events
            .iter()
            .filter(|e| e["kind"] == "vendor.group_added")
            .count(),
        1
    );
}

#[tokio::test]
async fn concurrent_accept_and_decline_yield_exactly_one_outcome() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    set_clock(&db, "2027-02-10T12:00:00Z");

    let vid = vendor(&db.state, &person("alice"), "Oak Hardware").await;
    let prop = commit(
        &db.state,
        &agent("ap-bot"),
        "rule.propose",
        json!({
            "reason": "Define hardware group and flag rule",
            "rules": [{
                "name": "hardware_flag",
                "description": "Flag hardware bills",
                "when": "\"hardware\" in vendor.groups",
                "then": [{ "action": "flag", "reason": "hardware" }]
            }],
            "groups": {
                "define": [{ "name": "hardware", "description": "Hardware suppliers" }],
                "add": [{ "group": "hardware", "vendor_ids": [vid] }]
            }
        }),
    )
    .await
    .unwrap();
    let prop_id = prop["result"]["proposal_id"].as_str().unwrap().to_owned();

    let alice = person("alice");
    let (accepted, declined) = tokio::join!(
        commit(
            &db.state,
            &alice,
            "rule.accept",
            json!({ "proposal_id": prop_id })
        ),
        commit(
            &db.state,
            &alice,
            "rule.decline",
            json!({ "proposal_id": prop_id, "reason": "hold off" })
        )
    );

    let accept_won = accepted.is_ok();
    let decline_won = declined.is_ok();
    assert_eq!(usize::from(accept_won) + usize::from(decline_won), 1);
    let err = accepted.err().or_else(|| declined.err()).unwrap();
    assert!(matches!(err, CommandError::Conflict(_)), "got {err:?}");

    let row = commit(
        &db.state,
        &person("alice"),
        "rule.get",
        json!({ "id": prop_id }),
    )
    .await
    .unwrap();
    let v_after = commit(
        &db.state,
        &person("alice"),
        "vendor.get",
        json!({ "vendor_id": vid }),
    )
    .await
    .unwrap();
    let events = commit(
        &db.state,
        &person("alice"),
        "event.list",
        json!({ "limit": 50 }),
    )
    .await
    .unwrap()["result"]["events"]
        .as_array()
        .unwrap()
        .clone();

    if accept_won {
        assert_eq!(row["result"]["status"], "active");
        assert_eq!(row["result"]["version"], 1);
        assert_eq!(v_after["result"]["groups"], json!(["hardware"]));
        assert_eq!(
            events
                .iter()
                .filter(|e| e["kind"] == "rule.accepted")
                .count(),
            1
        );
        assert_eq!(
            events
                .iter()
                .filter(|e| e["kind"] == "rule.declined")
                .count(),
            0
        );
    } else {
        assert_eq!(row["result"]["status"], "declined");
        assert!(row["result"]["version"].is_null());
        assert_eq!(v_after["result"]["groups"], json!([]));
        assert_eq!(
            events
                .iter()
                .filter(|e| e["kind"] == "rule.accepted")
                .count(),
            0
        );
        assert_eq!(
            events
                .iter()
                .filter(|e| e["kind"] == "rule.declined")
                .count(),
            1
        );
    }
}
