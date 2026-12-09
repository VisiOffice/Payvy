//! Outgoing webhooks against a fake receiver: a nudge lists event ids
//! and kinds, signed as Mercury signs; only a 2xx moves the cursor.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::post;
use payvy_server::commands::{CommandError, Mode};
use payvy_server::secrets::Sealer;
use payvy_server::{AppState, Bank};
use payvy_store::DEFAULT_ORG;
use serde_json::{Value, json};
use uuid::Uuid;

mod common;
use common::{TestDb, agent, commit, confirm, person, vendor};

#[derive(Default)]
struct Recv0 {
    hits: Vec<(Vec<(String, String)>, String)>,
    status: u16,
    hang: bool,
    redirect: bool,
    pause_state: Option<AppState>,
    pause_endpoint: Option<Uuid>,
}

#[derive(Clone, Default)]
struct Recv(Arc<Mutex<Recv0>>);

impl Recv {
    fn hits(&self) -> Vec<(Vec<(String, String)>, String)> {
        self.0.lock().unwrap().hits.clone()
    }
    fn set_status(&self, code: u16) {
        self.0.lock().unwrap().status = code;
    }
}

async fn hook(State(r): State<Recv>, headers: HeaderMap, body: String) -> (StatusCode, String) {
    let (status, hang, redirect, pause) = {
        let mut g = r.0.lock().unwrap();
        g.hits.push((
            headers
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_str().unwrap_or("").to_owned()))
                .collect(),
            body,
        ));
        (
            g.status,
            g.hang,
            g.redirect,
            g.pause_state.clone().zip(g.pause_endpoint),
        )
    };
    if let Some((state, endpoint)) = pause {
        // Pause the endpoint while this delivery is in flight.
        let _ = payvy_server::commands::run(
            &state,
            &person("robert"),
            "webhook.pause",
            json!({ "endpoint_id": endpoint }),
            Mode::Commit {
                confirm_token: None,
            },
        )
        .await;
    }
    if hang {
        tokio::time::sleep(Duration::from_secs(30)).await;
    }
    if redirect {
        return (StatusCode::FOUND, String::new());
    }
    (
        StatusCode::from_u16(status).unwrap(),
        "RECEIVER-MARKER-XYZ".into(),
    )
}

async fn setup() -> Option<(TestDb, Recv, String)> {
    let mut db = TestDb::new().await?;
    db.state = db.state.clone().with_bank(Bank {
        ramp: None,
        sealer: Sealer::from_hex(&"5a".repeat(32)).unwrap(),
        mercury_production: "http://127.0.0.1:1".into(),
        mercury_sandbox: "http://127.0.0.1:1".into(),
        rho_production: "http://127.0.0.1:1".into(),
        rho_sandbox: "http://127.0.0.1:1".into(),
        airwallex: payvy_server::AirwallexConfig::default(),
        webhook_base: None,
        outbound_ips: vec![],
    });
    let recv = Recv::default();
    recv.set_status(200);
    let app = axum::Router::new()
        .route("/hook", post(hook))
        .with_state(recv.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    Some((db, recv, base))
}

async fn create(db: &TestDb, url: &str, kinds: Value) -> (String, String) {
    let out = confirm(
        &db.state,
        &person("robert"),
        "webhook.create",
        json!({ "url": url, "kinds": kinds }),
    )
    .await
    .unwrap();
    (
        out["result"]["endpoint"]["id"].as_str().unwrap().to_owned(),
        out["result"]["secret"].as_str().unwrap().to_owned(),
    )
}

async fn tick(db: &TestDb) {
    // Past the event margin, then one worker pass.
    db.advance(1);
    payvy_server::webhook_worker::tick(&db.state).await.unwrap();
}

fn advance_minutes(db: &TestDb, minutes: i64) {
    *db.clock.lock().unwrap() += chrono::Duration::minutes(minutes);
}

async fn endpoint(db: &TestDb, id: &str) -> Value {
    let out = commit(&db.state, &person("robert"), "webhook.list", json!({}))
        .await
        .unwrap();
    out["result"]["endpoints"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["id"] == id)
        .cloned()
        .unwrap_or(Value::Null)
}

#[tokio::test]
async fn an_event_is_delivered_signed_and_the_cursor_advances() {
    let Some((db, recv, base)) = setup().await else {
        return;
    };
    let (id, secret) = create(&db, &format!("{base}/hook"), json!(["bill.*"])).await;

    // The secret is nowhere else: not in list, not in events.
    let listed = commit(&db.state, &person("robert"), "webhook.list", json!({}))
        .await
        .unwrap();
    assert!(!listed.to_string().contains(&secret));

    let v = vendor(&db.state, &person("robert"), "Hook Vendor").await;
    common::bill(&db.state, &agent("ap"), &v, "H-1", 1_000).await;
    tick(&db).await;

    let hits = recv.hits();
    assert_eq!(hits.len(), 1);
    let (headers, body) = &hits[0];
    let parsed: Value = serde_json::from_str(body).unwrap();
    let kinds: Vec<&str> = parsed["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["kind"].as_str().unwrap())
        .collect();
    assert!(kinds.contains(&"bill.created"), "{kinds:?}");
    assert!(
        parsed["events"]
            .as_array()
            .unwrap()
            .iter()
            .all(|e| e.get("payload").is_none() && e.get("actor").is_none())
    );
    let sig = headers
        .iter()
        .find(|(k, _)| k == "payvy-signature")
        .unwrap()
        .1
        .clone();
    let now = db.clock.lock().unwrap().timestamp();
    payvy_server::mercury_webhook::verify(&secret, &sig, body.as_bytes(), now).unwrap();
    assert_eq!(
        endpoint(&db, &id).await["delivered_through_id"],
        parsed["through_id"]
    );

    // The receiver's marker body is stored nowhere.
    let deliveries = commit(
        &db.state,
        &person("robert"),
        "webhook.deliveries",
        json!({ "endpoint_id": id }),
    )
    .await
    .unwrap();
    assert!(!deliveries.to_string().contains("RECEIVER-MARKER-XYZ"));
    assert_eq!(deliveries["result"]["deliveries"][0]["status"], "delivered");
    db.drop().await;
}

#[tokio::test]
async fn failures_retry_with_backoff_then_fail_and_resume() {
    let Some((db, recv, base)) = setup().await else {
        return;
    };
    let (id, _secret) = create(&db, &format!("{base}/hook"), json!([])).await;
    let v = vendor(&db.state, &person("robert"), "Retry Vendor").await;
    common::bill(&db.state, &agent("ap"), &v, "H-2", 1_000).await;

    recv.set_status(500);
    tick(&db).await;
    assert_eq!(recv.hits().len(), 1);
    let e = endpoint(&db, &id).await;
    assert_eq!(e["delivered_through_id"], 0);
    assert_eq!(e["consecutive_failures"], 1);

    // The next attempt after the backoff covers the same events.
    advance_minutes(&db, 2);
    payvy_server::webhook_worker::tick(&db.state).await.unwrap();
    assert_eq!(recv.hits().len(), 2);
    let first: Value = serde_json::from_str(&recv.hits()[0].1).unwrap();
    let second: Value = serde_json::from_str(&recv.hits()[1].1).unwrap();
    assert_eq!(first["through_id"], second["through_id"]);

    // Walk past 24 hours of failures: the endpoint stops.
    advance_minutes(&db, 24 * 60 + 10);
    payvy_server::webhook_worker::tick(&db.state).await.unwrap();
    assert_eq!(endpoint(&db, &id).await["status"], "failing");
    let hits_now = recv.hits().len();
    payvy_server::webhook_worker::tick(&db.state).await.unwrap();
    assert_eq!(recv.hits().len(), hits_now);

    // Resume delivers from the cursor, and a 200 advances it.
    recv.set_status(200);
    commit(
        &db.state,
        &person("robert"),
        "webhook.resume",
        json!({ "endpoint_id": id }),
    )
    .await
    .unwrap();
    tick(&db).await;
    assert!(
        endpoint(&db, &id).await["delivered_through_id"]
            .as_i64()
            .unwrap()
            > 0
    );
    db.drop().await;
}

#[tokio::test]
async fn seven_hundred_events_arrive_in_two_deliveries() {
    let Some((db, recv, base)) = setup().await else {
        return;
    };
    let (_id, _secret) = create(&db, &format!("{base}/hook"), json!([])).await;
    for i in 0..700 {
        commit(
            &db.state,
            &person("robert"),
            "vendor.create",
            json!({ "name": format!("Bulk {i}") }),
        )
        .await
        .unwrap();
    }
    tick(&db).await;
    // First tick claims one delivery of 500; the follow-up goes at once.
    payvy_server::webhook_worker::tick(&db.state).await.unwrap();
    let hits = recv.hits();
    assert!(hits.len() >= 2, "hits: {}", hits.len());
    let first: Value = serde_json::from_str(&hits[0].1).unwrap();
    assert_eq!(first["events"].as_array().unwrap().len(), 500);
    assert_eq!(first["more"], true);
    db.drop().await;
}

#[tokio::test]
async fn pause_during_a_delivery_moves_no_cursor() {
    let Some((db, recv, base)) = setup().await else {
        return;
    };
    let (id, _secret) = create(&db, &format!("{base}/hook"), json!([])).await;
    {
        let mut g = recv.0.lock().unwrap();
        g.pause_state = Some(db.state.clone());
        g.pause_endpoint = Some(Uuid::parse_str(&id).unwrap());
    }
    let v = vendor(&db.state, &person("robert"), "Pause Vendor").await;
    common::bill(&db.state, &agent("ap"), &v, "H-3", 1_000).await;
    tick(&db).await;
    assert_eq!(recv.hits().len(), 1);
    // The 200 was real, but the endpoint was paused mid-flight: the
    // cursor stays where it was.
    assert_eq!(endpoint(&db, &id).await["delivered_through_id"], 0);
    assert_eq!(endpoint(&db, &id).await["status"], "paused");
    db.drop().await;
}

#[tokio::test]
async fn rotation_signs_with_both_secrets_during_the_overlap() {
    let Some((db, recv, base)) = setup().await else {
        return;
    };
    let (id, old_secret) = create(&db, &format!("{base}/hook"), json!([])).await;
    let out = confirm(
        &db.state,
        &person("robert"),
        "webhook.rotate_secret",
        json!({ "endpoint_id": id }),
    )
    .await
    .unwrap();
    let new_secret = out["result"]["secret"].as_str().unwrap().to_owned();
    assert_ne!(old_secret, new_secret);

    let v = vendor(&db.state, &person("robert"), "Rotate Vendor").await;
    common::bill(&db.state, &agent("ap"), &v, "H-4", 1_000).await;
    // Minutes, not the tick helper's day: still inside the 24h overlap.
    advance_minutes(&db, 10);
    payvy_server::webhook_worker::tick(&db.state).await.unwrap();
    let (headers, body) = recv.hits().into_iter().last().unwrap();
    let sig = headers
        .iter()
        .find(|(k, _)| k == "payvy-signature")
        .unwrap()
        .1
        .clone();
    assert_eq!(sig.matches("v1=").count(), 2);
    let now = db.clock.lock().unwrap().timestamp();
    payvy_server::mercury_webhook::verify(&old_secret, &sig, body.as_bytes(), now).unwrap();
    payvy_server::mercury_webhook::verify(&new_secret, &sig, body.as_bytes(), now).unwrap();
    db.drop().await;
}

#[tokio::test]
async fn a_hang_times_out_and_a_redirect_is_not_followed() {
    let Some((db, recv, base)) = setup().await else {
        return;
    };
    let (id, _s) = create(&db, &format!("{base}/hook"), json!([])).await;
    let v = vendor(&db.state, &person("robert"), "Hang Vendor").await;
    common::bill(&db.state, &agent("ap"), &v, "H-5", 1_000).await;
    recv.0.lock().unwrap().hang = true;
    tick(&db).await;
    let d = commit(
        &db.state,
        &person("robert"),
        "webhook.deliveries",
        json!({ "endpoint_id": id }),
    )
    .await
    .unwrap();
    assert_eq!(d["result"]["deliveries"][0]["failure"], "timeout");

    recv.0.lock().unwrap().hang = false;
    recv.0.lock().unwrap().redirect = true;
    advance_minutes(&db, 2);
    payvy_server::webhook_worker::tick(&db.state).await.unwrap();
    let d = commit(
        &db.state,
        &person("robert"),
        "webhook.deliveries",
        json!({ "endpoint_id": id }),
    )
    .await
    .unwrap();
    let latest = &d["result"]["deliveries"][0];
    assert_eq!(latest["status"], "failed");
    assert_eq!(latest["status_code"], 302);
    db.drop().await;
}

#[tokio::test]
async fn refused_addresses_callers_and_the_eleventh_endpoint() {
    let Some((db, _recv, _base)) = setup().await else {
        return;
    };
    // Shape and address refusals at create.
    for url in [
        "http://hooks.example.com/x",
        "https://10.0.0.5/x",
        "https://192.168.1.1/x",
        "https://user:pass@203.0.113.9/x",
        "https://169.254.169.254/x",
    ] {
        let e = confirm(
            &db.state,
            &person("robert"),
            "webhook.create",
            json!({ "url": url }),
        )
        .await
        .unwrap_err();
        assert!(matches!(e, CommandError::Invalid(_)), "{url}: {e}");
    }
    // Callers: an agent, an OAuth connection, a non-Admin person.
    let e = commit(
        &db.state,
        &agent("bot"),
        "webhook.create",
        json!({ "url": "https://203.0.113.9/x" }),
    )
    .await
    .unwrap_err();
    assert!(matches!(e, CommandError::PersonOnly(_)), "{e}");
    let conn = payvy_server::Actor::connection(
        DEFAULT_ORG,
        Uuid::new_v4(),
        "oauth",
        vec!["prepare".into()],
    );
    let e = commit(&db.state, &conn, "webhook.list", json!({}))
        .await
        .unwrap_err();
    assert!(matches!(e, CommandError::PersonOnly(_)), "{e}");
    commit(&db.state, &person("admin"), "person.add",
        json!({ "email": "clerk@example.com", "name": "Clerk", "actor": "clerk", "roles": ["ap_clerk"] })).await.unwrap();
    let clerk = payvy_server::Actor::person(DEFAULT_ORG, "clerk");
    let e = commit(&db.state, &clerk, "webhook.list", json!({}))
        .await
        .unwrap_err();
    assert!(matches!(e, CommandError::Forbidden(_)), "{e}");

    // Preview of create changes nothing.
    let preview = payvy_server::commands::run(
        &db.state,
        &person("robert"),
        "webhook.create",
        json!({ "url": "https://203.0.113.9/x" }),
        Mode::Preview,
    )
    .await
    .unwrap();
    assert!(preview["confirm_token"].is_string());
    assert_eq!(endpoint(&db, "none").await, Value::Null);

    // Ten endpoints fit; the 11th is refused. Another company sees none.
    let mut first_id = String::new();
    for i in 0..10 {
        let (id, _) = create(&db, &format!("https://203.0.113.{}/x", 10 + i), json!([])).await;
        if i == 0 {
            first_id = id;
        }
    }
    let e = confirm(
        &db.state,
        &person("robert"),
        "webhook.create",
        json!({ "url": "https://203.0.113.99/x" }),
    )
    .await
    .unwrap_err();
    assert!(matches!(e, CommandError::Conflict(_)), "{e}");

    let other = db.add_org().await;
    let outsider = payvy_server::Actor::administrator(other, "robert");
    let list = commit(&db.state, &outsider, "webhook.list", json!({}))
        .await
        .unwrap();
    assert_eq!(list["result"]["endpoints"].as_array().unwrap().len(), 0);
    let e = commit(
        &db.state,
        &outsider,
        "webhook.pause",
        json!({ "endpoint_id": first_id }),
    )
    .await
    .unwrap_err();
    assert!(matches!(e, CommandError::NotFound(_)), "{e}");
    db.drop().await;
}

#[tokio::test]
async fn test_delivery_and_two_workers_one_delivery() {
    let Some((db, recv, base)) = setup().await else {
        return;
    };
    let (id, _s) = create(&db, &format!("{base}/hook"), json!([])).await;
    // Preview of the test sends nothing.
    let p = payvy_server::commands::run(
        &db.state,
        &person("robert"),
        "webhook.test",
        json!({ "endpoint_id": id }),
        Mode::Preview,
    )
    .await
    .unwrap();
    assert_eq!(p["result"]["would_send"], true);
    assert!(recv.hits().is_empty());

    let out = commit(
        &db.state,
        &person("robert"),
        "webhook.test",
        json!({ "endpoint_id": id }),
    )
    .await
    .unwrap();
    assert_eq!(out["result"]["status_code"], 200);
    let body: Value = serde_json::from_str(&recv.hits()[0].1).unwrap();
    assert_eq!(body["test"], true);
    assert_eq!(body["events"].as_array().unwrap().len(), 0);

    // Two workers ticking at once produce one delivery.
    let v = vendor(&db.state, &person("robert"), "Race Vendor").await;
    common::bill(&db.state, &agent("ap"), &v, "H-6", 1_000).await;
    db.advance(1);
    let (a, b) = tokio::join!(
        payvy_server::webhook_worker::tick(&db.state),
        payvy_server::webhook_worker::tick(&db.state)
    );
    a.unwrap();
    b.unwrap();
    assert_eq!(recv.hits().len(), 2); // the test + exactly one event delivery
    db.drop().await;
}

/// An endpoint that asks for one kind is not stuck behind a long run of
/// other kinds: the cursor steps past them, and the event it asked for
/// is delivered.
#[tokio::test]
async fn a_long_run_of_other_kinds_does_not_strand_a_subscription() {
    let Some((db, recv, base)) = setup().await else {
        return;
    };
    let (id, _secret) = create(&db, &format!("{base}/hook"), json!(["vendor.updated"])).await;
    let start = endpoint(&db, &id).await["delivered_through_id"]
        .as_i64()
        .unwrap();
    let mut last_vendor = String::new();
    for i in 0..600 {
        let out = commit(
            &db.state,
            &person("robert"),
            "vendor.create",
            json!({ "name": format!("Other {i}") }),
        )
        .await
        .unwrap();
        last_vendor = out["result"]["id"].as_str().unwrap().to_owned();
    }
    commit(
        &db.state,
        &person("robert"),
        "vendor.update",
        json!({ "vendor_id": last_vendor, "name": "Renamed" }),
    )
    .await
    .unwrap();
    for _ in 0..4 {
        tick(&db).await;
        advance_minutes(&db, 2);
    }
    let hits = recv.hits();
    assert_eq!(hits.len(), 1, "hits: {}", hits.len());
    let body: Value = serde_json::from_str(&hits[0].1).unwrap();
    let events = body["events"].as_array().unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["kind"], "vendor.updated");
    assert!(
        endpoint(&db, &id).await["delivered_through_id"]
            .as_i64()
            .unwrap()
            >= start + 601
    );
    db.drop().await;
}
