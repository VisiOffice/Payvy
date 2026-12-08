//! NACHA connection, BankVault encryption (`PAYVY_NACHA_KEY`), immutable
//! `nacha_recipients`, two-person payee acceptance, and release/auto-pay guards.

use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use chrono::{DateTime, Duration, NaiveDate, Utc};
use http_body_util::BodyExt;
use payvy_server::commands::{CommandError, Mode, run};
use payvy_server::secrets::{BankVault, SealerVault};
use payvy_server::{Actor, hash_key, new_api_key, payment_worker, router};
use payvy_store::{ActorKind, DEFAULT_ORG};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tower::ServiceExt;
use uuid::Uuid;

mod common;
#[path = "common/ledger.rs"]
mod ledger_fixture;
use common::{TestDb, agent, commit, confirm, person, set_workflow, vendor};

const NACHA_KEY: &str = "11223344556677889900aabbccddeeff11223344556677889900aabbccddeeff";
const SECRET_ACCOUNT: &str = "000987654321";
const SECRET_ORIGIN: &str = "1987654321";
const SECRET_COMPANY_ID: &str = "1555666777";
const SECRET_OFFSET: &str = "990011223344";

async fn db_with_nacha() -> Option<(TestDb, Arc<SealerVault>)> {
    let mut db = TestDb::new().await?;
    let vault = Arc::new(SealerVault::from_hex(NACHA_KEY).unwrap());
    db.state = db.state.clone().with_nacha_vault(vault.clone());
    Some((db, vault))
}

async fn add_person(db: &TestDb, actor: &str, roles: &[&str]) -> Actor {
    commit(
        &db.state,
        &person("operator"),
        "person.add",
        json!({
            "email": format!("{actor}@example.com"),
            "name": actor,
            "actor": actor,
            "roles": roles,
        }),
    )
    .await
    .unwrap();
    Actor::person(DEFAULT_ORG, actor)
}

fn connect_input() -> Value {
    json!({
        "provider": "nacha",
        "bank_name": "First Commercial Bank",
        "destination_routing": "021000021",
        "odfi_routing": "091000019",
        "immediate_origin": SECRET_ORIGIN,
        "company_id": SECRET_COMPANY_ID,
        "company_name": "Acme Corp",
        "entry_description": "VENDOR PAY",
        "default_sec_code": "CCD",
        "line_ending": "crlf",
        "balanced": true,
        "offset_routing": "091000019",
        "offset_account": SECRET_OFFSET,
        "offset_account_type": "checking",
        "include_addenda": true,
    })
}

#[tokio::test]
async fn missing_nacha_key_refuses_nacha_connection_and_recipient_with_plain_message() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let ann = add_person(&db, "ann", &["admin"]).await;

    let got = commit(&db.state, &ann, "bank.get", json!({}))
        .await
        .unwrap();
    assert_eq!(got["result"]["nacha_available"], false);

    let err = commit(&db.state, &ann, "bank.connect", connect_input())
        .await
        .unwrap_err();
    assert!(matches!(err, CommandError::NotConfigured(_)), "{err:?}");
    assert!(err.to_string().contains("PAYVY_NACHA_KEY"), "{err}");

    let v = vendor(&db.state, &ann, "No Key Vendor").await;
    let err = run(
        &db.state,
        &ann,
        "nacha.recipient_create",
        json!({
            "vendor_id": v,
            "routing_number": "121000248",
            "account_number": SECRET_ACCOUNT,
            "account_type": "checking",
        }),
        Mode::Preview,
    )
    .await
    .unwrap_err();
    assert!(matches!(err, CommandError::NotConfigured(_)), "{err:?}");
    assert!(err.to_string().contains("PAYVY_NACHA_KEY"), "{err}");

    db.drop().await;
}

#[tokio::test]
async fn nacha_connect_seals_secrets_validates_inputs_and_never_leaks_raw_numbers() {
    let Some((db, vault)) = db_with_nacha().await else {
        return;
    };
    let ann = add_person(&db, "ann", &["admin"]).await;
    let clerk = add_person(&db, "clerk", &["ap_clerk"]).await;

    // Non-admins and agents cannot connect NACHA.
    assert!(matches!(
        commit(&db.state, &clerk, "bank.connect", connect_input()).await,
        Err(CommandError::Forbidden(_))
    ));
    assert!(matches!(
        commit(&db.state, &agent("bot"), "bank.connect", connect_input()).await,
        Err(CommandError::PersonOnly("bank.connect"))
    ));

    // Rejects API token, bad routing, non-ASCII bank name, and balanced without offset.
    let mut with_token = connect_input();
    with_token["token"] = json!("should-not-be-here");
    assert!(matches!(
        commit(&db.state, &ann, "bank.connect", with_token).await,
        Err(CommandError::Invalid(_))
    ));
    let mut bad_routing = connect_input();
    bad_routing["destination_routing"] = json!("021000022");
    assert!(matches!(
        commit(&db.state, &ann, "bank.connect", bad_routing).await,
        Err(CommandError::Invalid(_))
    ));
    let mut bad_name = connect_input();
    bad_name["bank_name"] = json!("Banque Café");
    assert!(matches!(
        commit(&db.state, &ann, "bank.connect", bad_name).await,
        Err(CommandError::Invalid(_))
    ));
    let mut missing_offset = connect_input();
    missing_offset
        .as_object_mut()
        .unwrap()
        .remove("offset_account");
    assert!(matches!(
        commit(&db.state, &ann, "bank.connect", missing_offset).await,
        Err(CommandError::Invalid(_))
    ));

    // Connect succeeds; raw origin, company ID, and offset account never appear in output or events.
    let out = commit(&db.state, &ann, "bank.connect", connect_input())
        .await
        .unwrap();
    let conn_id = Uuid::parse_str(out["result"]["connection"]["id"].as_str().unwrap()).unwrap();
    assert_eq!(out["result"]["connection"]["provider"], "nacha");
    assert_eq!(out["result"]["connection"]["mode"], "file_export");
    assert_eq!(out["result"]["nacha"]["odfi_routing"], "091000019");
    assert_eq!(out["result"]["nacha"]["immediate_origin_last_four"], "4321");
    assert_eq!(out["result"]["nacha"]["company_id_last_four"], "6777");
    assert_eq!(out["result"]["nacha"]["offset_account_last_four"], "3344");

    let got = commit(&db.state, &ann, "bank.get", json!({}))
        .await
        .unwrap();
    assert_eq!(got["result"]["nacha_available"], true);
    assert_eq!(got["result"]["connection"]["provider"], "nacha");
    assert_eq!(
        got["result"]["connection"]["nacha"]["bank_name"],
        "First Commercial Bank"
    );

    let evs = commit(&db.state, &ann, "event.list", json!({ "limit": 20 }))
        .await
        .unwrap();
    for blob in [out.to_string(), got.to_string(), evs.to_string()] {
        assert!(
            !blob.contains(SECRET_ORIGIN),
            "leaked immediate_origin: {blob}"
        );
        assert!(
            !blob.contains(SECRET_COMPANY_ID),
            "leaked company_id: {blob}"
        );
        assert!(
            !blob.contains(SECRET_OFFSET),
            "leaked offset_account: {blob}"
        );
    }

    // Stored ciphertext decrypts cleanly via BankVault under the exact org and purpose.
    let mut tx = db.state.store.begin(DEFAULT_ORG).await.unwrap();
    let stored = payvy_store::nacha::get_originator(&mut tx, conn_id)
        .await
        .unwrap()
        .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(
        vault
            .open_str(
                DEFAULT_ORG,
                &format!("nacha_imm_origin:{conn_id}"),
                &stored.immediate_origin_sealed
            )
            .unwrap(),
        SECRET_ORIGIN
    );
    assert_eq!(
        vault
            .open_str(
                DEFAULT_ORG,
                &format!("nacha_company_id:{conn_id}"),
                &stored.company_id_sealed
            )
            .unwrap(),
        SECRET_COMPANY_ID
    );
    assert_eq!(
        vault
            .open_str(
                DEFAULT_ORG,
                &format!("nacha_offset:{conn_id}"),
                stored.offset_account_sealed.as_deref().unwrap()
            )
            .unwrap(),
        SECRET_OFFSET
    );

    // Defaults work when odfi_routing and company_id are omitted.
    let minimal = commit(
        &db.state,
        &ann,
        "bank.connect",
        json!({
            "provider": "nacha",
            "bank_name": "Simple Bank",
            "destination_routing": "021000021",
            "immediate_origin": "021000021",
            "company_name": "Acme Corp",
        }),
    )
    .await
    .unwrap();
    assert_eq!(minimal["result"]["nacha"]["odfi_routing"], "021000021");
    assert_eq!(minimal["result"]["nacha"]["company_id_last_four"], "0021");
    assert_eq!(minimal["result"]["nacha"]["default_sec_code"], "CCD");
    assert_eq!(minimal["result"]["nacha"]["line_ending"], "crlf");
    assert_eq!(minimal["result"]["nacha"]["balanced"], false);

    // Disconnect retires the NACHA connection cleanly.
    commit(
        &db.state,
        &ann,
        "bank.disconnect",
        json!({ "provider": "nacha" }),
    )
    .await
    .unwrap();
    let after = commit(&db.state, &ann, "bank.get", json!({}))
        .await
        .unwrap();
    assert!(after["result"]["connection"].is_null());

    db.drop().await;
}

#[tokio::test]
async fn nacha_recipients_are_encrypted_immutable_in_db_and_enforced_by_two_person_rule() {
    let Some((db, vault)) = db_with_nacha().await else {
        return;
    };
    let ann = add_person(&db, "ann", &["admin"]).await;
    let bob = add_person(&db, "bob", &["approver", "payment_releaser"]).await;
    let clerk = add_person(&db, "clerk", &["ap_clerk"]).await;
    let owner = add_person(&db, "vera", &["vendor_owner"]).await;

    commit(&db.state, &ann, "bank.connect", connect_input())
        .await
        .unwrap();
    let v = vendor(&db.state, &ann, "King Environmental").await;

    let input = json!({
        "vendor_id": v,
        "beneficiary_name": "King Environmental",
        "routing_number": "121000248",
        "account_number": SECRET_ACCOUNT,
        "account_type": "checking",
    });

    // Agents, OAuth agent connections, AP clerks, and Vendor owners cannot create NACHA recipients.
    assert!(matches!(
        run(
            &db.state,
            &agent("bot"),
            "nacha.recipient_create",
            input.clone(),
            Mode::Preview
        )
        .await,
        Err(CommandError::PersonOnly("nacha.recipient_create"))
    ));
    let oauth_agent = Actor::connection(
        DEFAULT_ORG,
        Uuid::new_v4(),
        "claude-oauth",
        vec!["read".into(), "prepare".into()],
    );
    assert!(matches!(
        run(
            &db.state,
            &oauth_agent,
            "nacha.recipient_create",
            input.clone(),
            Mode::Preview
        )
        .await,
        Err(CommandError::PersonOnly("nacha.recipient_create"))
    ));
    assert!(matches!(
        run(
            &db.state,
            &clerk,
            "nacha.recipient_create",
            input.clone(),
            Mode::Preview
        )
        .await,
        Err(CommandError::Forbidden(_))
    ));
    assert!(matches!(
        run(
            &db.state,
            &owner,
            "nacha.recipient_create",
            input.clone(),
            Mode::Preview
        )
        .await,
        Err(CommandError::Forbidden(_))
    ));

    // Account number with spaces is rejected (never stripped) and never echoed in the error.
    let mut spaced = input.clone();
    spaced["account_number"] = json!("0009 87654321");
    let err = run(
        &db.state,
        &ann,
        "nacha.recipient_create",
        spaced,
        Mode::Preview,
    )
    .await
    .unwrap_err();
    assert!(matches!(err, CommandError::Invalid(_)), "{err:?}");
    assert!(!err.to_string().contains("87654321"), "{err}");

    // Non-ASCII beneficiary name is rejected at entry.
    let mut non_ascii = input.clone();
    non_ascii["beneficiary_name"] = json!("Café Supply");
    assert!(matches!(
        run(
            &db.state,
            &ann,
            "nacha.recipient_create",
            non_ascii,
            Mode::Preview
        )
        .await,
        Err(CommandError::Invalid(_))
    ));

    // Preview returns masked destination and writes no rows.
    let preview = run(
        &db.state,
        &ann,
        "nacha.recipient_create",
        input.clone(),
        Mode::Preview,
    )
    .await
    .unwrap();
    assert_eq!(preview["result"]["destination"], "Checking ••4321");
    assert!(!preview.to_string().contains(SECRET_ACCOUNT));
    let v_before = commit(&db.state, &ann, "vendor.get", json!({ "vendor_id": v }))
        .await
        .unwrap();
    assert!(v_before["result"]["payees"].as_array().unwrap().is_empty());

    // Commit creates the encrypted immutable recipient + payee proposal.
    let made = confirm(&db.state, &ann, "nacha.recipient_create", input)
        .await
        .unwrap();
    let rec_id = Uuid::parse_str(made["result"]["recipient"]["id"].as_str().unwrap()).unwrap();
    let prop_id = made["result"]["proposal"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(made["result"]["recipient"]["account_last_four"], "4321");
    assert_eq!(made["result"]["recipient"]["sec_code"], "CCD");
    assert_eq!(made["result"]["proposal"]["destination"], "Checking ••4321");
    assert_eq!(made["result"]["proposal"]["origin"], "ann");
    assert_eq!(made["result"]["proposal"]["can_accept"], false);

    // Never leaks raw account number in any read or event.
    let v_after = commit(&db.state, &ann, "vendor.get", json!({ "vendor_id": v }))
        .await
        .unwrap();
    let evs = commit(&db.state, &ann, "event.list", json!({ "limit": 20 }))
        .await
        .unwrap();
    for blob in [made.to_string(), v_after.to_string(), evs.to_string()] {
        assert!(
            !blob.contains(SECRET_ACCOUNT),
            "leaked account number: {blob}"
        );
    }

    // Verify encrypted ciphertext in Postgres and enforce DB-level immutability trigger.
    {
        let mut tx = db.state.store.begin(DEFAULT_ORG).await.unwrap();
        let rec = payvy_store::nacha::get_recipient(&mut tx, rec_id)
            .await
            .unwrap()
            .unwrap();
        assert!(!String::from_utf8_lossy(&rec.account_number_sealed).contains("87654321"));
        assert_eq!(
            vault
                .open_str(
                    DEFAULT_ORG,
                    &format!("nacha_recipient:{rec_id}"),
                    &rec.account_number_sealed
                )
                .unwrap(),
            SECRET_ACCOUNT
        );

        let upd =
            sqlx::query("UPDATE nacha_recipients SET beneficiary_name = 'Tampered' WHERE id = $1")
                .bind(rec_id)
                .execute(&mut *tx)
                .await;
        assert!(
            upd.is_err(),
            "UPDATE on nacha_recipients must be rejected by trigger"
        );
        tx.rollback().await.unwrap();

        let mut tx = db.state.store.begin(DEFAULT_ORG).await.unwrap();
        let del = sqlx::query("DELETE FROM nacha_recipients WHERE id = $1")
            .bind(rec_id)
            .execute(&mut *tx)
            .await;
        assert!(
            del.is_err(),
            "DELETE on nacha_recipients must be rejected by trigger"
        );
        tx.rollback().await.unwrap();
    }

    // Cross-org RLS: another organization cannot see this company's originator or recipient.
    let other_org = db.add_org().await;
    {
        let mut tx = db.state.store.begin(other_org).await.unwrap();
        assert!(
            payvy_store::nacha::get_recipient(&mut tx, rec_id)
                .await
                .unwrap()
                .is_none()
        );
        tx.commit().await.unwrap();
    }

    // Two-person rule: Ann (origin) is refused accepting; Bob accepts.
    assert!(matches!(
        commit(
            &db.state,
            &ann,
            "vendor.accept_payee",
            json!({ "proposal_id": prop_id })
        )
        .await,
        Err(CommandError::Forbidden(_))
    ));
    let accepted = commit(
        &db.state,
        &bob,
        "vendor.accept_payee",
        json!({ "proposal_id": prop_id }),
    )
    .await
    .unwrap();
    assert_eq!(accepted["result"]["sole_approver"], false);
    assert_eq!(accepted["result"]["payees"][0]["status"], "active");

    // Replacing bank details creates a second immutable row; the first row remains on record.
    let made2 = confirm(
        &db.state,
        &bob,
        "nacha.recipient_create",
        json!({
            "vendor_id": v,
            "beneficiary_name": "King Env New",
            "routing_number": "071000013",
            "account_number": "555566667777",
            "account_type": "savings",
            "sec_code": "PPD",
        }),
    )
    .await
    .unwrap();
    let rec2_id = Uuid::parse_str(made2["result"]["recipient"]["id"].as_str().unwrap()).unwrap();
    assert_ne!(rec_id, rec2_id);
    assert_eq!(made2["result"]["proposal"]["destination"], "Savings ••7777");
    let mut tx = db.state.store.begin(DEFAULT_ORG).await.unwrap();
    let history = payvy_store::nacha::vendor_recipients(&mut tx, Uuid::parse_str(&v).unwrap())
        .await
        .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(history.len(), 2);

    db.drop().await;
}

#[tokio::test]
async fn nacha_connection_refuses_single_bill_release_and_auto_pay_but_allows_pay_elsewhere() {
    let Some((db, _vault)) = db_with_nacha().await else {
        return;
    };
    let ann = add_person(&db, "ann", &["admin"]).await;
    commit(&db.state, &ann, "bank.connect", connect_input())
        .await
        .unwrap();
    let v = vendor(&db.state, &ann, "Batch Only Vendor").await;

    // Bank API recipient endpoints direct callers to nacha.recipient_create.
    assert!(matches!(
        commit(&db.state, &ann, "bank.recipients", json!({})).await,
        Err(CommandError::Invalid(_))
    ));
    assert!(matches!(
        commit(
            &db.state,
            &ann,
            "vendor.propose_payee",
            json!({ "vendor_id": v, "recipient_id": "rcp-1", "method": "ach" }),
        )
        .await,
        Err(CommandError::Invalid(_))
    ));

    // Create and accept (as sole approver) a NACHA payee for this vendor.
    let made = confirm(
        &db.state,
        &ann,
        "nacha.recipient_create",
        json!({
            "vendor_id": v,
            "routing_number": "121000248",
            "account_number": SECRET_ACCOUNT,
            "account_type": "checking",
        }),
    )
    .await
    .unwrap();
    let prop_id = made["result"]["proposal"]["id"].as_str().unwrap();
    let acc = commit(
        &db.state,
        &ann,
        "vendor.accept_payee",
        json!({ "proposal_id": prop_id }),
    )
    .await
    .unwrap();
    assert_eq!(acc["result"]["sole_approver"], true);

    // 1. Manual release workflow: normal `bill.release` is refused; `pay_elsewhere: true` works.
    set_workflow(
        &db.state,
        &ann,
        Some(&v),
        json!([{ "id": "pay", "type": "pay" }]),
    )
    .await;
    let b1 = commit(
        &db.state,
        &agent("claude-ap"),
        "bill.create",
        json!({ "vendor_id": v, "invoice_number": "NACHA-1", "invoice_date": "2026-12-01", "amount_cents": 25000 }),
    )
    .await
    .unwrap()["result"]["bill"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let err = run(
        &db.state,
        &ann,
        "bill.release",
        json!({ "bill_id": b1 }),
        Mode::Preview,
    )
    .await
    .unwrap_err();
    assert!(matches!(err, CommandError::Conflict(_)), "{err:?}");
    assert!(err.to_string().contains("NACHA"), "{err}");

    // Releasing several bills as one payment is refused the same way.
    let b0 = commit(
        &db.state,
        &agent("claude-ap"),
        "bill.create",
        json!({ "vendor_id": v, "invoice_number": "NACHA-0", "invoice_date": "2026-12-01", "amount_cents": 10000 }),
    )
    .await
    .unwrap()["result"]["bill"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let err = run(
        &db.state,
        &ann,
        "bill.release_together",
        json!({ "bill_ids": [b0, b1] }),
        Mode::Preview,
    )
    .await
    .unwrap_err();
    assert!(matches!(err, CommandError::Conflict(_)), "{err:?}");
    assert!(err.to_string().contains("NACHA"), "{err}");

    let elsewhere = confirm(
        &db.state,
        &ann,
        "bill.release",
        json!({ "bill_id": b1, "pay_elsewhere": true }),
    )
    .await
    .unwrap();
    assert_eq!(elsewhere["result"]["progress"]["status"], "released");

    // 2. Auto-pay workflow: `bill.auto_pay` is refused on a NACHA connection.
    set_workflow(
        &db.state,
        &ann,
        Some(&v),
        json!([{ "id": "pay", "type": "pay", "release": "auto" }]),
    )
    .await;
    let b2 = commit(
        &db.state,
        &agent("claude-ap"),
        "bill.create",
        json!({ "vendor_id": v, "invoice_number": "NACHA-2", "invoice_date": "2026-12-01", "amount_cents": 15000 }),
    )
    .await
    .unwrap()["result"]["bill"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let err = commit(
        &db.state,
        &agent("workflow"),
        "bill.auto_pay",
        json!({ "bill_id": b2 }),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, CommandError::Conflict(_)), "{err:?}");
    assert!(err.to_string().contains("NACHA"), "{err}");

    db.drop().await;
}

// ── PR 3: Batches, ticket download, isolation, returns, cancel, purge ───────

fn fixed_clock(start: DateTime<Utc>) -> (Arc<Mutex<DateTime<Utc>>>, payvy_server::Clock) {
    let cell = Arc::new(Mutex::new(start));
    let c = cell.clone();
    let clock: payvy_server::Clock = Arc::new(move || *c.lock().unwrap());
    (cell, clock)
}

async fn api_key_for(db: &TestDb, org: Uuid, actor: &str, kind: ActorKind) -> String {
    let (raw, hash) = new_api_key().unwrap();
    let kind_str = match kind {
        ActorKind::Person => "person",
        ActorKind::Agent => "agent",
    };
    let mut tx = db.state.store.begin(org).await.unwrap();
    sqlx::query(
        "INSERT INTO api_keys (id, org_id, actor, kind, key_hash, created_at) \
         VALUES ($1, $2, $3, $4, $5, $6)",
    )
    .bind(Uuid::new_v4())
    .bind(org)
    .bind(actor)
    .bind(kind_str)
    .bind(&hash)
    .bind((db.state.clock)())
    .execute(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();
    raw
}

async fn post_download(
    state: &payvy_server::AppState,
    bearer: &str,
    ticket: &str,
) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
    let app = router(state.clone());
    let req = Request::builder()
        .method("POST")
        .uri("/api/nacha-batches/download")
        .header(header::AUTHORIZATION, format!("Bearer {bearer}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(json!({ "ticket": ticket }).to_string()))
        .unwrap();
    let res = app.oneshot(req).await.unwrap();
    let status = res.status();
    let headers = res.headers().clone();
    let bytes = res.into_body().collect().await.unwrap().to_bytes().to_vec();
    (status, headers, bytes)
}

async fn setup_vendor_with_nacha_payee(
    db: &TestDb,
    proposer: &Actor,
    accepter: &Actor,
    name: &str,
    routing: &str,
    account: &str,
) -> String {
    let v = vendor(&db.state, proposer, name).await;
    set_workflow(
        &db.state,
        proposer,
        Some(&v),
        json!([{ "id": "pay", "type": "pay" }]),
    )
    .await;
    let made = confirm(
        &db.state,
        proposer,
        "nacha.recipient_create",
        json!({
            "vendor_id": v,
            "beneficiary_name": name,
            "routing_number": routing,
            "account_number": account,
            "account_type": "checking",
        }),
    )
    .await
    .unwrap();
    let prop_id = made["result"]["proposal"]["id"].as_str().unwrap();
    commit(
        &db.state,
        accepter,
        "vendor.accept_payee",
        json!({ "proposal_id": prop_id }),
    )
    .await
    .unwrap();
    v
}

async fn create_bill(db: &TestDb, vendor_id: &str, inv: &str, amount_cents: i64) -> String {
    commit(
        &db.state,
        &agent("claude-ap"),
        "bill.create",
        json!({
            "vendor_id": vendor_id,
            "invoice_number": inv,
            "invoice_date": "2026-12-01",
            "amount_cents": amount_cents,
        }),
    )
    .await
    .unwrap()["result"]["bill"]["id"]
        .as_str()
        .unwrap()
        .to_owned()
}

#[tokio::test]
async fn nacha_batch_lifecycle_preview_download_ticket_security_and_mark_paid() {
    let Some((mut db, _vault)) = db_with_nacha().await else {
        return;
    };
    // Wednesday 2026-12-02 15:00 UTC = 10:00 EST -> next Fed business day is Thu 2026-12-03.
    let start = DateTime::parse_from_rfc3339("2026-12-02T15:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
    let (now, clock) = fixed_clock(start);
    db.state = db.state.clone().with_clock(clock);

    let ann = add_person(&db, "ann", &["admin"]).await;
    let bob = add_person(&db, "bob", &["approver", "payment_releaser"]).await;
    commit(&db.state, &ann, "bank.connect", connect_input())
        .await
        .unwrap();

    let v = setup_vendor_with_nacha_payee(
        &db,
        &ann,
        &bob,
        "Acme Electric",
        "121000248",
        SECRET_ACCOUNT,
    )
    .await;
    let b1 = create_bill(&db, &v, "INV-101", 125_000).await;
    let b2 = create_bill(&db, &v, "INV-102", 75_000).await;

    let memo = commit(&db.state, &ann, "credit.create",
        json!({"vendor_id": v, "credit_number": "CM-101", "credit_date": "2026-12-01", "amount_cents": 12_345})).await.unwrap();
    commit(
        &db.state,
        &ann,
        "credit.apply",
        json!({"bill_id": b1, "credit_id": memo["result"]["credit"]["id"], "amount_cents": 12_345}),
    )
    .await
    .unwrap();

    // Agents cannot create or download NACHA batches.
    assert!(matches!(
        run(
            &db.state,
            &agent("bot"),
            "nacha.batch_create",
            json!({ "bill_ids": [b1, b2] }),
            Mode::Preview,
        )
        .await,
        Err(CommandError::PersonOnly("nacha.batch_create"))
    ));

    // Preview twice: flags first_payment + recently_accepted, writes no batch,
    // and never consumes daily File ID Modifier 'A'.
    let p1 = run(
        &db.state,
        &ann,
        "nacha.batch_create",
        json!({ "bill_ids": [b2, b1] }),
        Mode::Preview,
    )
    .await
    .unwrap();
    assert_eq!(p1["result"]["effective_date"], "2026-12-03");
    assert_eq!(p1["result"]["bill_count"], 2);
    assert_eq!(p1["result"]["total_cents"], 187_655);
    assert_eq!(p1["result"]["flagged_first_payment_count"], 2);
    assert_eq!(p1["result"]["flagged_recently_accepted_count"], 2);
    assert!(!p1.to_string().contains(SECRET_ACCOUNT));

    let p2 = run(
        &db.state,
        &ann,
        "nacha.batch_create",
        json!({ "bill_ids": [b1, b2] }),
        Mode::Preview,
    )
    .await
    .unwrap();
    let list_before = commit(&db.state, &ann, "nacha.batch_list", json!({}))
        .await
        .unwrap();
    assert!(
        list_before["result"]["batches"]
            .as_array()
            .unwrap()
            .is_empty()
    );

    // Confirm token from p2 (with [b1, b2]) commits cleanly even when passed as [b2, b1].
    let token = p2["confirm_token"].as_str().unwrap().to_owned();
    let created = run(
        &db.state,
        &ann,
        "nacha.batch_create",
        json!({ "bill_ids": [b2, b1] }),
        Mode::Commit {
            confirm_token: Some(token),
        },
    )
    .await
    .unwrap();
    let batch_id = created["result"]["batch"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let filename = created["result"]["batch"]["filename"]
        .as_str()
        .unwrap()
        .to_owned();
    let expected_sha = created["result"]["batch"]["sha256"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(created["result"]["batch"]["file_id_modifier"], "A");
    assert_eq!(filename, "payvy-ach-20261202-A.ach");
    assert_eq!(created["result"]["batch"]["status"], "exported");
    assert_eq!(created["result"]["batch"]["download_count"], 0);
    assert_eq!(created["result"]["batch"]["file_available"], true);

    // No raw account number or file contents leak in result or events.
    let evs = commit(&db.state, &ann, "event.list", json!({ "limit": 50 }))
        .await
        .unwrap();
    for blob in [created.to_string(), evs.to_string()] {
        assert!(!blob.contains(SECRET_ACCOUNT), "leaked account: {blob}");
        assert!(!blob.contains(SECRET_ORIGIN), "leaked origin: {blob}");
        assert!(!blob.contains(SECRET_OFFSET), "leaked offset: {blob}");
        assert!(
            !blob.contains("9999999999"),
            "leaked NACHA file body: {blob}"
        );
    }

    // Marking a bill paid directly is refused while in an exported NACHA batch.
    let direct_paid = run(
        &db.state,
        &ann,
        "bill.mark_paid",
        json!({ "bill_id": b1, "paid_on": "2026-12-03", "method": "ach" }),
        Mode::Preview,
    )
    .await
    .unwrap_err();
    assert!(
        matches!(direct_paid, CommandError::Conflict(_)),
        "{direct_paid:?}"
    );
    assert!(
        direct_paid.to_string().contains("NACHA batch"),
        "{direct_paid}"
    );

    // Marking the batch paid is refused before the .ach file is ever downloaded.
    let err = run(
        &db.state,
        &ann,
        "nacha.batch_mark_paid",
        json!({ "batch_id": batch_id }),
        Mode::Preview,
    )
    .await
    .unwrap_err();
    assert!(matches!(err, CommandError::Conflict(_)), "{err:?}");
    assert!(err.to_string().contains("never been downloaded"), "{err}");

    // Download ticket security checks.
    let ann_key = api_key_for(&db, DEFAULT_ORG, "ann", ActorKind::Person).await;
    let bob_key = api_key_for(&db, DEFAULT_ORG, "bob", ActorKind::Person).await;
    let bot_key = api_key_for(&db, DEFAULT_ORG, "bot", ActorKind::Agent).await;

    let dl = commit(
        &db.state,
        &ann,
        "nacha.batch_download",
        json!({ "batch_id": batch_id }),
    )
    .await
    .unwrap();
    let ticket = dl["result"]["ticket"].as_str().unwrap().to_owned();
    assert_eq!(dl["result"]["download_count"], 1);

    // Agent is rejected (403) and does NOT consume the ticket.
    let (st, _, _) = post_download(&db.state, &bot_key, &ticket).await;
    assert_eq!(st, StatusCode::FORBIDDEN);

    // Different person (Bob) is rejected (403) and does NOT consume Ann's ticket.
    let (st, _, _) = post_download(&db.state, &bob_key, &ticket).await;
    assert_eq!(st, StatusCode::FORBIDDEN);

    // Revoking Bob's Pay role after ticket issuance blocks redemption (403).
    let bob_dl = commit(
        &db.state,
        &bob,
        "nacha.batch_download",
        json!({ "batch_id": batch_id }),
    )
    .await
    .unwrap();
    let bob_ticket = bob_dl["result"]["ticket"].as_str().unwrap().to_owned();
    commit(
        &db.state,
        &person("operator"),
        "person.set_roles",
        json!({ "actor": "bob", "roles": ["ap_clerk"] }),
    )
    .await
    .unwrap();
    let (st, _, _) = post_download(&db.state, &bob_key, &bob_ticket).await;
    assert_eq!(st, StatusCode::FORBIDDEN);

    // Restore Bob's payment_releaser role; Ann's ticket redeems cleanly, writing ZERO events.
    commit(
        &db.state,
        &person("operator"),
        "person.set_roles",
        json!({ "actor": "bob", "roles": ["payment_releaser"] }),
    )
    .await
    .unwrap();
    let ev_count_before = commit(&db.state, &ann, "event.list", json!({ "limit": 200 }))
        .await
        .unwrap()["result"]["events"]
        .as_array()
        .unwrap()
        .len();

    let (st, headers, bytes) = post_download(&db.state, &ann_key, &ticket).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(
        headers.get(header::CONTENT_TYPE).unwrap(),
        "text/plain; charset=us-ascii"
    );
    assert_eq!(
        headers.get(header::CONTENT_DISPOSITION).unwrap(),
        format!("attachment; filename=\"{filename}\"").as_str()
    );
    assert_eq!(headers.get(header::CACHE_CONTROL).unwrap(), "no-store");
    assert_eq!(hex::encode(Sha256::digest(&bytes)), expected_sha);

    let text = String::from_utf8(bytes).unwrap();
    let lines: Vec<&str> = text.split("\r\n").filter(|l| !l.is_empty()).collect();
    assert!(
        lines.len() >= 10 && lines.len().is_multiple_of(10),
        "blocking factor 10"
    );
    for line in &lines {
        assert_eq!(line.len(), 94, "every NACHA line must be 94 bytes");
    }
    // Checking-account credit entries carry ten digits of cents in positions 30–39.
    let mut entries: Vec<_> = lines
        .iter()
        .filter(|l| l.starts_with("622"))
        .map(|l| &l[29..39])
        .collect();
    entries.sort_unstable();
    assert_eq!(entries, ["0000075000", "0000112655"]);
    assert!(lines[0].starts_with("101"));
    assert!(text.contains(SECRET_ACCOUNT));

    let ev_count_after = commit(&db.state, &ann, "event.list", json!({ "limit": 200 }))
        .await
        .unwrap()["result"]["events"]
        .as_array()
        .unwrap()
        .len();
    assert_eq!(
        ev_count_before, ev_count_after,
        "POST /api/nacha-batches/download must write zero business events"
    );

    // Single-use: reusing the ticket fails with 403.
    let (st, _, _) = post_download(&db.state, &ann_key, &ticket).await;
    assert_eq!(st, StatusCode::FORBIDDEN);

    // Expiry: a ticket older than 60 seconds fails with 403.
    let dl2 = commit(
        &db.state,
        &ann,
        "nacha.batch_download",
        json!({ "batch_id": batch_id }),
    )
    .await
    .unwrap();
    let ticket2 = dl2["result"]["ticket"].as_str().unwrap().to_owned();
    *now.lock().unwrap() = start + Duration::seconds(61);
    let (st, _, _) = post_download(&db.state, &ann_key, &ticket2).await;
    assert_eq!(st, StatusCode::FORBIDDEN);

    // Mark batch paid succeeds after download.
    // A settlement date in the future is refused.
    let err = run(
        &db.state,
        &ann,
        "nacha.batch_mark_paid",
        json!({ "batch_id": batch_id, "settled_on": "2099-01-01" }),
        Mode::Preview,
    )
    .await
    .unwrap_err();
    assert!(matches!(err, CommandError::Invalid(_)), "{err:?}");
    let paid = confirm(
        &db.state,
        &ann,
        "nacha.batch_mark_paid",
        json!({ "batch_id": batch_id, "settled_on": "2026-12-02" }),
    )
    .await
    .unwrap();
    assert_eq!(paid["result"]["batch"]["status"], "paid");
    assert_eq!(paid["result"]["settled_count"], 2);
    assert_eq!(paid["result"]["settled_cents"], 187_655);
    assert!(paid["result"]["batch"]["closed_at"].is_string());

    let bill1 = commit(&db.state, &ann, "bill.get", json!({ "bill_id": b1 }))
        .await
        .unwrap();
    assert_eq!(bill1["result"]["bill"]["state"], "paid");
    assert_eq!(bill1["result"]["payments"][0]["status"], "sent");
    let released = bill1["result"]["history"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["kind"] == "bill.released")
        .unwrap();
    assert_eq!(released["payload"]["amount_cents"], 112_655);

    // Next batch to the same vendor is no longer flagged as first_payment.
    let b3 = create_bill(&db, &v, "INV-103", 50_000).await;
    let p3 = run(
        &db.state,
        &ann,
        "nacha.batch_create",
        json!({ "bill_ids": [b3] }),
        Mode::Preview,
    )
    .await
    .unwrap();
    assert_eq!(p3["result"]["flagged_first_payment_count"], 0);
    assert_eq!(p3["result"]["bills"][0]["first_payment"], false);

    db.drop().await;
}

#[tokio::test]
async fn nacha_worker_refresh_recheck_and_webhook_never_touch_nacha_payments() {
    let Some((mut db, _vault)) = db_with_nacha().await else {
        return;
    };
    let start = DateTime::parse_from_rfc3339("2026-12-02T15:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
    let (now, clock) = fixed_clock(start);
    db.state = db.state.clone().with_clock(clock);

    let ann = add_person(&db, "ann", &["admin"]).await;
    let bob = add_person(&db, "bob", &["approver", "payment_releaser"]).await;
    let conn_id = Uuid::parse_str(
        commit(&db.state, &ann, "bank.connect", connect_input())
            .await
            .unwrap()["result"]["connection"]["id"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    let v = setup_vendor_with_nacha_payee(
        &db,
        &ann,
        &bob,
        "Isolation Vendor",
        "121000248",
        SECRET_ACCOUNT,
    )
    .await;
    let b1 = create_bill(&db, &v, "ISO-1", 40_000).await;
    let created = confirm(
        &db.state,
        &ann,
        "nacha.batch_create",
        json!({ "bill_ids": [b1] }),
    )
    .await
    .unwrap();
    let batch_id = created["result"]["batch"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let payment_id = created["result"]["payments"][0]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    // Advance clock past worker poll interval (2 minutes).
    *now.lock().unwrap() = start + Duration::minutes(10);

    // 1. While `exported`: payments_to_check, payments_for_transaction, worker::tick,
    //    payment.refresh, and payment.recheck all skip/refuse without touching a bank.
    {
        let mut tx = db.state.store.begin(DEFAULT_ORG).await.unwrap();
        let current = *now.lock().unwrap();
        let due = payvy_store::payments_to_check(
            &mut tx,
            current,
            Duration::minutes(2),
            Duration::days(14),
            50,
        )
        .await
        .unwrap();
        assert!(
            due.is_empty(),
            "exported NACHA payment must never be polled"
        );
        let wh = payvy_store::payments_for_transaction(&mut tx, conn_id, "tx-any")
            .await
            .unwrap();
        assert!(
            wh.is_empty(),
            "webhook lookup must never match NACHA payment"
        );
        tx.rollback().await.unwrap();
    }
    assert_eq!(payment_worker::tick(&db.state).await.unwrap(), 0);
    assert!(matches!(
        commit(
            &db.state,
            &ann,
            "payment.refresh",
            json!({ "payment_id": payment_id })
        )
        .await,
        Err(CommandError::Conflict(_))
    ));
    assert!(matches!(
        run(
            &db.state,
            &ann,
            "payment.recheck",
            json!({ "payment_id": payment_id }),
            Mode::Preview
        )
        .await,
        Err(CommandError::Conflict(_))
    ));

    // 2. Download & mark paid (`sent`), then advance 1 day (inside 14-day return watch):
    //    worker, refresh, and recheck MUST STILL skip/refuse!
    commit(
        &db.state,
        &ann,
        "nacha.batch_download",
        json!({ "batch_id": batch_id }),
    )
    .await
    .unwrap();
    confirm(
        &db.state,
        &ann,
        "nacha.batch_mark_paid",
        json!({ "batch_id": batch_id }),
    )
    .await
    .unwrap();
    *now.lock().unwrap() = start + Duration::days(1);

    {
        let mut tx = db.state.store.begin(DEFAULT_ORG).await.unwrap();
        let current = *now.lock().unwrap();
        let due = payvy_store::payments_to_check(
            &mut tx,
            current,
            Duration::minutes(2),
            Duration::days(14),
            50,
        )
        .await
        .unwrap();
        assert!(
            due.is_empty(),
            "sent NACHA payment must be skipped during the 14-day returned-ACH watch"
        );
        tx.rollback().await.unwrap();
    }
    assert_eq!(payment_worker::tick(&db.state).await.unwrap(), 0);
    assert!(matches!(
        commit(
            &db.state,
            &ann,
            "payment.refresh",
            json!({ "payment_id": payment_id })
        )
        .await,
        Err(CommandError::Conflict(_))
    ));

    db.drop().await;
}

#[tokio::test]
async fn nacha_batch_shared_release_checks_dispute_payable_and_input_limits() {
    let Some((mut db, _vault)) = db_with_nacha().await else {
        return;
    };
    let start = DateTime::parse_from_rfc3339("2026-12-02T15:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
    let (_now, clock) = fixed_clock(start);
    db.state = db.state.clone().with_clock(clock);

    let ann = add_person(&db, "ann", &["admin"]).await;
    let bob = add_person(&db, "bob", &["approver", "payment_releaser"]).await;
    commit(&db.state, &ann, "bank.connect", connect_input())
        .await
        .unwrap();

    let v = setup_vendor_with_nacha_payee(
        &db,
        &ann,
        &bob,
        "Dispute Vendor",
        "121000248",
        SECRET_ACCOUNT,
    )
    .await;
    let no_payee_v = vendor(&db.state, &ann, "No Payee Vendor").await;
    set_workflow(
        &db.state,
        &ann,
        Some(&no_payee_v),
        json!([{ "id": "pay", "type": "pay" }]),
    )
    .await;

    // 1. Disputed bill: exports strictly `payable_cents` (invoiced - disputed), not full invoice.
    let disputed_bill = create_bill(&db, &v, "DISP-1", 100_000).await;
    commit(
        &db.state,
        &bob,
        "bill.dispute",
        json!({
            "bill_id": disputed_bill,
            "disputed_cents": 25_000,
            "reason": "damaged item",
        }),
    )
    .await
    .unwrap();
    // Separation of duties: Bob opened the dispute, so Bob cannot batch-release it; Ann can!
    assert!(matches!(
        run(
            &db.state,
            &bob,
            "nacha.batch_create",
            json!({ "bill_ids": [disputed_bill] }),
            Mode::Preview,
        )
        .await,
        Err(CommandError::Forbidden(_))
    ));
    let batch = confirm(
        &db.state,
        &ann,
        "nacha.batch_create",
        json!({ "bill_ids": [disputed_bill] }),
    )
    .await
    .unwrap();
    assert_eq!(batch["result"]["batch"]["total_cents"], 75_000);
    assert_eq!(batch["result"]["payments"][0]["amount_cents"], 75_000);

    // 2. Vendor without accepted NACHA payee is refused.
    let unpayable = create_bill(&db, &no_payee_v, "NP-1", 10_000).await;
    assert!(matches!(
        run(
            &db.state,
            &ann,
            "nacha.batch_create",
            json!({ "bill_ids": [unpayable] }),
            Mode::Preview,
        )
        .await,
        Err(CommandError::Conflict(_))
    ));

    // 3. Past effective date and weekend effective date are refused.
    let ok_bill = create_bill(&db, &v, "DATE-1", 10_000).await;
    assert!(matches!(
        run(
            &db.state,
            &ann,
            "nacha.batch_create",
            json!({ "bill_ids": [ok_bill], "effective_date": "2026-12-01" }),
            Mode::Preview,
        )
        .await,
        Err(CommandError::Invalid(_))
    ));
    assert!(matches!(
        run(
            &db.state,
            &ann,
            "nacha.batch_create",
            json!({ "bill_ids": [ok_bill], "effective_date": "2026-12-05" }), // Saturday
            Mode::Preview,
        )
        .await,
        Err(CommandError::Invalid(_))
    ));

    // 4. >500 bills, empty list, and duplicate IDs are refused.
    let too_many: Vec<Uuid> = (0..501).map(|_| Uuid::new_v4()).collect();
    assert!(matches!(
        run(
            &db.state,
            &ann,
            "nacha.batch_create",
            json!({ "bill_ids": too_many }),
            Mode::Preview,
        )
        .await,
        Err(CommandError::Invalid(_))
    ));
    assert!(matches!(
        run(
            &db.state,
            &ann,
            "nacha.batch_create",
            json!({ "bill_ids": [] }),
            Mode::Preview,
        )
        .await,
        Err(CommandError::Invalid(_))
    ));
    assert!(matches!(
        run(
            &db.state,
            &ann,
            "nacha.batch_create",
            json!({ "bill_ids": [ok_bill, ok_bill] }),
            Mode::Preview,
        )
        .await,
        Err(CommandError::Invalid(_))
    ));

    db.drop().await;
}

#[tokio::test]
async fn nacha_pre_and_post_settlement_returns_and_cancel_double_pay_guard() {
    let Some((mut db, _vault)) = db_with_nacha().await else {
        return;
    };
    let start = DateTime::parse_from_rfc3339("2026-12-02T15:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
    let (_now, clock) = fixed_clock(start);
    db.state = db.state.clone().with_clock(clock);

    let ann = add_person(&db, "ann", &["admin"]).await;
    let bob = add_person(&db, "bob", &["approver", "payment_releaser"]).await;
    commit(&db.state, &ann, "bank.connect", connect_input())
        .await
        .unwrap();
    let v = setup_vendor_with_nacha_payee(
        &db,
        &ann,
        &bob,
        "Returns Vendor",
        "121000248",
        SECRET_ACCOUNT,
    )
    .await;

    // 1. Batch with 3 bills: pre-settlement return on bill 1, mark paid on 2 & 3,
    //    then post-settlement returns on 2 and 3.
    let b1 = create_bill(&db, &v, "RET-1", 10_000).await;
    let b2 = create_bill(&db, &v, "RET-2", 20_000).await;
    let b3 = create_bill(&db, &v, "RET-3", 30_000).await;
    let books = payvy_ledger::FakeLedger::new();
    db.state = db.state.clone().with_ledger(books.clone());
    ledger_fixture::connect(&db, &db.state, v.parse().unwrap(), "payment").await;
    let mut tx = db.state.store.begin(DEFAULT_ORG).await.unwrap();
    let bank = payvy_store::live_paying_connection(&mut tx)
        .await
        .unwrap()
        .unwrap()
        .id;
    tx.rollback().await.unwrap();
    confirm(
        &db.state,
        &ann,
        "ledger.configure",
        json!({"bank_account_map":{bank.to_string():"900"}}),
    )
    .await
    .unwrap();
    let memo = commit(
        &db.state,
        &ann,
        "credit.create",
        json!({"vendor_id":v, "credit_number":"N-1",
        "credit_date":"2026-12-01","amount_cents":1000}),
    )
    .await
    .unwrap();
    commit(
        &db.state,
        &bob,
        "credit.apply",
        json!({"credit_id":memo["result"]["credit"]["id"],
        "bill_id":b3,"amount_cents":1000}),
    )
    .await
    .unwrap();
    let created = confirm(
        &db.state,
        &ann,
        "nacha.batch_create",
        json!({ "bill_ids": [b1, b2, b3] }),
    )
    .await
    .unwrap();
    let batch_id = created["result"]["batch"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let payments = created["result"]["payments"].as_array().unwrap();
    let pid = |bill_id: &str| {
        payments.iter().find(|p| p["bill_id"] == bill_id).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let p1 = pid(&b1);
    let p2 = pid(&b2);
    let p3 = pid(&b3);

    // Pre-settlement return on exported payment p1: reopens ONLY b1; batch stays `exported`.
    let ret1 = confirm(
        &db.state,
        &ann,
        "nacha.payment_return",
        json!({ "payment_id": p1, "return_code": "R03", "reason": "No Account" }),
    )
    .await
    .unwrap();
    assert_eq!(ret1["result"]["payment"]["status"], "returned");
    assert_eq!(ret1["result"]["batch"]["status"], "exported");
    let got_b1 = commit(&db.state, &ann, "bill.get", json!({ "bill_id": b1 }))
        .await
        .unwrap();
    assert_eq!(got_b1["result"]["progress"]["status"], "awaiting_release");

    // Batch cancel is now refused because one payment is already returned.
    assert!(matches!(
        run(
            &db.state,
            &ann,
            "nacha.batch_cancel",
            json!({ "batch_id": batch_id, "reason": "too late" }),
            Mode::Preview,
        )
        .await,
        Err(CommandError::Conflict(_))
    ));

    // Download & mark paid settles ONLY the remaining 2 exported payments (b2, b3).
    commit(
        &db.state,
        &ann,
        "nacha.batch_download",
        json!({ "batch_id": batch_id }),
    )
    .await
    .unwrap();
    let paid = confirm(
        &db.state,
        &ann,
        "nacha.batch_mark_paid",
        json!({ "batch_id": batch_id }),
    )
    .await
    .unwrap();
    assert_eq!(paid["result"]["settled_count"], 2);
    assert_eq!(paid["result"]["settled_cents"], 49_000);
    assert_eq!(paid["result"]["batch"]["status"], "partially_returned");

    for _ in 0..2 {
        payvy_server::ledger_worker::tick(&db.state).await.unwrap();
    }
    assert_eq!(
        books
            .calls()
            .iter()
            .filter(|c| c.starts_with("post_credit_adjustment "))
            .count(),
        1
    );
    // Post-settlement return on sent payment p2 -> reopens b2, batch stays `partially_returned`.
    let ret2 = confirm(
        &db.state,
        &ann,
        "nacha.payment_return",
        json!({ "payment_id": p2, "return_code": "R01", "reason": "Insufficient Funds" }),
    )
    .await
    .unwrap();
    assert_eq!(ret2["result"]["batch"]["status"], "partially_returned");
    let got_b2 = commit(&db.state, &ann, "bill.get", json!({ "bill_id": b2 }))
        .await
        .unwrap();
    assert_eq!(got_b2["result"]["bill"]["state"], "open");
    assert_eq!(got_b2["result"]["progress"]["status"], "awaiting_release");

    // Return last payment p3 -> derived batch status becomes `all_returned`.
    let ret3 = confirm(
        &db.state,
        &ann,
        "nacha.payment_return",
        json!({ "payment_id": p3, "return_code": "R04", "reason": "Invalid Account Number" }),
    )
    .await
    .unwrap();
    assert_eq!(ret3["result"]["batch"]["status"], "all_returned");

    payvy_server::ledger_worker::tick(&db.state).await.unwrap();
    assert_eq!(
        books
            .calls()
            .iter()
            .filter(|c| c.starts_with("void_credit_adjustment "))
            .count(),
        1
    );
    // 2. Cancel without download: succeeds without `confirmed_not_uploaded` and reopens bills.
    let c1 = create_bill(&db, &v, "CAN-1", 15_000).await;
    let batch_undownloaded = confirm(
        &db.state,
        &ann,
        "nacha.batch_create",
        json!({ "bill_ids": [c1] }),
    )
    .await
    .unwrap()["result"]["batch"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let cancelled1 = confirm(
        &db.state,
        &ann,
        "nacha.batch_cancel",
        json!({ "batch_id": batch_undownloaded, "reason": "wrong amount" }),
    )
    .await
    .unwrap();
    assert_eq!(cancelled1["result"]["batch"]["status"], "cancelled");
    assert_eq!(cancelled1["result"]["reopened_count"], 1);
    let got_c1 = commit(&db.state, &ann, "bill.get", json!({ "bill_id": c1 }))
        .await
        .unwrap();
    assert_eq!(got_c1["result"]["progress"]["status"], "awaiting_release");

    // 3. Cancel after download: preview flags `requires_upload_confirmation`, commit
    //    refuses without `confirmed_not_uploaded: true`, and succeeds with it.
    let batch_downloaded = confirm(
        &db.state,
        &ann,
        "nacha.batch_create",
        json!({ "bill_ids": [c1] }),
    )
    .await
    .unwrap()["result"]["batch"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    commit(
        &db.state,
        &ann,
        "nacha.batch_download",
        json!({ "batch_id": batch_downloaded }),
    )
    .await
    .unwrap();

    let prev = run(
        &db.state,
        &ann,
        "nacha.batch_cancel",
        json!({ "batch_id": batch_downloaded, "reason": "regenerating" }),
        Mode::Preview,
    )
    .await
    .unwrap();
    assert_eq!(prev["result"]["requires_upload_confirmation"], true);
    assert_eq!(prev["result"]["download_count"], 1);

    let refused = confirm(
        &db.state,
        &ann,
        "nacha.batch_cancel",
        json!({ "batch_id": batch_downloaded, "reason": "regenerating" }),
    )
    .await
    .unwrap_err();
    assert!(matches!(refused, CommandError::Conflict(_)), "{refused:?}");
    assert!(
        refused.to_string().contains("confirmed_not_uploaded"),
        "{refused}"
    );

    let cancelled2 = confirm(
        &db.state,
        &ann,
        "nacha.batch_cancel",
        json!({
            "batch_id": batch_downloaded,
            "reason": "regenerating",
            "confirmed_not_uploaded": true,
        }),
    )
    .await
    .unwrap();
    assert_eq!(cancelled2["result"]["batch"]["status"], "cancelled");

    db.drop().await;
}

#[tokio::test]
async fn nacha_concurrency_daily_limit_lapsed_plan_stale_inbox_and_14_day_purge() {
    let Some((mut db, _vault)) = db_with_nacha().await else {
        return;
    };
    let start = DateTime::parse_from_rfc3339("2026-12-02T15:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
    let (now, clock) = fixed_clock(start);
    db.state = db.state.clone().with_clock(clock);

    let ann = add_person(&db, "ann", &["admin"]).await;
    let bob = add_person(&db, "bob", &["approver", "payment_releaser"]).await;
    let clerk = add_person(&db, "clerk", &["ap_clerk"]).await;
    commit(&db.state, &ann, "bank.connect", connect_input())
        .await
        .unwrap();
    let v =
        setup_vendor_with_nacha_payee(&db, &ann, &bob, "Scale Vendor", "121000248", SECRET_ACCOUNT)
            .await;

    // 1. Two concurrent `batch_create` calls on disjoint bills serialize into 'A' and 'B'.
    let d1 = create_bill(&db, &v, "CON-1", 10_000).await;
    let d2 = create_bill(&db, &v, "CON-2", 20_000).await;
    let t1 = run(
        &db.state,
        &ann,
        "nacha.batch_create",
        json!({ "bill_ids": [d1] }),
        Mode::Preview,
    )
    .await
    .unwrap()["confirm_token"]
        .as_str()
        .unwrap()
        .to_owned();
    let t2 = run(
        &db.state,
        &bob,
        "nacha.batch_create",
        json!({ "bill_ids": [d2] }),
        Mode::Preview,
    )
    .await
    .unwrap()["confirm_token"]
        .as_str()
        .unwrap()
        .to_owned();

    let (r1, r2) = tokio::join!(
        run(
            &db.state,
            &ann,
            "nacha.batch_create",
            json!({ "bill_ids": [d1] }),
            Mode::Commit {
                confirm_token: Some(t1)
            }
        ),
        run(
            &db.state,
            &bob,
            "nacha.batch_create",
            json!({ "bill_ids": [d2] }),
            Mode::Commit {
                confirm_token: Some(t2)
            }
        ),
    );
    let mut mods = vec![
        r1.unwrap()["result"]["batch"]["file_id_modifier"]
            .as_str()
            .unwrap()
            .to_owned(),
        r2.unwrap()["result"]["batch"]["file_id_modifier"]
            .as_str()
            .unwrap()
            .to_owned(),
    ];
    mods.sort();
    assert_eq!(mods, vec!["A", "B"]);

    // 2. Two concurrent `batch_create` calls overlapping on the same bill: exactly one wins.
    let shared = create_bill(&db, &v, "RACE-1", 10_000).await;
    let rt1 = run(
        &db.state,
        &ann,
        "nacha.batch_create",
        json!({ "bill_ids": [shared] }),
        Mode::Preview,
    )
    .await
    .unwrap()["confirm_token"]
        .as_str()
        .unwrap()
        .to_owned();
    let rt2 = run(
        &db.state,
        &bob,
        "nacha.batch_create",
        json!({ "bill_ids": [shared] }),
        Mode::Preview,
    )
    .await
    .unwrap()["confirm_token"]
        .as_str()
        .unwrap()
        .to_owned();
    let (rr1, rr2) = tokio::join!(
        run(
            &db.state,
            &ann,
            "nacha.batch_create",
            json!({ "bill_ids": [shared] }),
            Mode::Commit {
                confirm_token: Some(rt1)
            }
        ),
        run(
            &db.state,
            &bob,
            "nacha.batch_create",
            json!({ "bill_ids": [shared] }),
            Mode::Commit {
                confirm_token: Some(rt2)
            }
        ),
    );
    let (ok_res, err_res) = match (rr1, rr2) {
        (Ok(o), Err(e)) | (Err(e), Ok(o)) => (o, e),
        other => panic!("expected one win and one conflict, got {other:?}"),
    };
    assert!(matches!(err_res, CommandError::Conflict(_)), "{err_res:?}");
    let race_batch_id = ok_res["result"]["batch"]["id"].as_str().unwrap().to_owned();
    let race_batch_sha = ok_res["result"]["batch"]["sha256"]
        .as_str()
        .unwrap()
        .to_owned();

    // 3. Daily 36-batch limit: we already used A, B, C (3). Create 33 more (total 36), then 37th refuses.
    for i in 0..33 {
        let b = create_bill(&db, &v, &format!("LIM-{i}"), 1_000).await;
        confirm(
            &db.state,
            &ann,
            "nacha.batch_create",
            json!({ "bill_ids": [b] }),
        )
        .await
        .unwrap();
    }
    let b37 = create_bill(&db, &v, "LIM-37", 1_000).await;
    let err37 = run(
        &db.state,
        &ann,
        "nacha.batch_create",
        json!({ "bill_ids": [b37] }),
        Mode::Preview,
    )
    .await
    .unwrap_err();
    assert!(matches!(err37, CommandError::Invalid(_)), "{err37:?}");
    assert!(err37.to_string().contains("36"), "{err37}");

    // 4. Stale batch nudge in `inbox.get` (>5 days past effective_date 2026-12-03 -> 2026-12-09).
    let fresh_inbox = commit(&db.state, &bob, "inbox.get", json!({}))
        .await
        .unwrap();
    assert!(
        fresh_inbox["result"]["stale_nacha_batches"]
            .as_array()
            .unwrap()
            .is_empty()
    );

    *now.lock().unwrap() = DateTime::parse_from_rfc3339("2026-12-09T15:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
    let stale_bob = commit(&db.state, &bob, "inbox.get", json!({}))
        .await
        .unwrap();
    assert!(
        !stale_bob["result"]["stale_nacha_batches"]
            .as_array()
            .unwrap()
            .is_empty(),
        "stale NACHA batches should surface for payment releasers"
    );
    let stale_clerk = commit(&db.state, &clerk, "inbox.get", json!({}))
        .await
        .unwrap();
    assert!(
        stale_clerk["result"]["stale_nacha_batches"]
            .as_array()
            .unwrap()
            .is_empty(),
        "ap_clerk without Pay permission should not see stale NACHA batches"
    );

    // 5. Hosted mode with lapsed plan blocks `nacha.batch_create` ONLY;
    //    download, mark_paid, return, and cancel remain allowed!
    let hosted_state = db
        .state
        .clone()
        .with_operator_key("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef")
        .hosted();
    let new_bill_lapsed = create_bill(&db, &v, "LAPSED-1", 5_000).await;
    let err_lapsed = run(
        &hosted_state,
        &ann,
        "nacha.batch_create",
        json!({ "bill_ids": [new_bill_lapsed] }),
        Mode::Preview,
    )
    .await
    .unwrap_err();
    assert!(
        matches!(err_lapsed, CommandError::NotEntitled(_)),
        "{err_lapsed:?}"
    );

    // Download & mark paid still work on the lapsed hosted plan!
    let dl = commit(
        &hosted_state,
        &ann,
        "nacha.batch_download",
        json!({ "batch_id": race_batch_id }),
    )
    .await
    .unwrap();
    assert_eq!(dl["result"]["download_count"], 1);
    let settled = confirm(
        &hosted_state,
        &ann,
        "nacha.batch_mark_paid",
        json!({ "batch_id": race_batch_id, "settled_on": "2026-12-09" }),
    )
    .await
    .unwrap();
    assert_eq!(settled["result"]["batch"]["status"], "paid");

    // 6. 14-day post-close file purge:
    //    Day +13 (2026-12-22 14:59 UTC): NOT purged yet.
    *now.lock().unwrap() = DateTime::parse_from_rfc3339("2026-12-22T14:59:00Z")
        .unwrap()
        .with_timezone(&Utc);
    assert_eq!(
        payment_worker::purge_expired_nacha_files(&db.state)
            .await
            .unwrap(),
        0
    );
    let still_here = commit(
        &db.state,
        &ann,
        "nacha.batch_get",
        json!({ "batch_id": race_batch_id }),
    )
    .await
    .unwrap();
    assert_eq!(still_here["result"]["batch"]["file_available"], true);

    //    Day +14 (2026-12-23 15:01 UTC): purged! `file_available == false`,
    //    `sha256` and totals preserved, `nacha.batch_download` returns Conflict.
    *now.lock().unwrap() = DateTime::parse_from_rfc3339("2026-12-23T15:01:00Z")
        .unwrap()
        .with_timezone(&Utc);
    assert_eq!(
        payment_worker::purge_expired_nacha_files(&db.state)
            .await
            .unwrap(),
        1
    );
    let purged = commit(
        &db.state,
        &ann,
        "nacha.batch_get",
        json!({ "batch_id": race_batch_id }),
    )
    .await
    .unwrap();
    assert_eq!(purged["result"]["batch"]["file_available"], false);
    assert!(purged["result"]["batch"]["file_purged_at"].is_string());
    assert_eq!(purged["result"]["batch"]["sha256"], race_batch_sha);
    assert_eq!(purged["result"]["batch"]["total_cents"], 10_000);
    assert_eq!(purged["result"]["batch"]["bill_count"], 1);

    let err_purged = commit(
        &db.state,
        &ann,
        "nacha.batch_download",
        json!({ "batch_id": race_batch_id }),
    )
    .await
    .unwrap_err();
    assert!(
        matches!(err_purged, CommandError::Conflict(_)),
        "{err_purged:?}"
    );
    assert!(err_purged.to_string().contains("purged"), "{err_purged}");

    // Ensure a fresh day resets daily File ID Modifier to 'A'.
    let b_next_day = create_bill(&db, &v, "NEXT-DAY-1", 12_000).await;
    let next_batch = confirm(
        &db.state,
        &ann,
        "nacha.batch_create",
        json!({
            "bill_ids": [b_next_day],
            "effective_date": NaiveDate::from_ymd_opt(2026, 12, 24).unwrap(),
        }),
    )
    .await
    .unwrap();
    assert_eq!(next_batch["result"]["batch"]["file_id_modifier"], "A");

    // Sanity check hash_key helper is used cleanly.
    assert_eq!(hash_key("x").len(), 64);

    db.drop().await;
}
