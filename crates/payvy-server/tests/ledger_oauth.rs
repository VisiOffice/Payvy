//! Shared OAuth 2.0 staged authorization, entity selection, atomic refresh-token
//! rotation, auth-loss job pausing, and background maintenance (#275).
//! Uses `FakeLedgerOAuth` with zero external network calls.

mod common;

use std::sync::{Arc, Mutex};

use chrono::Duration;
use common::{TestDb, agent, commit, confirm, person};
use payvy_ledger::Provider;
use payvy_ledger::oauth::{DiscoveredEntity, FakeLedgerOAuth, OAuthError};
use payvy_server::auth::Auth;
use payvy_server::commands::CommandError;
use payvy_server::mailer::Mailer;
use payvy_server::{Bank, secrets::Sealer};
use payvy_store::{self as store, DEFAULT_ORG};
use serde_json::json;
use uuid::Uuid;

fn with_oauth(db: &TestDb, qbo: FakeLedgerOAuth, xero: FakeLedgerOAuth) -> payvy_server::AppState {
    let sealer = Sealer::from_hex(&"7c".repeat(32)).unwrap();
    db.state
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
        .with_ledger_oauth(qbo)
        .with_ledger_oauth(xero)
        .with_auth(Auth::new(
            "https://app.payvy.example",
            Mailer::Memory(Arc::new(Mutex::new(Vec::new()))),
        ))
}

fn state_from_url(url: &str) -> String {
    reqwest::Url::parse(url)
        .unwrap()
        .query_pairs()
        .find(|(k, _)| k == "state")
        .map(|(_, v)| v.into_owned())
        .unwrap()
}

async fn authorize_and_stage(
    state: &payvy_server::AppState,
    who: &payvy_server::Actor,
    provider: &str,
    code: &str,
    realm_id: Option<&str>,
) -> Uuid {
    let started = commit(
        state,
        who,
        "ledger.authorize",
        json!({ "provider": provider }),
    )
    .await
    .unwrap();
    let oauth_state = state_from_url(started["result"]["authorize_url"].as_str().unwrap());
    let mut input = json!({
        "provider": provider,
        "state": oauth_state,
        "code": code,
    });
    if let Some(realm) = realm_id {
        input["realm_id"] = json!(realm);
    }
    let done = commit(state, who, "ledger.complete_authorization", input)
        .await
        .unwrap();
    assert_eq!(done["result"]["status"], "ready", "{done}");
    Uuid::parse_str(done["result"]["authorization_id"].as_str().unwrap()).unwrap()
}

#[tokio::test]
async fn staged_oauth_flow_seals_tokens_and_activates_connection() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let qbo = FakeLedgerOAuth::new(
        Provider::Qbo,
        "sandbox",
        "qbo-client-1",
        "https://app.payvy.example/settings/ledger",
        false,
    );
    let xero = FakeLedgerOAuth::new(
        Provider::Xero,
        "production",
        "xero-client-1",
        "https://app.payvy.example/settings/ledger",
        true,
    );
    xero.set_entities(vec![
        DiscoveredEntity {
            entity_id: "tenant-a".into(),
            entity_name: "Alpha Pty Ltd".into(),
            currency: "AUD".into(),
        },
        DiscoveredEntity {
            entity_id: "tenant-b".into(),
            entity_name: "Beta Ltd".into(),
            currency: "GBP".into(),
        },
    ]);
    let state = with_oauth(&db, qbo.clone(), xero.clone());
    let ada = person("ada");

    // Settings reports both OAuth providers as configured on this server.
    let settings = commit(&state, &agent("claude-ap"), "ledger.settings", json!({}))
        .await
        .unwrap();
    let providers = settings["result"]["available_providers"]
        .as_array()
        .unwrap();
    assert!(
        providers
            .iter()
            .any(|p| p["provider"] == "qbo" && p["configured"] == true)
    );
    assert!(
        providers
            .iter()
            .any(|p| p["provider"] == "xero" && p["configured"] == true)
    );

    // Xero uses PKCE S256 and discovers two tenants; Admin picks tenant-b (GBP).
    let started = commit(
        &state,
        &ada,
        "ledger.authorize",
        json!({ "provider": "xero" }),
    )
    .await
    .unwrap();
    let url = started["result"]["authorize_url"].as_str().unwrap();
    assert!(url.contains("code_challenge_method=S256"), "{url}");
    let oauth_state = state_from_url(url);

    let completed = commit(
        &state,
        &ada,
        "ledger.complete_authorization",
        json!({ "provider": "xero", "state": oauth_state, "code": "xero-code-1" }),
    )
    .await
    .unwrap();
    let completed_text = serde_json::to_string(&completed).unwrap();
    assert!(!completed_text.contains("fake-access-"), "{completed_text}");
    assert!(
        !completed_text.contains("fake-refresh-"),
        "{completed_text}"
    );
    let auth_id =
        Uuid::parse_str(completed["result"]["authorization_id"].as_str().unwrap()).unwrap();

    // Inspect staged entities without leaking tokens.
    let staged = commit(
        &state,
        &ada,
        "ledger.authorization",
        json!({ "authorization_id": auth_id }),
    )
    .await
    .unwrap();
    assert_eq!(staged["result"]["entities"].as_array().unwrap().len(), 2);
    assert!(staged["result"]["replacing"].is_null());

    // Choosing an entity not in the discovered list is refused.
    let bad_entity = confirm(
        &state,
        &ada,
        "ledger.activate",
        json!({
            "authorization_id": auth_id,
            "entity_id": "tenant-unknown",
            "replacing_connection_id": null,
        }),
    )
    .await
    .unwrap_err();
    assert!(
        matches!(bad_entity, CommandError::Conflict(_)),
        "{bad_entity}"
    );

    // Confirm activation of tenant-b (GBP).
    let activated = confirm(
        &state,
        &ada,
        "ledger.activate",
        json!({
            "authorization_id": auth_id,
            "entity_id": "tenant-b",
            "post_when": "payment",
            "replacing_connection_id": null,
        }),
    )
    .await
    .unwrap();
    let activated_text = serde_json::to_string(&activated).unwrap();
    assert!(!activated_text.contains("fake-access-"), "{activated_text}");
    assert!(
        !activated_text.contains("fake-refresh-"),
        "{activated_text}"
    );
    assert_eq!(activated["result"]["provider"], "xero");
    assert_eq!(activated["result"]["entity"], "tenant-b");
    assert_eq!(activated["result"]["entity_name"], "Beta Ltd");
    assert_eq!(activated["result"]["currency"], "GBP");
    assert_eq!(activated["result"]["post_when"], "payment");
    assert_eq!(activated["result"]["health"]["status"], "connected");

    // Raw tokens are never stored in plaintext in Postgres (`ledger_oauth_tokens`).
    let mut tx = state.store.begin(DEFAULT_ORG).await.unwrap();
    let conn = store::active_ledger_connection(&mut tx)
        .await
        .unwrap()
        .unwrap();
    let tokens = store::ledger_oauth::get_oauth_tokens(&mut tx, conn.id)
        .await
        .unwrap()
        .unwrap();
    assert!(conn.token_sealed.is_empty());
    assert!(
        !tokens
            .credentials_sealed
            .windows(11)
            .any(|w| w == b"fake-access")
    );
    assert!(
        !tokens
            .credentials_sealed
            .windows(12)
            .any(|w| w == b"fake-refresh")
    );
    tx.rollback().await.unwrap();

    // Disconnect preview does NOT revoke; confirmed disconnect revokes once.
    payvy_server::commands::run(
        &state,
        &ada,
        "ledger.disconnect",
        json!({}),
        payvy_server::commands::Mode::Preview,
    )
    .await
    .unwrap();
    assert!(xero.revoked().is_empty());

    confirm(&state, &ada, "ledger.disconnect", json!({}))
        .await
        .unwrap();
    assert_eq!(xero.revoked(), vec!["fake-refresh-1".to_string()]);
    db.drop().await;
}

#[tokio::test]
async fn state_guards_reject_agents_replay_expiry_and_cross_person() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let qbo = FakeLedgerOAuth::new(
        Provider::Qbo,
        "sandbox",
        "qbo-client-1",
        "https://app.payvy.example/settings/ledger",
        false,
    );
    let xero = FakeLedgerOAuth::new(
        Provider::Xero,
        "production",
        "xero-client-1",
        "https://app.payvy.example/settings/ledger",
        true,
    );
    let state = with_oauth(&db, qbo.clone(), xero);
    let ada = person("ada");
    let bob = person("bob");

    // Agents cannot start OAuth.
    let err = commit(
        &state,
        &agent("claude-ap"),
        "ledger.authorize",
        json!({ "provider": "qbo" }),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, CommandError::PersonOnly(_)), "{err}");

    // Failed code exchange consumes state before HTTP so replay is refused.
    qbo.script_exchange(Err(OAuthError::InvalidGrant));
    let started = commit(
        &state,
        &ada,
        "ledger.authorize",
        json!({ "provider": "qbo" }),
    )
    .await
    .unwrap();
    let st = state_from_url(started["result"]["authorize_url"].as_str().unwrap());
    let failed = commit(
        &state,
        &ada,
        "ledger.complete_authorization",
        json!({ "provider": "qbo", "state": st, "code": "bad-code", "realm_id": "r1" }),
    )
    .await
    .unwrap();
    assert_eq!(failed["result"]["status"], "failed");
    assert_eq!(qbo.calls().len(), 1);
    let failed_auth_id =
        Uuid::parse_str(failed["result"]["authorization_id"].as_str().unwrap()).unwrap();
    let mut tx = state.store.begin(DEFAULT_ORG).await.unwrap();
    let db_status: String =
        sqlx::query_scalar("SELECT status FROM ledger_authorizations WHERE id = $1")
            .bind(failed_auth_id)
            .fetch_one(&mut *tx)
            .await
            .unwrap();
    assert_eq!(db_status, "failed");
    tx.rollback().await.unwrap();

    let replayed = commit(
        &state,
        &ada,
        "ledger.complete_authorization",
        json!({ "provider": "qbo", "state": st, "code": "good-code", "realm_id": "r1" }),
    )
    .await
    .unwrap_err();
    assert!(matches!(replayed, CommandError::Conflict(_)), "{replayed}");
    assert_eq!(
        qbo.calls().len(),
        1,
        "replayed state must not call provider"
    );

    // Another person cannot complete Ada's pending authorization.
    let started2 = commit(
        &state,
        &ada,
        "ledger.authorize",
        json!({ "provider": "qbo" }),
    )
    .await
    .unwrap();
    let st2 = state_from_url(started2["result"]["authorize_url"].as_str().unwrap());
    let cross_person = commit(
        &state,
        &bob,
        "ledger.complete_authorization",
        json!({ "provider": "qbo", "state": st2, "code": "c2", "realm_id": "r1" }),
    )
    .await
    .unwrap_err();
    assert!(
        matches!(cross_person, CommandError::Conflict(_)),
        "{cross_person}"
    );

    // Expired state (>10 minutes) is refused without calling provider.
    *db.clock.lock().unwrap() += Duration::minutes(11);
    let expired = commit(
        &state,
        &ada,
        "ledger.complete_authorization",
        json!({ "provider": "qbo", "state": st2, "code": "c2", "realm_id": "r1" }),
    )
    .await
    .unwrap_err();
    assert!(matches!(expired, CommandError::Conflict(_)), "{expired}");
    assert_eq!(qbo.calls().len(), 1);
    db.drop().await;
}

#[tokio::test]
async fn reauthorizing_same_entity_rotates_in_place_and_resumes_paused_jobs() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let qbo = FakeLedgerOAuth::new(
        Provider::Qbo,
        "sandbox",
        "qbo-client-1",
        "https://app.payvy.example/settings/ledger",
        false,
    );
    let xero = FakeLedgerOAuth::new(
        Provider::Xero,
        "production",
        "xero-client-1",
        "https://app.payvy.example/settings/ledger",
        true,
    );
    let state = with_oauth(&db, qbo.clone(), xero);
    let ada = person("ada");

    // Initial QBO activation on realm-1.
    let auth1 = authorize_and_stage(&state, &ada, "qbo", "c1", Some("realm-1")).await;
    let act1 = confirm(
        &state,
        &ada,
        "ledger.activate",
        json!({
            "authorization_id": auth1,
            "entity_id": "realm-1",
            "replacing_connection_id": null,
        }),
    )
    .await
    .unwrap();
    let conn_id = Uuid::parse_str(act1["result"]["connection_id"].as_str().unwrap()).unwrap();

    // Link a vendor and queue a pending bill job.
    let vendor_id = Uuid::parse_str(
        commit(&state, &ada, "vendor.create", json!({ "name": "Acme" }))
            .await
            .unwrap()["result"]["id"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    let bill_id = Uuid::parse_str(
        commit(
            &state,
            &ada,
            "bill.create",
            json!({
                "vendor_id": vendor_id,
                "invoice_number": "QBO-1",
                "invoice_date": "2027-01-15",
                "amount_cents": 5000,
            }),
        )
        .await
        .unwrap()["result"]["bill"]["id"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    let now = *db.clock.lock().unwrap();
    let mut tx = state.store.begin(DEFAULT_ORG).await.unwrap();
    store::put_ledger_link(
        &mut tx,
        DEFAULT_ORG,
        &store::PutLedgerLink {
            connection_id: conn_id,
            entity: "vendor",
            payvy_id: vendor_id,
            external_id: Some("qbo-v-9"),
            external_key: &payvy_ledger::vendor_key(vendor_id),
            status: "linked",
            error_code: None,
            error_detail: None,
            request_hash: None,
            posted_at: None,
        },
    )
    .await
    .unwrap();
    store::enqueue_ledger_job(
        &mut tx,
        DEFAULT_ORG,
        "post_bill",
        Some(bill_id),
        None,
        &json!({}),
        now,
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();

    // Advance clock to trigger early refresh; script InvalidGrant so maintenance
    // marks the connection needs_auth and pauses queued jobs.
    *db.clock.lock().unwrap() += Duration::minutes(55);
    qbo.script_refresh(Err(OAuthError::InvalidGrant));
    let checked = payvy_server::ledger_oauth_worker::tick(&state)
        .await
        .unwrap();
    assert_eq!(checked, 1);

    let settings = commit(&state, &agent("claude-ap"), "ledger.settings", json!({}))
        .await
        .unwrap();
    assert_eq!(settings["result"]["status"], "needs_auth");
    assert_eq!(settings["result"]["health"]["status"], "needs_auth");

    let mut tx = state.store.begin(DEFAULT_ORG).await.unwrap();
    let job_status: String =
        sqlx::query_scalar("SELECT status FROM ledger_jobs WHERE bill_id = $1")
            .bind(bill_id)
            .fetch_one(&mut *tx)
            .await
            .unwrap();
    assert_eq!(job_status, "paused");
    tx.rollback().await.unwrap();

    // Re-authorize the SAME realm-1: rotates in place, preserves vendor link,
    // restores status = active, and resumes the paused job.
    let auth2 = authorize_and_stage(&state, &ada, "qbo", "c2", Some("realm-1")).await;
    // Wrong replacing_connection_id (null) is refused.
    let mismatch = confirm(
        &state,
        &ada,
        "ledger.activate",
        json!({
            "authorization_id": auth2,
            "entity_id": "realm-1",
            "replacing_connection_id": null,
        }),
    )
    .await
    .unwrap_err();
    assert!(matches!(mismatch, CommandError::Conflict(_)), "{mismatch}");

    let act2 = confirm(
        &state,
        &ada,
        "ledger.activate",
        json!({
            "authorization_id": auth2,
            "entity_id": "realm-1",
            "replacing_connection_id": conn_id,
        }),
    )
    .await
    .unwrap();
    assert_eq!(act2["result"]["connection_id"], conn_id.to_string());
    assert_eq!(act2["result"]["rotated_in_place"], true);
    assert_eq!(act2["result"]["resumed_jobs"], 1);
    assert_eq!(act2["result"]["status"], "active");

    let mut tx = state.store.begin(DEFAULT_ORG).await.unwrap();
    let vlink = store::ledger_link_read(&mut tx, conn_id, "vendor", vendor_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(vlink.external_id.as_deref(), Some("qbo-v-9"));
    let job_status: String =
        sqlx::query_scalar("SELECT status FROM ledger_jobs WHERE bill_id = $1")
            .bind(bill_id)
            .fetch_one(&mut *tx)
            .await
            .unwrap();
    assert_eq!(job_status, "pending");
    tx.rollback().await.unwrap();

    // Authorizing a DIFFERENT realm (realm-2) retires realm-1 and cancels old jobs.
    let auth3 = authorize_and_stage(&state, &ada, "qbo", "c3", Some("realm-2")).await;
    let act3 = confirm(
        &state,
        &ada,
        "ledger.activate",
        json!({
            "authorization_id": auth3,
            "entity_id": "realm-2",
            "replacing_connection_id": conn_id,
        }),
    )
    .await
    .unwrap();
    assert_ne!(act3["result"]["connection_id"], conn_id.to_string());
    assert_eq!(act3["result"]["rotated_in_place"], false);
    assert_eq!(act3["result"]["cancelled_jobs"], 1);
    db.drop().await;
}

#[tokio::test]
async fn concurrent_refresh_serializes_and_preserves_or_rotates_refresh_tokens() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let qbo = FakeLedgerOAuth::new(
        Provider::Qbo,
        "sandbox",
        "qbo-client-1",
        "https://app.payvy.example/settings/ledger",
        false,
    );
    qbo.set_rotate_refresh(false);
    let xero = FakeLedgerOAuth::new(
        Provider::Xero,
        "production",
        "xero-client-1",
        "https://app.payvy.example/settings/ledger",
        true,
    );
    xero.set_rotate_refresh(true);
    xero.set_refresh_delay_ms(80);
    let state = with_oauth(&db, qbo.clone(), xero.clone());
    let ada = person("ada");

    // 1. Rotating refresh tokens (Xero): two concurrent renewals serialize on
    //    the per-connection advisory lock and issue exactly ONE refresh call.
    let auth = authorize_and_stage(&state, &ada, "xero", "x1", None).await;
    let act = confirm(
        &state,
        &ada,
        "ledger.activate",
        json!({
            "authorization_id": auth,
            "entity_id": "realm-1",
            "replacing_connection_id": null,
        }),
    )
    .await
    .unwrap();
    let conn_id = Uuid::parse_str(act["result"]["connection_id"].as_str().unwrap()).unwrap();

    // Advance clock into the early-renewal window (access expires in 5m).
    *db.clock.lock().unwrap() += Duration::minutes(55);
    let ledger_agent = agent("ledger");
    let (r1, r2) = tokio::join!(
        commit(
            &state,
            &ledger_agent,
            "ledger.maintain",
            json!({ "connection_id": conn_id }),
        ),
        commit(
            &state,
            &ledger_agent,
            "ledger.maintain",
            json!({ "connection_id": conn_id }),
        ),
    );
    assert!(r1.is_ok() || r2.is_ok(), "r1={r1:?} r2={r2:?}");
    let refresh_calls: Vec<_> = xero
        .calls()
        .into_iter()
        .filter(|c| c.starts_with("refresh "))
        .collect();
    assert_eq!(
        refresh_calls,
        vec!["refresh fake-refresh-1".to_string()],
        "concurrent refresh must execute exactly once: {refresh_calls:?}"
    );

    // Advance clock again; the next refresh uses the rotated refresh token.
    *db.clock.lock().unwrap() += Duration::minutes(55);
    let r3 = commit(
        &state,
        &ada,
        "ledger.renew",
        json!({ "connection_id": conn_id }),
    )
    .await
    .unwrap();
    assert_eq!(r3["result"]["renewed"], true);
    let refresh_calls: Vec<_> = xero
        .calls()
        .into_iter()
        .filter(|c| c.starts_with("refresh "))
        .collect();
    assert_eq!(
        refresh_calls,
        vec![
            "refresh fake-refresh-1".to_string(),
            "refresh fake-refresh-rotated-2".to_string(),
        ]
    );

    // 2. Non-rotating refresh (provider omits refresh_token): original refresh
    //    token is preserved across refreshes.
    let qbo_auth = authorize_and_stage(&state, &ada, "qbo", "q1", Some("r-qbo")).await;
    let qbo_act = confirm(
        &state,
        &ada,
        "ledger.activate",
        json!({
            "authorization_id": qbo_auth,
            "entity_id": "r-qbo",
            "replacing_connection_id": conn_id,
        }),
    )
    .await
    .unwrap();
    let qbo_conn = Uuid::parse_str(qbo_act["result"]["connection_id"].as_str().unwrap()).unwrap();

    *db.clock.lock().unwrap() += Duration::minutes(55);
    commit(
        &state,
        &ada,
        "ledger.renew",
        json!({ "connection_id": qbo_conn }),
    )
    .await
    .unwrap();
    *db.clock.lock().unwrap() += Duration::minutes(55);
    commit(
        &state,
        &ada,
        "ledger.renew",
        json!({ "connection_id": qbo_conn }),
    )
    .await
    .unwrap();
    let qbo_refreshes: Vec<_> = qbo
        .calls()
        .into_iter()
        .filter(|c| c.starts_with("refresh "))
        .collect();
    assert_eq!(
        qbo_refreshes,
        vec![
            "refresh fake-refresh-1".to_string(),
            "refresh fake-refresh-1".to_string(),
        ]
    );
    db.drop().await;
}

#[tokio::test]
async fn token_refresh_while_outer_tx_locks_connection_never_deadlocks() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let qbo = FakeLedgerOAuth::new(
        Provider::Qbo,
        "sandbox",
        "qbo-client-1",
        "https://app.payvy.example/settings/ledger",
        false,
    );
    let xero = FakeLedgerOAuth::new(
        Provider::Xero,
        "production",
        "xero-client-1",
        "https://app.payvy.example/settings/ledger",
        true,
    );
    let state = with_oauth(&db, qbo.clone(), xero);
    let ada = person("ada");

    let auth = authorize_and_stage(&state, &ada, "qbo", "c1", Some("realm-1")).await;
    let act = confirm(
        &state,
        &ada,
        "ledger.activate",
        json!({
            "authorization_id": auth,
            "entity_id": "realm-1",
            "replacing_connection_id": null,
        }),
    )
    .await
    .unwrap();
    let conn_id = Uuid::parse_str(act["result"]["connection_id"].as_str().unwrap()).unwrap();

    // Advance into the JIT refresh window (expires in 1 minute).
    *db.clock.lock().unwrap() += Duration::minutes(59);

    // Hold SELECT ... FOR UPDATE on `ledger_connections` in an outer transaction
    // while requesting a fresh token (simulating a command that already locked
    // the connection row). Must complete promptly without self-deadlocking, and
    // must keep the rotated token even if the outer transaction rolls back.
    let mut outer_tx = state.store.begin(DEFAULT_ORG).await.unwrap();
    let locked = store::live_ledger_connection(&mut outer_tx)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(locked.id, conn_id);

    let fresh = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        payvy_server::commands::access_token_for_connection(
            &state,
            DEFAULT_ORG,
            conn_id,
            Provider::Qbo,
            "ada",
        ),
    )
    .await
    .expect("refresh must not deadlock against outer ledger_connections lock")
    .unwrap();
    assert!(fresh.renewed);
    assert!(fresh.access_token.starts_with("fake-access-refreshed-"));
    // Roll back the outer transaction: rotated credentials stay committed.
    outer_tx.rollback().await.unwrap();

    // Calling again immediately returns the already-committed fresh token with
    // zero extra refresh calls.
    let second = payvy_server::commands::access_token_for_connection(
        &state,
        DEFAULT_ORG,
        conn_id,
        Provider::Qbo,
        "ada",
    )
    .await
    .unwrap();
    assert!(!second.renewed);
    assert_eq!(second.access_token, fresh.access_token);

    // Even when `InvalidGrant` occurs while an outer tx holds FOR UPDATE on
    // `ledger_connections`, marking needs_reauth must not deadlock either.
    *db.clock.lock().unwrap() += Duration::minutes(59);
    qbo.script_refresh(Err(OAuthError::InvalidGrant));
    let mut outer_tx = state.store.begin(DEFAULT_ORG).await.unwrap();
    let _locked = store::live_ledger_connection(&mut outer_tx)
        .await
        .unwrap()
        .unwrap();
    let Err(err) = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        payvy_server::commands::access_token_for_connection(
            &state,
            DEFAULT_ORG,
            conn_id,
            Provider::Qbo,
            "ada",
        ),
    )
    .await
    .expect("auth loss must not deadlock against outer ledger_connections lock") else {
        panic!("expected needs_auth after InvalidGrant");
    };
    assert!(matches!(
        err,
        CommandError::Ledger {
            code: "needs_auth",
            ..
        }
    ));
    outer_tx.rollback().await.unwrap();

    let settings = commit(&state, &agent("claude-ap"), "ledger.settings", json!({}))
        .await
        .unwrap();
    assert_eq!(settings["result"]["status"], "needs_auth");
    assert_eq!(settings["result"]["health"]["status"], "needs_auth");
    db.drop().await;
}

#[tokio::test]
async fn sandbox_and_production_same_entity_id_never_rotate_in_place() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let qbo_prod = FakeLedgerOAuth::new(
        Provider::Qbo,
        "production",
        "qbo-prod-client",
        "https://app.payvy.example/settings/ledger",
        false,
    );
    let xero = FakeLedgerOAuth::new(
        Provider::Xero,
        "production",
        "xero-client-1",
        "https://app.payvy.example/settings/ledger",
        true,
    );
    let prod_state = with_oauth(&db, qbo_prod, xero.clone());
    let ada = person("ada");

    // Connect production realm-1 and link a vendor.
    let auth_prod = authorize_and_stage(&prod_state, &ada, "qbo", "p1", Some("realm-1")).await;
    let act_prod = confirm(
        &prod_state,
        &ada,
        "ledger.activate",
        json!({
            "authorization_id": auth_prod,
            "entity_id": "realm-1",
            "replacing_connection_id": null,
        }),
    )
    .await
    .unwrap();
    let prod_id = Uuid::parse_str(act_prod["result"]["connection_id"].as_str().unwrap()).unwrap();
    assert_eq!(act_prod["result"]["environment"], "production");

    // Now authorize sandbox with the EXACT SAME entity_id ("realm-1").
    let qbo_sandbox = FakeLedgerOAuth::new(
        Provider::Qbo,
        "sandbox",
        "qbo-sandbox-client",
        "https://app.payvy.example/settings/ledger",
        false,
    );
    let sandbox_state = with_oauth(&db, qbo_sandbox, xero);
    let auth_sbx = authorize_and_stage(&sandbox_state, &ada, "qbo", "s1", Some("realm-1")).await;
    let act_sbx = confirm(
        &sandbox_state,
        &ada,
        "ledger.activate",
        json!({
            "authorization_id": auth_sbx,
            "entity_id": "realm-1",
            "replacing_connection_id": prod_id,
        }),
    )
    .await
    .unwrap();
    assert_eq!(act_sbx["result"]["rotated_in_place"], false);
    assert_eq!(act_sbx["result"]["environment"], "sandbox");
    assert_ne!(
        act_sbx["result"]["connection_id"].as_str().unwrap(),
        prod_id.to_string()
    );
    db.drop().await;
}
