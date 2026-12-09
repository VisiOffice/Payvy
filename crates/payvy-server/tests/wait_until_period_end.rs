//! Server integration tests for the `wait_until` (`po_period_end`) workflow
//! step: held with date, moving the test clock without running any command,
//! payment worker with fake bank before vs after, releasing an allocation,
//! multiple POs / missing period_end, and pinned older workflow versions.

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
use common::{TestDb, agent, commit, confirm, person, set_workflow, status, vendor};

const TOKEN: &str = "secret-token:mercury_sandbox_good";
const CHECKING: &str = "acc-checking";
const RECIPIENT: &str = "rcp-period";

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
            { "id": CHECKING, "name": "Ops Checking ••1234", "status": "active", "type": "mercury",
              "kind": "checking", "availableBalance": 52000.5, "canSendRealTimePayments": true }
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
            "name": "Period Vendor",
            "status": "active",
            "emails": ["ar@period.example"],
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
    let id = format!("txn-{}", posts.len());
    (
        StatusCode::OK,
        Json(json!({
            "id": id,
            "status": "pending",
            "amount": body["amount"],
            "counterpartyId": body["recipientId"],
            "counterpartyName": "Period Vendor",
            "createdAt": "2027-01-20T00:00:00Z",
            "estimatedDeliveryDate": "2027-01-22T00:00:00Z"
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
        sealer: Sealer::from_hex(&"5a".repeat(32)).unwrap(),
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
        &person("robert"),
        "bank.connect",
        json!({ "provider": "mercury", "token": TOKEN, "mode": "direct", "account_id": CHECKING }),
    )
    .await
    .unwrap();
    commit(
        &db.state,
        &person("robert"),
        "po.configure",
        json!({ "enabled": true }),
    )
    .await
    .unwrap();
    Some((db, fake))
}

fn set_clock(db: &TestDb, iso: &str) {
    *db.clock.lock().unwrap() = iso.parse::<DateTime<Utc>>().unwrap();
}

async fn add_robert(db: &TestDb) {
    let r = commit(
        &db.state,
        &person("robert"),
        "person.add",
        json!({ "email": "robert@example.com", "name": "Robert", "actor": "robert", "roles": ["admin"] }),
    )
    .await;
    if let Err(e) = r {
        assert!(matches!(e, CommandError::Conflict(_)), "{e}");
    }
}

async fn active_po(
    db: &TestDb,
    vendor_id: &str,
    po_number: &str,
    period_start: Option<&str>,
    period_end: Option<&str>,
    cents: i64,
) -> String {
    add_robert(db).await;
    let robert = person("robert");
    let mut input = json!({
        "vendor_id": vendor_id,
        "po_number": po_number,
        "owner": "robert",
        "authorized_cents": cents,
    });
    if let Some(s) = period_start {
        input["period_start"] = json!(s);
    }
    if let Some(e) = period_end {
        input["period_end"] = json!(e);
    }
    let po = commit(&db.state, &robert, "po.create", input)
        .await
        .unwrap();
    let po_id = po["result"]["id"].as_str().unwrap().to_owned();
    commit(&db.state, &robert, "po.activate", json!({ "po_id": po_id }))
        .await
        .unwrap();
    po_id
}

async fn setup_payee(db: &TestDb, vendor_id: &str) {
    let p = commit(
        &db.state,
        &agent("claude-ap"),
        "vendor.propose_payee",
        json!({ "vendor_id": vendor_id, "recipient_id": RECIPIENT, "method": "ach" }),
    )
    .await
    .unwrap();
    let proposal_id = p["result"]["proposal"]["id"].as_str().unwrap().to_owned();
    commit(
        &db.state,
        &person("robert"),
        "vendor.accept_payee",
        json!({ "proposal_id": proposal_id }),
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn bill_waits_until_period_end_then_auto_pays_when_clock_moves() {
    let Some((db, fake)) = db_with_bank().await else {
        return;
    };
    set_clock(&db, "2026-12-20T12:00:00Z");
    let robert = person("robert");
    let v = vendor(&db.state, &robert, "Period Rentals").await;
    setup_payee(&db, &v).await;
    set_workflow(
        &db.state,
        &robert,
        Some(&v),
        json!([
            { "id": "period", "type": "wait_until", "what": "po_period_end", "days_after": 0 },
            { "id": "pay", "type": "pay", "release": "auto" }
        ]),
    )
    .await;

    active_po(
        &db,
        &v,
        "PO-DEC",
        Some("2026-12-01"),
        Some("2026-12-27"),
        100_000,
    )
    .await;

    // Create a bill matching PO-DEC via po_number so it auto-allocates.
    let created = commit(
        &db.state,
        &robert,
        "bill.create",
        json!({
            "vendor_id": v,
            "invoice_number": "INV-DEC-1",
            "invoice_date": "2026-12-15",
            "amount_cents": 25_000,
            "po_number": "PO-DEC"
        }),
    )
    .await
    .unwrap();
    let bill_id = created["result"]["bill"]["id"].as_str().unwrap().to_owned();

    // Before period end (Dec 20): held with the date Dec 28, not in Waiting on you,
    // cannot be manually released, and payment worker does not pay it.
    let before = commit(
        &db.state,
        &robert,
        "bill.get",
        json!({ "bill_id": bill_id }),
    )
    .await
    .unwrap();
    assert_eq!(before["result"]["progress"]["status"], "waiting_until");
    assert_eq!(before["result"]["progress"]["until"], "2026-12-28");
    assert_eq!(
        before["result"]["progress"]["reason"],
        "waiting until 2026-12-28, after the period ends"
    );

    // Mirrors wait_for: not in Waiting on you (`inbox.get` / `mine: true`), and `bill.release` refused.
    let inbox = commit(&db.state, &robert, "inbox.get", json!({}))
        .await
        .unwrap();
    assert!(
        !inbox["result"]["bills"]
            .as_array()
            .unwrap()
            .iter()
            .any(|b| b["bill"]["id"] == bill_id)
    );
    let release_err = confirm(
        &db.state,
        &robert,
        "bill.release",
        json!({ "bill_id": bill_id, "pay_elsewhere": true }),
    )
    .await
    .unwrap_err();
    assert!(
        matches!(release_err, CommandError::Conflict(ref m) if m.contains("waiting_until")),
        "{release_err}"
    );

    // Payment worker before period end: sends nothing.
    assert_eq!(payment_worker::auto_pay(&db.state).await.unwrap(), 0);
    assert!(fake.posts.lock().unwrap().is_empty());

    // On the period end itself (Dec 27 23:59 UTC): still waiting, worker sends nothing.
    set_clock(&db, "2026-12-27T23:59:00Z");
    assert_eq!(status(&db.state, &robert, &bill_id).await, "waiting_until");
    assert_eq!(payment_worker::auto_pay(&db.state).await.unwrap(), 0);
    assert!(fake.posts.lock().unwrap().is_empty());

    // Move the clock past period end (Dec 28 00:01 UTC): ready with NO command run!
    set_clock(&db, "2026-12-28T00:01:00Z");
    assert_eq!(status(&db.state, &robert, &bill_id).await, "ready_to_pay");

    // The bill keeps its workflow but uses the live zone. December 28 in UTC
    // is still the 27th in Los Angeles.
    set_clock(&db, "2026-12-28T02:00:00Z");
    assert_eq!(status(&db.state, &robert, &bill_id).await, "ready_to_pay");
    commit(
        &db.state,
        &robert,
        "org.set_time_zone",
        json!({"time_zone":"America/Los_Angeles"}),
    )
    .await
    .unwrap();
    assert_eq!(status(&db.state, &robert, &bill_id).await, "waiting_until");
    assert_eq!(payment_worker::auto_pay(&db.state).await.unwrap(), 0);
    assert!(fake.posts.lock().unwrap().is_empty());

    let direct = commit(
        &db.state,
        &agent("workflow"),
        "bill.auto_pay",
        json!({"bill_id":bill_id}),
    )
    .await;
    assert!(matches!(direct, Err(CommandError::Conflict(ref m)) if m.contains("waiting_until")));
    assert!(fake.posts.lock().unwrap().is_empty());

    // A second invoice needs a person's release at the same boundary.
    set_workflow(
        &db.state,
        &robert,
        Some(&v),
        json!([
            {"id":"period","type":"wait_until","what":"po_period_end"},
            {"id":"pay","type":"pay","release":"manual"}
        ]),
    )
    .await;
    let manual = commit(
        &db.state,
        &robert,
        "bill.create",
        json!({
            "vendor_id":v, "invoice_number":"INV-DEC-2", "invoice_date":"2026-12-15",
            "amount_cents":15000, "po_number":"PO-DEC"
        }),
    )
    .await
    .unwrap()["result"]["bill"]["id"]
        .clone();
    let release = json!({"bill_id": manual, "pay_elsewhere":true});
    let err = confirm(&db.state, &robert, "bill.release", release.clone())
        .await
        .unwrap_err();
    assert!(
        matches!(err, CommandError::Conflict(ref m) if m.contains("waiting_until")),
        "{err}"
    );

    set_clock(&db, "2026-12-28T08:30:00Z");
    assert_eq!(status(&db.state, &robert, &bill_id).await, "ready_to_pay");
    confirm(&db.state, &robert, "bill.release", release)
        .await
        .unwrap();

    // Verify bill.list filter `status: "ready_to_pay"` finds it immediately.
    let listed = commit(
        &db.state,
        &robert,
        "bill.list",
        json!({ "status": "ready_to_pay" }),
    )
    .await
    .unwrap();
    assert!(
        listed["result"]["bills"]
            .as_array()
            .unwrap()
            .iter()
            .any(|b| b["bill"]["id"] == bill_id)
    );

    // Payment worker now pays it through the fake bank!
    assert_eq!(payment_worker::auto_pay(&db.state).await.unwrap(), 1);
    assert_eq!(fake.posts.lock().unwrap().len(), 1);
    assert_eq!(status(&db.state, &robert, &bill_id).await, "released");

    db.drop().await;
}

#[tokio::test]
async fn releasing_allocation_returns_to_not_matched_and_missing_period_end_names_po() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    set_clock(&db, "2026-12-20T12:00:00Z");
    let robert = person("robert");
    commit(
        &db.state,
        &robert,
        "po.configure",
        json!({ "enabled": true }),
    )
    .await
    .unwrap();
    let v = vendor(&db.state, &robert, "Container Co").await;
    set_workflow(
        &db.state,
        &robert,
        Some(&v),
        json!([
            { "id": "period", "type": "wait_until", "what": "po_period_end", "days_after": 3 },
            { "id": "pay", "type": "pay", "release": "manual" }
        ]),
    )
    .await;

    let po_with_end = active_po(
        &db,
        &v,
        "PO-TIMED",
        Some("2026-12-01"),
        Some("2026-12-20"),
        100_000,
    )
    .await;
    let po_no_end = active_po(&db, &v, "PO-OPEN", None, None, 100_000).await;

    // Bill with no allocation: "not matched to a purchase order".
    let created = commit(
        &db.state,
        &robert,
        "bill.create",
        json!({
            "vendor_id": v,
            "invoice_number": "INV-UNMATCHED",
            "invoice_date": "2026-12-15",
            "amount_cents": 20_000
        }),
    )
    .await
    .unwrap();
    let bill_id = created["result"]["bill"]["id"].as_str().unwrap().to_owned();

    let got = commit(
        &db.state,
        &robert,
        "bill.get",
        json!({ "bill_id": bill_id }),
    )
    .await
    .unwrap();
    assert_eq!(got["result"]["progress"]["status"], "waiting_until");
    assert_eq!(
        got["result"]["progress"]["reason"],
        "not matched to a purchase order"
    );

    // Allocate half to PO-TIMED (period_end 2026-12-20, days_after 3 -> ready 2026-12-24).
    let applied = confirm(
        &db.state,
        &robert,
        "po.match_apply",
        json!({
            "bill_id": bill_id,
            "allocations": [{ "po_id": po_with_end, "amount_cents": 10_000 }]
        }),
    )
    .await
    .unwrap();
    let alloc_id = applied["result"]["allocations"][0]["allocation_id"]
        .as_str()
        .unwrap()
        .to_owned();

    let got = commit(
        &db.state,
        &robert,
        "bill.get",
        json!({ "bill_id": bill_id }),
    )
    .await
    .unwrap();
    assert_eq!(got["result"]["progress"]["until"], "2026-12-24");

    // Also allocate to PO-OPEN (no period_end): names PO-OPEN!
    let applied2 = confirm(
        &db.state,
        &robert,
        "po.match_apply",
        json!({
            "bill_id": bill_id,
            "allocations": [{ "po_id": po_no_end, "amount_cents": 10_000 }]
        }),
    )
    .await
    .unwrap();
    let alloc2_id = applied2["result"]["allocations"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["po_id"] == po_no_end)
        .unwrap()["allocation_id"]
        .as_str()
        .unwrap()
        .to_owned();

    set_clock(&db, "2026-12-25T12:00:00Z");
    let got = commit(
        &db.state,
        &robert,
        "bill.get",
        json!({ "bill_id": bill_id }),
    )
    .await
    .unwrap();
    assert_eq!(got["result"]["progress"]["status"], "waiting_until");
    assert_eq!(
        got["result"]["progress"]["reason"],
        "PO PO-OPEN has no period end"
    );

    // Reverse PO-OPEN allocation -> now only PO-TIMED remains, and Dec 25 > Dec 23 -> awaiting_release!
    commit(
        &db.state,
        &robert,
        "po.allocation_reverse",
        json!({ "allocation_id": alloc2_id, "reason": "wrong PO" }),
    )
    .await
    .unwrap();
    assert_eq!(
        status(&db.state, &robert, &bill_id).await,
        "awaiting_release"
    );

    // Reverse the remaining PO-TIMED allocation -> goes right back to "not matched to a purchase order"!
    commit(
        &db.state,
        &robert,
        "po.allocation_reverse",
        json!({ "allocation_id": alloc_id, "reason": "unmatch" }),
    )
    .await
    .unwrap();
    let got = commit(
        &db.state,
        &robert,
        "bill.get",
        json!({ "bill_id": bill_id }),
    )
    .await
    .unwrap();
    assert_eq!(got["result"]["progress"]["status"], "waiting_until");
    assert_eq!(
        got["result"]["progress"]["reason"],
        "not matched to a purchase order"
    );

    db.drop().await;
}

#[tokio::test]
async fn in_flight_bill_on_older_workflow_is_unaffected_when_wait_until_is_added() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    set_clock(&db, "2026-12-20T12:00:00Z");
    let robert = person("robert");
    let v = vendor(&db.state, &robert, "Pinned Workflow Vendor").await;

    // Bill arrives under the starting workflow (pay manual, no wait_until).
    let old_bill = commit(
        &db.state,
        &robert,
        "bill.create",
        json!({
            "vendor_id": v,
            "invoice_number": "INV-OLD",
            "invoice_date": "2026-12-15",
            "amount_cents": 15_000
        }),
    )
    .await
    .unwrap()["result"]["bill"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(
        status(&db.state, &robert, &old_bill).await,
        "awaiting_release"
    );

    // Vendor's workflow now gains `wait_until`.
    set_workflow(
        &db.state,
        &robert,
        Some(&v),
        json!([
            { "id": "period", "type": "wait_until", "what": "po_period_end" },
            { "id": "pay", "type": "pay", "release": "manual" }
        ]),
    )
    .await;

    // Old bill stays awaiting_release (pinned its older workflow).
    assert_eq!(
        status(&db.state, &robert, &old_bill).await,
        "awaiting_release"
    );

    // New bill picks up the new workflow and waits!
    let new_bill = commit(
        &db.state,
        &robert,
        "bill.create",
        json!({
            "vendor_id": v,
            "invoice_number": "INV-NEW",
            "invoice_date": "2026-12-16",
            "amount_cents": 15_000
        }),
    )
    .await
    .unwrap()["result"]["bill"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(status(&db.state, &robert, &new_bill).await, "waiting_until");

    db.drop().await;
}
