//! NACHA connection, BankVault encryption (`PAYVY_NACHA_KEY`), immutable
//! `nacha_recipients`, two-person payee acceptance, and release/auto-pay guards.

use std::sync::Arc;

use payvy_server::Actor;
use payvy_server::commands::{CommandError, Mode, run};
use payvy_server::secrets::{BankVault, SealerVault};
use payvy_store::DEFAULT_ORG;
use serde_json::{Value, json};
use uuid::Uuid;

mod common;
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
    let bob = add_person(&db, "bob", &["payment_releaser"]).await;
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
