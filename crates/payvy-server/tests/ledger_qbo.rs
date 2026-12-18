//! QuickBooks Online end-to-end integration tests (#276):
//! - Staged OAuth connect against a loopback fake Intuit + QBO v3 server
//! - `ledger.sync` catalog sync (accounts, vendors, classes, departments, closing date)
//! - Vendor matching, linking, account configuration, and `not_supported` write guard
//! - Just-in-time OAuth token refresh during `ledger.sync`
//! - Carry-over #1: `ledger_oauth_tokens.needs_reauth` is authoritative even when
//!   `ledger_connections.status` mirror was skipped under lock contention
//! - Carry-over #2: `ledger_oauth_tokens` is deleted on `ledger.disconnect` even
//!   when best-effort post-commit revocation fails

mod common;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use axum::{Form, Json, Router};
use chrono::Duration;
use common::{TestDb, agent, commit, confirm, person};
use payvy_ledger::QboOAuth;
use payvy_server::auth::Auth;
use payvy_server::commands::CommandError;
use payvy_server::mailer::Mailer;
use payvy_server::{Bank, secrets::Sealer};
use payvy_store::{self as store, DEFAULT_ORG};
use serde_json::{Value, json};
use uuid::Uuid;

#[derive(Default)]
struct FakeQboServerState {
    expected_access: String,
    refresh_count: usize,
    revoke_attempts: usize,
    fail_revoke: bool,
    seen_auth_headers: Vec<String>,
}

async fn start_fake_qbo(
    state: Arc<Mutex<FakeQboServerState>>,
) -> (String, tokio::task::JoinHandle<()>) {
    let app = Router::new()
        .route(
            "/oauth2/v1/tokens/bearer",
            post(
                |State(st): State<Arc<Mutex<FakeQboServerState>>>,
                 Form(form): Form<HashMap<String, String>>| async move {
                    let mut s = st.lock().unwrap();
                    let grant = form.get("grant_type").map(String::as_str).unwrap_or("");
                    if grant == "authorization_code" {
                        s.expected_access = "qbo-initial-access".into();
                        (
                            StatusCode::OK,
                            Json(json!({
                                "access_token": "qbo-initial-access",
                                "refresh_token": "qbo-initial-refresh",
                                "expires_in": 3600,
                                "x_refresh_token_expires_in": 8_640_000,
                                "token_type": "bearer"
                            })),
                        )
                    } else if grant == "refresh_token" {
                        s.refresh_count += 1;
                        let next_access = format!("qbo-refreshed-access-{}", s.refresh_count);
                        s.expected_access = next_access.clone();
                        (
                            StatusCode::OK,
                            Json(json!({
                                "access_token": next_access,
                                "refresh_token": format!("qbo-rotated-refresh-{}", s.refresh_count),
                                "expires_in": 3600,
                                "x_refresh_token_expires_in": 8_640_000,
                                "token_type": "bearer"
                            })),
                        )
                    } else {
                        (
                            StatusCode::BAD_REQUEST,
                            Json(json!({ "error": "unsupported_grant_type" })),
                        )
                    }
                },
            ),
        )
        .route(
            "/v2/oauth2/tokens/revoke",
            post(
                |State(st): State<Arc<Mutex<FakeQboServerState>>>, _body: String| async move {
                    let mut s = st.lock().unwrap();
                    s.revoke_attempts += 1;
                    if s.fail_revoke {
                        (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            Json(json!({ "error": "upstream_down" })),
                        )
                    } else {
                        (StatusCode::OK, Json(json!({})))
                    }
                },
            ),
        )
        .route(
            "/v3/company/{realm}/companyinfo/{realm2}",
            get(
                |State(st): State<Arc<Mutex<FakeQboServerState>>>, headers: HeaderMap| async move {
                    let mut s = st.lock().unwrap();
                    let auth = headers
                        .get("authorization")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_owned();
                    s.seen_auth_headers.push(auth.clone());
                    if auth != format!("Bearer {}", s.expected_access) {
                        return (
                            StatusCode::UNAUTHORIZED,
                            Json(json!({ "Fault": { "Error": [{ "code": "100" }] } })),
                        );
                    }
                    (
                        StatusCode::OK,
                        Json(json!({
                            "CompanyInfo": {
                                "CompanyName": "Quarry Operations LLC",
                                "Country": "US"
                            }
                        })),
                    )
                },
            ),
        )
        .route(
            "/v3/company/{realm}/preferences",
            get(
                |State(st): State<Arc<Mutex<FakeQboServerState>>>, headers: HeaderMap| async move {
                    let s = st.lock().unwrap();
                    let auth = headers
                        .get("authorization")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("");
                    if auth != format!("Bearer {}", s.expected_access) {
                        return (
                            StatusCode::UNAUTHORIZED,
                            Json(json!({ "Fault": { "Error": [{ "code": "100" }] } })),
                        );
                    }
                    (
                        StatusCode::OK,
                        Json(json!({
                            "Preferences": {
                                "AccountingInfoPrefs": {
                                    "BookCloseDate": "2026-12-31",
                                    "DepartmentTerminology": "Location"
                                },
                                "CurrencyPrefs": {
                                    "HomeCurrency": { "value": "USD" }
                                }
                            }
                        })),
                    )
                },
            ),
        )
        .route(
            "/v3/company/{realm}/query",
            get(
                |State(st): State<Arc<Mutex<FakeQboServerState>>>,
                 headers: HeaderMap,
                 Query(params): Query<HashMap<String, String>>| async move {
                    let s = st.lock().unwrap();
                    let auth = headers
                        .get("authorization")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("");
                    if auth != format!("Bearer {}", s.expected_access) {
                        return (
                            StatusCode::UNAUTHORIZED,
                            Json(json!({ "Fault": { "Error": [{ "code": "100" }] } })),
                        );
                    }
                    let sql = params.get("query").map(String::as_str).unwrap_or("");
                    let include_inactive = sql.contains("WHERE Active IN (true, false)");
                    let parse_num = |kw: &str| -> Option<usize> {
                        let rest = sql.split(kw).nth(1)?;
                        rest.split_whitespace().next()?.parse().ok()
                    };
                    let start = parse_num("STARTPOSITION").unwrap_or(1).saturating_sub(1);
                    let max_results = parse_num("MAXRESULTS").unwrap_or(200);
                    let slice = |key: &str, all: Vec<Value>| -> Value {
                        let filtered: Vec<Value> = all
                            .into_iter()
                            .filter(|row| {
                                include_inactive
                                    || row.get("Active").and_then(Value::as_bool).unwrap_or(true)
                            })
                            .collect();
                        if start >= filtered.len() {
                            json!({ "QueryResponse": {} })
                        } else {
                            let end = (start + max_results).min(filtered.len());
                            json!({ "QueryResponse": { key: filtered[start..end].to_vec() } })
                        }
                    };
                    let body = if sql.contains("FROM Account") {
                        slice(
                            "Account",
                            vec![
                                json!({ "Id": "10", "Name": "Checking", "AcctNum": "1000", "AccountType": "Bank", "AccountSubType": "Checking", "Active": true }),
                                json!({ "Id": "20", "Name": "Corporate Card", "AccountType": "Credit Card", "AccountSubType": "CreditCard", "Active": true }),
                                json!({ "Id": "30", "Name": "Accounts Payable", "AccountType": "Accounts Payable", "Active": true }),
                                json!({ "Id": "40", "Name": "Equipment Repairs", "AcctNum": "6100", "AccountType": "Expense", "Active": true }),
                                json!({ "Id": "41", "Name": "Hauling COGS", "AccountType": "Cost of Goods Sold", "Active": true }),
                                json!({ "Id": "42", "Name": "Retired Expense", "AccountType": "Expense", "Active": false }),
                            ],
                        )
                    } else if sql.contains("FROM Vendor") {
                        slice(
                            "Vendor",
                            vec![
                                json!({
                                    "Id": "101",
                                    "DisplayName": "Allied Waste",
                                    "Active": true,
                                    "PrimaryEmailAddr": { "Address": "ap@allied.test" },
                                    "CurrencyRef": { "value": "USD" }
                                }),
                                json!({
                                    "Id": "102",
                                    "DisplayName": "Foreign Supplier",
                                    "Active": true,
                                    "CurrencyRef": { "value": "CAD" }
                                }),
                                json!({
                                    "Id": "103",
                                    "DisplayName": "Archived Hauler",
                                    "Active": false
                                }),
                            ],
                        )
                    } else if sql.contains("FROM Class") {
                        slice(
                            "Class",
                            vec![json!({ "Id": "c1", "FullyQualifiedName": "Operations:North", "Active": true })],
                        )
                    } else if sql.contains("FROM Department") {
                        slice(
                            "Department",
                            vec![json!({ "Id": "d1", "Name": "Austin Yard", "Active": true })],
                        )
                    } else {
                        json!({ "QueryResponse": {} })
                    };
                    (StatusCode::OK, Json(body))
                },
            ),
        )
        .with_state(state);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://{addr}"), handle)
}

fn with_qbo(db: &TestDb, qbo: QboOAuth) -> payvy_server::AppState {
    let sealer = Sealer::from_hex(&"6d".repeat(32)).unwrap();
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
        .with_auth(Auth::new(
            "https://app.payvy.example",
            Mailer::Memory(Arc::new(Mutex::new(Vec::new()))),
        ))
}

async fn connect_qbo(
    state: &payvy_server::AppState,
    ada: &payvy_server::Actor,
    realm_id: &str,
) -> Uuid {
    let started = commit(state, ada, "ledger.authorize", json!({ "provider": "qbo" }))
        .await
        .unwrap();
    let oauth_state = reqwest::Url::parse(started["result"]["authorize_url"].as_str().unwrap())
        .unwrap()
        .query_pairs()
        .find(|(k, _)| k == "state")
        .map(|(_, v)| v.into_owned())
        .unwrap();
    let completed = commit(
        state,
        ada,
        "ledger.complete_authorization",
        json!({
            "provider": "qbo",
            "state": oauth_state,
            "code": "intuit-auth-code",
            "realm_id": realm_id,
        }),
    )
    .await
    .unwrap();
    assert_eq!(completed["result"]["status"], "ready", "{completed}");
    let auth_id =
        Uuid::parse_str(completed["result"]["authorization_id"].as_str().unwrap()).unwrap();
    let activated = confirm(
        state,
        ada,
        "ledger.activate",
        json!({
            "authorization_id": auth_id,
            "entity_id": realm_id,
            "post_when": "approval",
            "replacing_connection_id": null,
        }),
    )
    .await
    .unwrap();
    Uuid::parse_str(activated["result"]["connection_id"].as_str().unwrap()).unwrap()
}

#[tokio::test]
async fn qbo_connect_sync_link_configure_and_disconnect_deletes_tokens_on_revoke_failure() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let fake_state = Arc::new(Mutex::new(FakeQboServerState::default()));
    let (origin, handle) = start_fake_qbo(fake_state.clone()).await;
    let qbo = QboOAuth::sandbox_at(
        &origin,
        "qbo-client-id",
        "qbo-client-secret",
        "https://app.payvy.example/settings/ledger",
    )
    .unwrap();
    let state = with_qbo(&db, qbo);
    let ada = person("ada");
    let claude = agent("claude-ap");

    // 1. Settings advertises QuickBooks Online as configured.
    let before = commit(&state, &claude, "ledger.settings", json!({}))
        .await
        .unwrap();
    assert_eq!(before["result"]["connected"], false);
    let qbo_avail = before["result"]["available_providers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["provider"] == "qbo")
        .unwrap();
    assert_eq!(qbo_avail["configured"], true);

    // 2. Connect QBO through staged OAuth + activate.
    let conn_id = connect_qbo(&state, &ada, "934145001").await;

    // 3. Routine catalog sync (agent allowed) populates accounts, vendors, segments, closing date.
    let synced = commit(&state, &claude, "ledger.sync", json!({}))
        .await
        .unwrap();
    assert_eq!(synced["result"]["counts"]["accounts"]["total"], 6);
    assert_eq!(synced["result"]["counts"]["vendors"]["total"], 3);
    assert_eq!(synced["result"]["counts"]["segments"]["total"], 2);
    assert_eq!(synced["result"]["counts"]["periods"]["total"], 1);

    // Settings reflects synced entity metadata and normalized account types.
    let settings = commit(&state, &claude, "ledger.settings", json!({}))
        .await
        .unwrap();
    assert_eq!(settings["result"]["provider"], "qbo");
    assert_eq!(settings["result"]["entity_name"], "Quarry Operations LLC");
    assert_eq!(settings["result"]["currency"], "USD");
    assert_eq!(settings["result"]["status"], "active");
    let accounts = settings["result"]["accounts"].as_array().unwrap();
    assert!(
        accounts
            .iter()
            .any(|a| a["id"] == "10" && a["account_type"] == "bank")
    );
    assert!(
        accounts
            .iter()
            .any(|a| a["id"] == "20" && a["account_type"] == "credit_card")
    );
    assert!(
        accounts
            .iter()
            .any(|a| a["id"] == "30" && a["account_type"] == "accounts_payable")
    );
    assert!(
        accounts
            .iter()
            .any(|a| a["id"] == "41" && a["account_type"] == "cogs")
    );

    // Verify synced vendor currency + closing period are persisted in ledger_records.
    let mut tx = state.store.begin(DEFAULT_ORG).await.unwrap();
    let records = store::ledger_records(&mut tx, conn_id).await.unwrap();
    tx.rollback().await.unwrap();
    let foreign = records
        .iter()
        .find(|r| r.kind == "vendor" && r.external_id == "102")
        .unwrap();
    assert_eq!(foreign.detail["currency"], "CAD");
    let closing = records
        .iter()
        .find(|r| r.kind == "period" && r.external_id == "qbo_closing_date")
        .unwrap();
    assert_eq!(closing.detail["closed"], true);
    assert_eq!(closing.detail["end"], "2026-12-31");

    // 4. Create a Payvy vendor, verify name suggestion, link it, and configure accounts.
    let vendor = commit(
        &state,
        &claude,
        "vendor.create",
        json!({ "name": "Allied Waste" }),
    )
    .await
    .unwrap();
    let vendor_id = Uuid::parse_str(vendor["result"]["id"].as_str().unwrap()).unwrap();
    let matches = commit(&state, &claude, "ledger.vendor_matches", json!({}))
        .await
        .unwrap();
    let suggestion = &matches["result"]["vendors"][0]["suggestion"];
    assert_eq!(suggestion["external_id"], "101");
    assert_eq!(suggestion["reason"], "name");

    commit(
        &state,
        &ada,
        "ledger.link_vendor",
        json!({ "vendor_id": vendor_id, "external_id": "101" }),
    )
    .await
    .unwrap();

    confirm(
        &state,
        &ada,
        "ledger.configure",
        json!({
            "ap_account_id": "30",
            "defaults": { "expense_account_id": "40" },
            "bank_account_map": { "ach": "10", "card": "20" },
        }),
    )
    .await
    .unwrap();

    // 5. Posting a bill returns `not_supported` cleanly until #277 lands.
    let bill = commit(
        &state,
        &claude,
        "bill.create",
        json!({
            "vendor_id": vendor_id,
            "invoice_number": "INV-QBO-1",
            "amount_cents": 25_000,
            "invoice_date": "2027-02-01",
            "due_date": "2027-03-01",
            "lines": [{ "description": "Repair", "amount_cents": 25_000, "account": "40" }],
        }),
    )
    .await
    .unwrap();
    let bill_id = Uuid::parse_str(bill["result"]["bill"]["id"].as_str().unwrap()).unwrap();
    let post_err = commit(
        &state,
        &ada,
        "ledger.post_bill",
        json!({ "bill_id": bill_id }),
    )
    .await
    .unwrap_err();
    assert!(
        matches!(
            post_err,
            CommandError::Ledger {
                code: "not_supported",
                ..
            }
        ),
        "expected not_supported for QBO bill post before #277, got {post_err:?}"
    );

    // 6. Carry-over #2: even if best-effort post-commit revoke returns HTTP 500,
    // `ledger.disconnect` succeeds AND deletes the `ledger_oauth_tokens` row.
    fake_state.lock().unwrap().fail_revoke = true;
    let disc = confirm(&state, &ada, "ledger.disconnect", json!({}))
        .await
        .unwrap();
    assert_eq!(disc["result"]["provider"], "qbo");
    assert_eq!(fake_state.lock().unwrap().revoke_attempts, 1);

    let mut tx = state.store.begin(DEFAULT_ORG).await.unwrap();
    let tokens_after = store::ledger_oauth::get_oauth_tokens(&mut tx, conn_id)
        .await
        .unwrap();
    tx.rollback().await.unwrap();
    assert!(
        tokens_after.is_none(),
        "ledger_oauth_tokens row must be deleted on disconnect even when revoke fails"
    );

    handle.abort();
    db.drop().await;
}

#[tokio::test]
async fn qbo_sync_refreshes_expiring_access_token_jit() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let fake_state = Arc::new(Mutex::new(FakeQboServerState::default()));
    let (origin, handle) = start_fake_qbo(fake_state.clone()).await;
    let qbo = QboOAuth::sandbox_at(
        &origin,
        "qbo-client-id",
        "qbo-client-secret",
        "https://app.payvy.example/settings/ledger",
    )
    .unwrap();
    let state = with_qbo(&db, qbo);
    let ada = person("ada");
    let claude = agent("claude-ap");

    let _conn_id = connect_qbo(&state, &ada, "934145001").await;
    assert_eq!(fake_state.lock().unwrap().refresh_count, 0);

    // Advance clock to 1 minute before access token expiry (within 2-min JIT window).
    *db.clock.lock().unwrap() += Duration::minutes(59);
    fake_state.lock().unwrap().seen_auth_headers.clear();

    let synced = commit(&state, &claude, "ledger.sync", json!({}))
        .await
        .unwrap();
    assert_eq!(synced["result"]["counts"]["accounts"]["total"], 6);

    {
        let s = fake_state.lock().unwrap();
        assert_eq!(s.refresh_count, 1, "expected exactly one JIT token refresh");
        assert!(
            s.seen_auth_headers
                .iter()
                .any(|h| h == "Bearer qbo-refreshed-access-1"),
            "expected QBO API calls to use refreshed access token, saw {:?}",
            s.seen_auth_headers
        );
    }

    handle.abort();
    db.drop().await;
}

#[tokio::test]
async fn needs_reauth_on_oauth_tokens_is_truth_even_when_connection_mirror_skipped() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let fake_state = Arc::new(Mutex::new(FakeQboServerState::default()));
    let (origin, handle) = start_fake_qbo(fake_state.clone()).await;
    let qbo = QboOAuth::sandbox_at(
        &origin,
        "qbo-client-id",
        "qbo-client-secret",
        "https://app.payvy.example/settings/ledger",
    )
    .unwrap();
    let state = with_qbo(&db, qbo);
    let ada = person("ada");
    let claude = agent("claude-ap");

    let conn_id = connect_qbo(&state, &ada, "934145001").await;

    // Simulate SKIP LOCKED missing the mirror onto `ledger_connections`:
    // `ledger_oauth_tokens.needs_reauth = true` while `ledger_connections.status = 'active'`.
    let mut tx = state.store.begin(DEFAULT_ORG).await.unwrap();
    sqlx::query("UPDATE ledger_oauth_tokens SET needs_reauth = true WHERE connection_id = $1")
        .bind(conn_id)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();

    // 1. `ledger.settings` reports `needs_auth` for both status and health.
    let settings = commit(&state, &claude, "ledger.settings", json!({}))
        .await
        .unwrap();
    assert_eq!(settings["result"]["status"], "needs_auth");
    assert_eq!(settings["result"]["health"]["status"], "needs_auth");

    // 2. `ledger.sync` refuses immediately with `needs_auth` without hitting QBO.
    fake_state.lock().unwrap().seen_auth_headers.clear();
    let sync_err = commit(&state, &claude, "ledger.sync", json!({}))
        .await
        .unwrap_err();
    assert!(
        matches!(
            sync_err,
            CommandError::Ledger {
                code: "needs_auth",
                ..
            }
        ),
        "expected needs_auth, got {sync_err:?}"
    );
    assert!(
        fake_state.lock().unwrap().seen_auth_headers.is_empty(),
        "sync must not make outbound QBO calls when needs_reauth is true"
    );

    // 3. Approving a bill queues its ledger job as paused (`needs_auth`).
    let vendor = commit(
        &state,
        &claude,
        "vendor.create",
        json!({ "name": "Allied Waste" }),
    )
    .await
    .unwrap();
    let vendor_id = Uuid::parse_str(vendor["result"]["id"].as_str().unwrap()).unwrap();
    common::set_workflow(
        &state,
        &ada,
        Some(&vendor_id.to_string()),
        json!([
            { "id": "one", "type": "approve", "approvers": ["ada"] },
            { "id": "pay", "type": "pay", "release": "manual" },
        ]),
    )
    .await;
    let bill = commit(
        &state,
        &claude,
        "bill.create",
        json!({
            "vendor_id": vendor_id,
            "invoice_number": "INV-PAUSE-1",
            "amount_cents": 10_000,
            "invoice_date": "2027-02-01",
            "due_date": "2027-03-01",
            "lines": [{ "description": "Hauling", "amount_cents": 10_000 }],
        }),
    )
    .await
    .unwrap();
    let bill_id = Uuid::parse_str(bill["result"]["bill"]["id"].as_str().unwrap()).unwrap();
    commit(&state, &ada, "bill.approve", json!({ "bill_id": bill_id }))
        .await
        .unwrap();

    let mut tx = state.store.begin(DEFAULT_ORG).await.unwrap();
    let (status, paused_reason): (String, Option<String>) = sqlx::query_as(
        "SELECT status, paused_reason FROM ledger_jobs WHERE bill_id = $1 ORDER BY created_at DESC LIMIT 1",
    )
    .bind(bill_id)
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    tx.rollback().await.unwrap();
    assert_eq!(status, "paused");
    assert_eq!(paused_reason.as_deref(), Some("needs_auth"));

    handle.abort();
    db.drop().await;
}
