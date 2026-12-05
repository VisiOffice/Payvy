//! Shared test harness: a fresh database per test, a clock the test moves,
//! and helpers that run commands through the real dispatcher.
#![allow(dead_code)]

pub mod reading;

use std::sync::{Arc, Mutex};

use chrono::{DateTime, Duration, Utc};
use payvy_server::commands::{self, CommandError, Mode};
use payvy_server::{Actor, AppState};
use serde_json::{Value, json};
use sqlx::{Connection, Executor, PgConnection};
use uuid::Uuid;

pub const ADMIN_KEY: &str = "test-admin-key-0123456789abcdef0123456789";

pub struct TestDb {
    pub state: AppState,
    pub clock: Arc<Mutex<DateTime<Utc>>>,
    pub app_url: String,
    admin_url: String,
    name: String,
}

impl TestDb {
    /// None (and the test returns early) when no test database is configured.
    pub async fn new() -> Option<Self> {
        let (Ok(admin_url), Ok(app_url)) = (
            std::env::var("PAYVY_TEST_ADMIN_URL"),
            std::env::var("PAYVY_TEST_APP_URL"),
        ) else {
            eprintln!("skipping: PAYVY_TEST_ADMIN_URL / PAYVY_TEST_APP_URL not set");
            return None;
        };
        let name = format!("payvy_test_{}", Uuid::new_v4().simple());
        let mut admin = PgConnection::connect(&admin_url)
            .await
            .expect("test Postgres reachable (docker compose up -d)");
        // The name is a generated UUID, so formatting it into SQL is safe.
        admin
            .execute(sqlx::AssertSqlSafe(format!(
                "CREATE DATABASE {name} OWNER payvy"
            )))
            .await
            .unwrap();
        let db_url = format!("{app_url}/{name}");
        let store = payvy_store::Store::connect(&db_url).await.unwrap();
        // Existing payment fixtures record outside payments through January 20.
        let clock = Arc::new(Mutex::new(
            "2027-01-20T08:00:00Z".parse::<DateTime<Utc>>().unwrap(),
        ));
        let c = clock.clone();
        let state =
            AppState::new(store, ADMIN_KEY).with_clock(Arc::new(move || *c.lock().unwrap()));
        Some(Self {
            state,
            clock,
            app_url: db_url,
            admin_url,
            name,
        })
    }

    /// With document storage, when PAYVY_TEST_S3_* points at a store (docker
    /// compose runs SeaweedFS). None, and the test returns early, otherwise.
    pub async fn with_storage() -> Option<Self> {
        let var = |name| std::env::var(name).ok();
        let (Some(endpoint), Some(access_key), Some(secret_key)) = (
            var("PAYVY_TEST_S3_ENDPOINT"),
            var("PAYVY_TEST_S3_ACCESS_KEY"),
            var("PAYVY_TEST_S3_SECRET_KEY"),
        ) else {
            // CI fails on this line, so storage tests can't pass by not running.
            eprintln!("skipping: PAYVY_TEST_S3_* not set");
            return None;
        };
        let config = payvy_storage::Config {
            endpoint,
            bucket: "payvy-test".into(),
            region: "us-east-1".into(),
            access_key,
            secret_key,
            path_style: true,
        };
        let mut db = Self::new().await?;
        let storage = payvy_storage::Storage::new(&config).unwrap();
        storage.ensure_bucket().await.unwrap();
        db.state = db.state.clone().with_storage(storage);
        Some(db)
    }

    pub fn advance(&self, days: i64) {
        *self.clock.lock().unwrap() += Duration::days(days);
    }

    /// A second organization, created the way an admin would.
    pub async fn add_org(&self) -> Uuid {
        let id = Uuid::new_v4();
        let url = self.admin_url.rsplit_once('/').unwrap().0.to_owned() + "/" + &self.name;
        let mut conn = PgConnection::connect(&url).await.unwrap();
        sqlx::query("INSERT INTO organizations (id, name) VALUES ($1, 'Other')")
            .bind(id)
            .execute(&mut conn)
            .await
            .unwrap();
        id
    }

    /// The list reads a company's facts in batches; a single bill reads its
    /// own. They must say the same thing about every open bill, so every
    /// test's final state is checked both ways before its database goes.
    async fn list_agrees_with_each_bill(&self) {
        let who = Actor::administrator(payvy_store::DEFAULT_ORG, "consistency");
        for counts in [true, false] {
            let Ok(listed) = commit(
                &self.state,
                &who,
                "bill.list",
                serde_json::json!({ "state": "open", "limit": 500, "counts": counts }),
            )
            .await
            else {
                return;
            };
            for row in listed["result"]["bills"].as_array().into_iter().flatten() {
                let id = row["bill"]["id"].clone();
                let one = commit(
                    &self.state,
                    &who,
                    "bill.get",
                    serde_json::json!({ "bill_id": id }),
                )
                .await
                .expect("bill.get for a listed bill");
                let mut alone = one["result"]["progress"].clone();
                if let Some(o) = alone.as_object_mut() {
                    o.remove("steps");
                }
                assert_eq!(
                    row["progress"], alone,
                    "bill.list (counts: {counts}) and bill.get disagree on where bill {id} stands"
                );
                assert_eq!(
                    row["payable_cents"], one["result"]["payable_cents"],
                    "bill.list (counts: {counts}) and bill.get disagree on what bill {id} pays"
                );
            }
        }
    }

    pub async fn drop(self) {
        Box::pin(self.list_agrees_with_each_bill()).await;
        drop(self.state);
        if let Ok(mut admin) = PgConnection::connect(&self.admin_url).await {
            let sql = format!("DROP DATABASE IF EXISTS {} WITH (FORCE)", self.name);
            let _ = admin.execute(sqlx::AssertSqlSafe(sql)).await;
        }
    }
}

/// Existing business-rule fixtures use a trusted operator. Role/security tests
/// explicitly use Actor::person and real sessions/keys to exercise authorization.
pub fn person(name: &str) -> Actor {
    Actor::administrator(payvy_store::DEFAULT_ORG, name)
}

pub fn agent(name: &str) -> Actor {
    Actor::agent(payvy_store::DEFAULT_ORG, name)
}

pub async fn commit(
    state: &AppState,
    who: &Actor,
    name: &str,
    input: Value,
) -> Result<Value, CommandError> {
    commands::run(
        state,
        who,
        name,
        input,
        Mode::Commit {
            confirm_token: None,
        },
    )
    .await
}

/// Preview, then commit with the token the preview returned.
pub async fn confirm(
    state: &AppState,
    who: &Actor,
    name: &str,
    input: Value,
) -> Result<Value, CommandError> {
    let preview = commands::run(state, who, name, input.clone(), Mode::Preview).await?;
    let token = preview["confirm_token"]
        .as_str()
        .expect("a confirmed command returns a token")
        .to_owned();
    commands::run(
        state,
        who,
        name,
        input,
        Mode::Commit {
            confirm_token: Some(token),
        },
    )
    .await
}

pub async fn vendor(state: &AppState, who: &Actor, name: &str) -> String {
    let v = commit(
        state,
        who,
        "vendor.create",
        json!({ "name": name, "terms_days": 30 }),
    )
    .await
    .unwrap();
    v["result"]["id"].as_str().unwrap().to_owned()
}

pub async fn bill(
    state: &AppState,
    who: &Actor,
    vendor_id: &str,
    number: &str,
    cents: i64,
) -> String {
    let b = commit(
        state,
        who,
        "bill.create",
        json!({ "vendor_id": vendor_id, "invoice_number": number, "invoice_date": "2027-01-15", "amount_cents": cents }),
    )
    .await
    .unwrap();
    b["result"]["bill"]["id"].as_str().unwrap().to_owned()
}

pub async fn status(state: &AppState, who: &Actor, bill_id: &str) -> String {
    let b = commit(state, who, "bill.get", json!({ "bill_id": bill_id }))
        .await
        .unwrap();
    b["result"]["progress"]["status"]
        .as_str()
        .unwrap_or("closed")
        .to_owned()
}

/// Proposed by `by`, accepted by the person `robert`.
pub async fn set_workflow(state: &AppState, by: &Actor, vendor_id: Option<&str>, steps: Value) {
    let mut input = json!({ "workflow": { "steps": steps } });
    if let Some(v) = vendor_id {
        input["vendor_id"] = json!(v);
    }
    let p = commit(state, by, "workflow.propose", input).await.unwrap();
    let id = p["result"]["proposal_id"].as_str().unwrap().to_owned();
    commit(
        state,
        &person("robert"),
        "workflow.accept",
        json!({ "proposal_id": id }),
    )
    .await
    .unwrap();
}

pub const OPERATOR_KEY: &str = "test-operator-key-9876543210fedcba9876543210";

/// The same state in hosted mode: plan entitlements are enforced, and a
/// company with none stored is provisional.
pub fn hosted(state: &AppState) -> AppState {
    state.clone().with_operator_key(OPERATOR_KEY).hosted()
}

/// Sets a company's plan the way the management app does.
pub async fn entitle(
    state: &AppState,
    org: Uuid,
    reader: bool,
    payments: bool,
    version: i64,
) -> Result<Value, CommandError> {
    payvy_server::operator::run(
        state,
        "entitlement.set",
        json!({ "org_id": org, "reader": reader, "payments": payments, "version": version }),
        Mode::Commit {
            confirm_token: None,
        },
    )
    .await
}
