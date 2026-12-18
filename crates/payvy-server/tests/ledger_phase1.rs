//! Phase 1 of the Allied cutover on the Payvy side: connecting VisiBooks
//! per company (sealed key, origin, post_when), and the automatic posts
//! the timing setting drives. The ledger is the fake; the VisiBooks
//! adapter's own endpoints are covered in payvy-ledger's tests.

use payvy_ledger::FakeLedger;
use payvy_server::auth::Auth;
use payvy_server::commands::CommandError;
use payvy_server::mailer::Mailer;
use payvy_server::{Bank, secrets::Sealer};
use payvy_store::{self as store, DEFAULT_ORG};
use serde_json::json;
use std::sync::{Arc, Mutex};
use uuid::Uuid;

mod common;
#[path = "common/ledger.rs"]
mod ledger_fixture;
use common::{TestDb, agent, commit, confirm, person};

fn with_fake(db: &TestDb) -> (payvy_server::AppState, FakeLedger) {
    let fake = FakeLedger::new();
    let sealer = Sealer::from_hex(&"5a".repeat(32)).unwrap();
    let state = db
        .state
        .clone()
        .with_bank(Bank {
            sealer,
            ramp: None,
            mercury_production: "https://mercury.invalid".into(),
            mercury_sandbox: "http://127.0.0.1:9".into(),
            rho_production: "https://rho.invalid".into(),
            rho_sandbox: "http://127.0.0.1:9".into(),
            airwallex: payvy_server::AirwallexConfig::default(),
            webhook_base: None,
            outbound_ips: Vec::new(),
        })
        .with_ledger(fake.clone())
        .with_auth(Auth::new(
            "https://app.payvy.example",
            Mailer::Memory(Arc::new(Mutex::new(Vec::new()))),
        ));
    (state, fake)
}

/// A connected ledger over the fake adapter, with a vendor and its
/// external id and one expense account in the mirror.
async fn connected(db: &TestDb, state: &payvy_server::AppState, post_when: &str) -> Uuid {
    let vendor = commit(
        state,
        &person("ada"),
        "vendor.create",
        json!({ "name": "Acme" }),
    )
    .await
    .unwrap()["result"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let vendor_id = Uuid::parse_str(&vendor).unwrap();
    ledger_fixture::connect(db, state, vendor_id, post_when).await;
    vendor_id
}

async fn invoice(state: &payvy_server::AppState, vendor: Uuid, number: &str) -> Uuid {
    let created = commit(
        state,
        &person("ada"),
        "bill.create",
        json!({ "vendor_id": vendor, "invoice_number": number,
                "invoice_date": "2027-01-15", "amount_cents": 10_000 }),
    )
    .await
    .unwrap();
    Uuid::parse_str(created["result"]["bill"]["id"].as_str().unwrap()).unwrap()
}

#[tokio::test]
async fn connect_seals_the_key_and_configure_changes_how_it_posts() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let (state, _fake) = with_fake(&db);
    // Agents never connect a ledger.
    let e = commit(
        &state,
        &agent("claude-ap"),
        "ledger.connect",
        json!({ "origin": "https://books.example.test", "entity": "42", "api_key": "vk_live_secret" }),
    )
    .await
    .unwrap_err();
    assert!(matches!(e, CommandError::PersonOnly(_)), "{e}");

    let connected = confirm(
        &state,
        &person("ada"),
        "ledger.connect",
        json!({ "origin": "https://books.example.test", "entity": "42", "api_key": "vk_live_secret", "post_when": "payment" }),
    )
    .await
    .unwrap();
    let text = serde_json::to_string(&connected).unwrap();
    assert!(
        !text.contains("vk_live_secret"),
        "the key never comes back: {text}"
    );
    assert_eq!(connected["result"]["connected"], true);
    assert_eq!(connected["result"]["post_when"], "payment");
    assert_eq!(connected["result"]["origin"], "https://books.example.test");

    // The stored token is sealed, and reconnecting keeps one connection.
    let mut tx = state.store.begin(DEFAULT_ORG).await.unwrap();
    let row = store::active_ledger_connection(&mut tx)
        .await
        .unwrap()
        .unwrap();
    assert!(!row.token_sealed.windows(13).any(|w| w == b"vk_live_secret"));
    let first_id = row.id;
    tx.rollback().await.unwrap();
    // Rotating the key on the same entity and origin keeps the connection.
    confirm(
        &state,
        &person("ada"),
        "ledger.connect",
        json!({ "origin": "https://books.example.test", "entity": "42", "api_key": "vk_live_secret2" }),
    )
    .await
    .unwrap();
    let mut tx = state.store.begin(DEFAULT_ORG).await.unwrap();
    assert_eq!(
        store::active_ledger_connection(&mut tx)
            .await
            .unwrap()
            .unwrap()
            .id,
        first_id
    );
    tx.rollback().await.unwrap();
    // A different entity is a different set of books: a new connection,
    // and the old one's links do not carry over.
    confirm(
        &state,
        &person("ada"),
        "ledger.connect",
        json!({ "origin": "https://books.example.test", "entity": "43", "api_key": "vk_live_secret2" }),
    )
    .await
    .unwrap();
    let settings = commit(&state, &agent("claude-ap"), "ledger.settings", json!({}))
        .await
        .unwrap();
    assert_eq!(settings["result"]["entity"], "43");
    let mut tx = state.store.begin(DEFAULT_ORG).await.unwrap();
    assert_ne!(
        store::active_ledger_connection(&mut tx)
            .await
            .unwrap()
            .unwrap()
            .id,
        first_id
    );
    tx.rollback().await.unwrap();

    // Configure is confirmed (it carries how money is recorded), and
    // asking for what is already set is refused.
    let e = commit(
        &state,
        &person("ada"),
        "ledger.configure",
        json!({ "post_when": "payment" }),
    )
    .await
    .unwrap_err();
    assert!(matches!(e, CommandError::NeedsConfirmation(_)), "{e}");
    confirm(
        &state,
        &person("ada"),
        "ledger.configure",
        json!({ "post_when": "payment" }),
    )
    .await
    .unwrap();
    let e = confirm(
        &state,
        &person("ada"),
        "ledger.configure",
        json!({ "post_when": "payment" }),
    )
    .await
    .unwrap_err();
    assert!(matches!(e, CommandError::Conflict(_)), "{e}");
    db.drop().await;
}

#[tokio::test]
async fn approval_mode_posts_when_the_last_approval_lands() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let (state, fake) = with_fake(&db);
    let vendor = connected(&db, &state, "approval").await;
    common::set_workflow(
        &state,
        &person("ada"),
        Some(&vendor.to_string()),
        json!([
            { "id": "one", "type": "approve", "approvers": ["ada"] },
            { "id": "two", "type": "approve", "approvers": ["sam"] },
            { "id": "pay", "type": "pay", "release": "manual" }]),
    )
    .await;
    let bill = invoice(&state, vendor, "LP-1").await;
    commit(
        &state,
        &person("ada"),
        "bill.approve",
        json!({ "bill_id": bill }),
    )
    .await
    .unwrap();
    assert!(
        fake.calls().is_empty(),
        "not yet approved: {:?}",
        fake.calls()
    );
    commit(
        &state,
        &person("sam"),
        "bill.approve",
        json!({ "bill_id": bill }),
    )
    .await
    .unwrap();
    // Queued, not posted inside the approval: the worker posts it.
    assert!(fake.calls().is_empty(), "queued only: {:?}", fake.calls());
    payvy_server::ledger_worker::tick(&state).await.unwrap();
    let key = format!("payvy:bill:{bill}");
    assert!(
        fake.calls()
            .iter()
            .any(|c| c == &format!("post_bill {key}")),
        "{:?}",
        fake.calls()
    );
    assert!(
        fake.calls()
            .iter()
            .any(|c| c.starts_with("set_document_link")),
        "the document link follows the post: {:?}",
        fake.calls()
    );
    db.drop().await;
}

#[tokio::test]
async fn payment_mode_posts_the_bill_at_an_outside_payment_and_records_the_unmapped_leg() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let (state, fake) = with_fake(&db);
    let vendor = connected(&db, &state, "payment").await;
    common::set_workflow(
        &state,
        &person("ada"),
        Some(&vendor.to_string()),
        json!([{ "id": "pay", "type": "pay", "release": "manual" }]),
    )
    .await;
    let bill = invoice(&state, vendor, "LP-2").await;
    assert!(fake.calls().is_empty());
    confirm(
        &state,
        &person("ada"),
        "bill.release",
        json!({ "bill_id": bill }),
    )
    .await
    .unwrap();
    confirm(
        &state,
        &person("ada"),
        "bill.mark_paid",
        json!({ "bill_id": bill, "paid_on": "2027-01-20", "method": "ach" }),
    )
    .await
    .unwrap();
    // Queued at mark_paid; the worker posts the bill, and the payment
    // leg — with no method mapped to a ledger account — fails on its
    // link where a person can see it, ready to retry once mapped.
    payvy_server::ledger_worker::tick(&state).await.unwrap();
    let key = format!("payvy:bill:{bill}");
    assert!(
        fake.calls()
            .iter()
            .any(|c| c == &format!("post_bill {key}")),
        "{:?}",
        fake.calls()
    );
    let mut tx = state.store.begin(DEFAULT_ORG).await.unwrap();
    let conn = store::active_ledger_connection(&mut tx)
        .await
        .unwrap()
        .unwrap();
    let link = store::ledger_link(&mut tx, conn.id, "payment", bill)
        .await
        .unwrap()
        .expect("the outside payment leg has a link");
    assert_eq!(link.status, "error");
    tx.rollback().await.unwrap();
    db.drop().await;
}

#[tokio::test]
async fn crashed_claim_is_reclaimed_and_permanent_failures_stop() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let (state, fake) = with_fake(&db);
    let vendor = connected(&db, &state, "payment").await;
    common::set_workflow(
        &state,
        &person("ada"),
        Some(&vendor.to_string()),
        json!([
            { "id": "one", "type": "approve", "approvers": ["ada"] },
            { "id": "pay", "type": "pay", "release": "manual" }]),
    )
    .await;
    let bill = invoice(&state, vendor, "LP-CRASH").await;
    commit(
        &state,
        &person("ada"),
        "bill.approve",
        json!({ "bill_id": bill }),
    )
    .await
    .unwrap();
    confirm(
        &state,
        &person("ada"),
        "bill.release",
        json!({ "bill_id": bill }),
    )
    .await
    .unwrap();
    confirm(
        &state,
        &person("ada"),
        "bill.mark_paid",
        json!({ "bill_id": bill, "paid_on": "2027-01-20", "method": "ach", "reference": "ach-1" }),
    )
    .await
    .unwrap();

    // A worker claims the job and dies: the job stays `sending`.
    let now = *db.clock.lock().unwrap();
    let mut tx = state.store.begin(DEFAULT_ORG).await.unwrap();
    let claimed = store::claim_ledger_jobs(&mut tx, now, 10).await.unwrap();
    assert_eq!(claimed.len(), 2, "the bill post and its payment leg");
    tx.commit().await.unwrap();
    payvy_server::ledger_worker::tick(&state).await.unwrap();
    assert!(
        fake.calls().is_empty(),
        "the lease is still held: {:?}",
        fake.calls()
    );

    // The lease expires; the next tick reclaims and posts.
    let mut tx = state.store.begin(DEFAULT_ORG).await.unwrap();
    sqlx::query("UPDATE ledger_jobs SET lease_until = $1")
        .bind(now - chrono::Duration::hours(1))
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    payvy_server::ledger_worker::tick(&state).await.unwrap();
    assert!(
        fake.calls().iter().any(|c| c.starts_with("post_bill")),
        "reclaimed and posted: {:?}",
        fake.calls()
    );

    // A job that keeps failing stops after the cap and reads as dead.
    let ghost = Uuid::new_v4();
    let mut tx = state.store.begin(DEFAULT_ORG).await.unwrap();
    store::enqueue_ledger_job(
        &mut tx,
        DEFAULT_ORG,
        "bank_reference",
        None,
        Some(ghost),
        &json!({}),
        now,
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    for hours in 1..=9 {
        let at = now + chrono::Duration::hours(hours);
        let mut tx = state.store.begin(DEFAULT_ORG).await.unwrap();
        let jobs = store::claim_ledger_jobs(&mut tx, at, 10).await.unwrap();
        for job in &jobs {
            store::fail_ledger_job(&mut tx, job.id, "boom", at, false)
                .await
                .unwrap();
        }
        tx.commit().await.unwrap();
    }
    let mut tx = state.store.begin(DEFAULT_ORG).await.unwrap();
    let status: String = sqlx::query_scalar("SELECT status FROM ledger_jobs WHERE payment_id = $1")
        .bind(ghost)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(status, "dead");

    // But a transient failure (an outage) never goes dead, however
    // long it lasts: the job posts when the ledger comes back.
    let ghost2 = Uuid::new_v4();
    let mut tx = state.store.begin(DEFAULT_ORG).await.unwrap();
    store::enqueue_ledger_job(
        &mut tx,
        DEFAULT_ORG,
        "bank_reference",
        None,
        Some(ghost2),
        &json!({}),
        now,
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    for hours in 1..=12 {
        let at = now + chrono::Duration::hours(hours);
        let mut tx = state.store.begin(DEFAULT_ORG).await.unwrap();
        let jobs = store::claim_ledger_jobs(&mut tx, at, 10).await.unwrap();
        for job in &jobs {
            store::fail_ledger_job(&mut tx, job.id, "timeout", at, true)
                .await
                .unwrap();
        }
        tx.commit().await.unwrap();
    }
    let mut tx = state.store.begin(DEFAULT_ORG).await.unwrap();
    let status: String = sqlx::query_scalar("SELECT status FROM ledger_jobs WHERE payment_id = $1")
        .bind(ghost2)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(status, "failed", "an outage must not kill the job");
    db.drop().await;
}

#[tokio::test]
async fn unfinished_workflow_ends_the_job_until_the_last_step_lands() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let (state, fake) = with_fake(&db);
    let vendor = connected(&db, &state, "approval").await;
    common::set_workflow(
        &state,
        &person("ada"),
        Some(&vendor.to_string()),
        json!([
            { "id": "one", "type": "approve", "approvers": ["ada"] },
            { "id": "wait", "type": "wait_for", "signal": "funded" },
            { "id": "pay", "type": "pay", "release": "manual" }]),
    )
    .await;
    let bill = invoice(&state, vendor, "LP-SIGNAL").await;
    commit(
        &state,
        &person("ada"),
        "bill.approve",
        json!({ "bill_id": bill }),
    )
    .await
    .unwrap();
    // The approval queued a job, but the workflow still waits on a
    // signal: the job ends instead of deferring forever, and posts
    // nothing.
    payvy_server::ledger_worker::tick(&state).await.unwrap();
    payvy_server::ledger_worker::tick(&state).await.unwrap();
    assert!(
        !fake.calls().iter().any(|c| c.starts_with("post_bill")),
        "waiting on a signal posts nothing yet: {:?}",
        fake.calls()
    );
    let mut tx = state.store.begin(DEFAULT_ORG).await.unwrap();
    let live: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM ledger_jobs WHERE bill_id = $1 AND status IN ('pending', 'sending', 'failed')",
    )
    .bind(bill)
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(live, 0, "the job ended rather than deferring forever");

    // The signal finishes the workflow and queues a fresh job.
    commit(
        &state,
        &person("ada"),
        "bill.signal",
        json!({ "bill_id": bill, "signal": "funded" }),
    )
    .await
    .unwrap();
    payvy_server::ledger_worker::tick(&state).await.unwrap();
    assert!(
        fake.calls().iter().any(|c| c.starts_with("post_bill")),
        "the signal's job posts: {:?}",
        fake.calls()
    );
    db.drop().await;
}

#[tokio::test]
async fn held_bill_posts_when_the_hold_releases() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let (state, fake) = with_fake(&db);
    let vendor = connected(&db, &state, "approval").await;
    common::set_workflow(
        &state,
        &person("ada"),
        Some(&vendor.to_string()),
        json!([
            { "id": "one", "type": "approve", "approvers": ["ada"] },
            { "id": "cool", "type": "hold", "days": 3 },
            { "id": "pay", "type": "pay", "release": "manual" }]),
    )
    .await;
    let bill = invoice(&state, vendor, "LP-HOLD").await;
    commit(
        &state,
        &person("ada"),
        "bill.approve",
        json!({ "bill_id": bill }),
    )
    .await
    .unwrap();
    payvy_server::ledger_worker::tick(&state).await.unwrap();
    payvy_server::ledger_worker::tick(&state).await.unwrap();
    assert!(
        !fake.calls().iter().any(|c| c.starts_with("post_bill")),
        "held bills wait: {:?}",
        fake.calls()
    );
    *db.clock.lock().unwrap() += chrono::Duration::days(4);
    payvy_server::ledger_worker::tick(&state).await.unwrap();
    assert!(
        fake.calls().iter().any(|c| c.starts_with("post_bill")),
        "posts once the hold releases: {:?}",
        fake.calls()
    );
    db.drop().await;
}

#[tokio::test]
async fn an_outage_does_not_kill_the_job() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let (state, fake) = with_fake(&db);
    let vendor = connected(&db, &state, "approval").await;
    common::set_workflow(
        &state,
        &person("ada"),
        Some(&vendor.to_string()),
        json!([
            { "id": "one", "type": "approve", "approvers": ["ada"] },
            { "id": "pay", "type": "pay", "release": "manual" }]),
    )
    .await;
    let bill = invoice(&state, vendor, "LP-OUTAGE").await;
    commit(
        &state,
        &person("ada"),
        "bill.approve",
        json!({ "bill_id": bill }),
    )
    .await
    .unwrap();
    // The ledger is down for longer than the old eight-attempt cap
    // would have survived (about two hours of backoff).
    for _ in 0..10 {
        fake.script_err(payvy_ledger::LedgerError::new(
            payvy_ledger::Code::Timeout,
            "the ledger did not answer",
        ));
    }
    for _ in 0..10 {
        payvy_server::ledger_worker::tick(&state).await.unwrap();
        *db.clock.lock().unwrap() += chrono::Duration::hours(2);
    }
    // The fake records attempts too: ten tries, none of them a post
    // that stuck (the job is still live, not dead).
    let attempts = fake
        .calls()
        .iter()
        .filter(|c| c.starts_with("post_bill"))
        .count();
    assert_eq!(attempts, 10, "ten failed tries: {:?}", fake.calls());
    // The ledger comes back; the same job posts.
    payvy_server::ledger_worker::tick(&state).await.unwrap();
    let calls = fake
        .calls()
        .iter()
        .filter(|c| c.starts_with("post_bill"))
        .count();
    assert_eq!(
        calls,
        11,
        "posted once the ledger returned: {:?}",
        fake.calls()
    );
    db.drop().await;
}

#[tokio::test]
async fn a_credit_closes_the_posted_bill_and_replays_once() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let (state, fake) = with_fake(&db);
    let vendor = connected(&db, &state, "payment").await;
    let who = person("ada");
    confirm(
        &state,
        &who,
        "ledger.configure",
        json!({"bank_account_map":{"ach":"900"}}),
    )
    .await
    .unwrap();
    let bill = invoice(&state, vendor, "ADJ-1").await;
    let credit = commit(
        &state,
        &who,
        "credit.create",
        json!({"vendor_id":vendor,"credit_number":"CM-1",
        "credit_date":"2027-01-15","amount_cents":2400}),
    )
    .await
    .unwrap();
    commit(
        &state,
        &who,
        "credit.apply",
        json!({"bill_id":bill,"credit_id":credit["result"]["credit"]["id"],"amount_cents":2000}),
    )
    .await
    .unwrap();
    confirm(&state, &who, "bill.release", json!({"bill_id":bill}))
        .await
        .unwrap();
    confirm(
        &state,
        &who,
        "bill.mark_paid",
        json!({"bill_id":bill,"method":"ach","paid_on":"2027-01-20"}),
    )
    .await
    .unwrap();

    payvy_server::ledger_worker::tick(&state).await.unwrap();
    let mut tx = state.store.begin(DEFAULT_ORG).await.unwrap();
    let connection = store::active_ledger_connection(&mut tx)
        .await
        .unwrap()
        .unwrap();
    let bill_link = store::ledger_link_read(&mut tx, connection.id, "bill", bill)
        .await
        .unwrap()
        .unwrap();
    tx.rollback().await.unwrap();
    let external = bill_link.external_id.unwrap();
    // Invoiced 10,000 minus the outside payment of 8,000.
    assert_eq!(fake.open_balance_cents(&external), 2000);
    payvy_server::ledger_worker::tick(&state).await.unwrap();
    assert_eq!(fake.open_balance_cents(&external), 0);
    let calls = fake.calls();
    assert!(
        calls
            .iter()
            .any(|c| c.starts_with("post_credit_adjustment "))
    );
    // The manual bill replay also rechecks the adjustment with the worker.
    commit(&state, &who, "ledger.post_bill", json!({"bill_id":bill}))
        .await
        .unwrap();
    payvy_server::ledger_worker::tick(&state).await.unwrap();
    assert_eq!(fake.calls(), calls);
    assert_eq!(fake.open_balance_cents(&external), 0);
    // Exercise 0070's schema changes with an eligible bill present. Running
    // the migration must leave posting entirely to the command and worker.
    let mut tx = state.store.begin(DEFAULT_ORG).await.unwrap();
    sqlx::query("DROP INDEX ledger_jobs_one_credit_adjustment")
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::raw_sql(include_str!(
        "../../payvy-store/migrations/0070_ledger_credit_adjustments.sql"
    ))
    .execute(&mut *tx)
    .await
    .unwrap();
    let queued: i64 = sqlx::query_scalar("SELECT count(*) FROM ledger_jobs WHERE status='pending'")
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    assert_eq!(queued, 0);
    tx.rollback().await.unwrap();
    db.drop().await;
}

#[tokio::test]
async fn disconnect_retires_connection_and_stops_queued_jobs() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let (state, _fake) = with_fake(&db);
    let vendor_id = connected(&db, &state, "approval").await;
    let bill = invoice(&state, vendor_id, "DISC-1").await;
    // Queue a pending job before disconnecting.
    let now = *db.clock.lock().unwrap();
    let mut tx = state.store.begin(DEFAULT_ORG).await.unwrap();
    store::enqueue_ledger_job(
        &mut tx,
        DEFAULT_ORG,
        "post_bill",
        Some(bill),
        None,
        &json!({}),
        now,
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();

    // Agents cannot disconnect.
    let err = commit(&state, &agent("claude-ap"), "ledger.disconnect", json!({}))
        .await
        .unwrap_err();
    assert!(matches!(err, CommandError::PersonOnly(_)), "{err}");

    // Disconnecting requires confirmation.
    let err = commit(&state, &person("ada"), "ledger.disconnect", json!({}))
        .await
        .unwrap_err();
    assert!(matches!(err, CommandError::NeedsConfirmation(_)), "{err}");

    let out = confirm(&state, &person("ada"), "ledger.disconnect", json!({}))
        .await
        .unwrap();
    assert_eq!(out["result"]["provider"], "netsuite");
    assert_eq!(out["result"]["cancelled_jobs"], 1);

    let settings = commit(&state, &agent("claude-ap"), "ledger.settings", json!({}))
        .await
        .unwrap();
    assert_eq!(settings["result"]["connected"], false);
    assert!(settings["result"]["available_providers"].is_array());
    db.drop().await;
}

#[tokio::test]
async fn needs_auth_pauses_jobs_and_reconnect_resumes_them() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let (state, fake) = with_fake(&db);
    let vendor_id = connected(&db, &state, "approval").await;
    let bill = invoice(&state, vendor_id, "AUTH-1").await;
    // Queue a post job and script a NeedsAuth refusal.
    let now = *db.clock.lock().unwrap();
    let mut tx = state.store.begin(DEFAULT_ORG).await.unwrap();
    store::enqueue_ledger_job(
        &mut tx,
        DEFAULT_ORG,
        "post_bill",
        Some(bill),
        None,
        &json!({}),
        now,
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();

    fake.script_err(payvy_ledger::LedgerError::new(
        payvy_ledger::Code::NeedsAuth,
        "token expired",
    ));
    payvy_server::ledger_worker::tick(&state).await.unwrap();

    // Connection stays visible in settings with status = needs_auth, and the
    // job is paused (attempts returned to 0, never dead-lettered).
    let settings = commit(&state, &agent("claude-ap"), "ledger.settings", json!({}))
        .await
        .unwrap();
    assert_eq!(settings["result"]["connected"], true);
    assert_eq!(settings["result"]["status"], "needs_auth");
    assert_eq!(settings["result"]["currency"], "USD");
    assert!(settings["result"]["capabilities"].is_object());

    let mut tx = state.store.begin(DEFAULT_ORG).await.unwrap();
    let (status, reason, attempts): (String, Option<String>, i32) = sqlx::query_as(
        "SELECT status, paused_reason, attempts FROM ledger_jobs WHERE bill_id = $1",
    )
    .bind(bill)
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    assert_eq!(status, "paused");
    assert_eq!(reason.as_deref(), Some("needs_auth"));
    assert_eq!(attempts, 0);
    // Worker ticks do not claim paused jobs.
    tx.rollback().await.unwrap();
    assert_eq!(payvy_server::ledger_worker::tick(&state).await.unwrap(), 0);

    // Restoring credentials resumes the paused job and posts the bill.
    let mut tx = state.store.begin(DEFAULT_ORG).await.unwrap();
    let conn = store::live_ledger_connection(&mut tx)
        .await
        .unwrap()
        .unwrap();
    store::update_ledger_connection(
        &mut tx,
        conn.id,
        conn.origin.as_deref(),
        &conn.account_id,
        &conn.post_when,
        conn.ap_account_id.as_deref(),
        &conn.defaults,
        &conn.bank_account_map,
        Some(&conn.token_sealed),
    )
    .await
    .unwrap();
    let now = *db.clock.lock().unwrap();
    let resumed = store::resume_paused_ledger_jobs(&mut tx, now)
        .await
        .unwrap();
    assert_eq!(resumed, 1);
    tx.commit().await.unwrap();

    payvy_server::ledger_worker::tick(&state).await.unwrap();
    let mut tx = state.store.begin(DEFAULT_ORG).await.unwrap();
    let link = store::ledger_link_read(&mut tx, conn.id, "bill", bill)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(link.status, "posted");
    tx.rollback().await.unwrap();
    db.drop().await;
}

#[tokio::test]
async fn stale_needs_auth_cannot_pause_rotated_or_replaced_connection() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let (state, _fake) = with_fake(&db);
    let vendor_id = connected(&db, &state, "approval").await;
    let bill = invoice(&state, vendor_id, "STALE-1").await;
    let now = *db.clock.lock().unwrap();

    // Capture the original connection + sealed token snapshot and claim a job.
    let mut tx = state.store.begin(DEFAULT_ORG).await.unwrap();
    let original = store::active_ledger_connection(&mut tx)
        .await
        .unwrap()
        .unwrap();
    let stale_snapshot = payvy_server::commands::AuthSnapshot {
        connection_id: original.id,
        token_sealed: original.token_sealed.clone(),
    };
    store::enqueue_ledger_job(
        &mut tx,
        DEFAULT_ORG,
        "post_bill",
        Some(bill),
        None,
        &json!({}),
        now,
    )
    .await
    .unwrap();
    let claimed = store::claim_ledger_jobs(&mut tx, now, 10).await.unwrap();
    assert_eq!(claimed.len(), 1);
    let job_id = claimed[0].id;

    // 1. Key rotated on the same connection while the job was in flight.
    let rotated_token = b"fresh-sealed-token-bytes".to_vec();
    store::update_ledger_connection(
        &mut tx,
        original.id,
        original.origin.as_deref(),
        &original.account_id,
        &original.post_when,
        original.ap_account_id.as_deref(),
        &original.defaults,
        &original.bank_account_map,
        Some(&rotated_token),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();

    payvy_server::commands::pause_on_auth_loss(
        &state,
        DEFAULT_ORG,
        job_id,
        Some(&stale_snapshot),
        "old key rejected",
    )
    .await
    .unwrap();

    // The freshly rotated connection stays active and the job is deferred back
    // to pending (attempts refunded) to retry with the new credentials.
    let mut tx = state.store.begin(DEFAULT_ORG).await.unwrap();
    let live = store::live_ledger_connection(&mut tx)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(live.status, "active");
    let (status, attempts): (String, i32) =
        sqlx::query_as("SELECT status, attempts FROM ledger_jobs WHERE id = $1")
            .bind(job_id)
            .fetch_one(&mut *tx)
            .await
            .unwrap();
    assert_eq!(status, "pending");
    assert_eq!(attempts, 0);
    let auth_lost: i64 =
        sqlx::query_scalar("SELECT count(*) FROM events WHERE kind = 'ledger.auth_lost'")
            .fetch_one(&mut *tx)
            .await
            .unwrap();
    assert_eq!(auth_lost, 0);

    // 2. Connection replaced by a different set of books while a job was in flight.
    let claimed = store::claim_ledger_jobs(&mut tx, now, 10).await.unwrap();
    assert_eq!(claimed.len(), 1);
    store::disable_ledger_connection(&mut tx, original.id)
        .await
        .unwrap();
    let replacement = store::insert_ledger_connection(
        &mut tx,
        DEFAULT_ORG,
        &store::NewLedgerConnection {
            id: Uuid::new_v4(),
            origin: None,
            provider: "netsuite",
            environment: "production",
            account_id: "9999999",
            entity_name: None,
            subsidiary_id: Some("2"),
            subsidiary_name: Some("Other"),
            currency: "USD",
            status: "active",
            auth_kind: "client_credentials",
            token_sealed: b"replacement-sealed-token",
            post_when: "approval",
            ap_account_id: Some("25"),
            defaults: &json!({ "expense_account_id": "65" }),
            bank_account_map: &json!({}),
            created_at: now,
            created_by: "ada",
        },
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();

    payvy_server::commands::pause_on_auth_loss(
        &state,
        DEFAULT_ORG,
        job_id,
        Some(&stale_snapshot),
        "old books rejected",
    )
    .await
    .unwrap();

    // The replacement connection stays active and the stale job stops cleanly.
    let mut tx = state.store.begin(DEFAULT_ORG).await.unwrap();
    let live = store::live_ledger_connection(&mut tx)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(live.id, replacement.id);
    assert_eq!(live.status, "active");
    let status: String = sqlx::query_scalar("SELECT status FROM ledger_jobs WHERE id = $1")
        .bind(job_id)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    assert_eq!(status, "dead");
    tx.rollback().await.unwrap();
    db.drop().await;
}
