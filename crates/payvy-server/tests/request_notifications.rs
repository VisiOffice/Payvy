//! Workflow emails about requests (docs/requests.md, docs/notifications.md):
//! who hears about a request at each point, reminders, revisions, the
//! closing notices, and the outbox's recheck-before-send discipline.

mod common;
use chrono::Duration;
use common::*;
use payvy_server::{
    Actor,
    auth::Auth,
    commands::{self, CommandError, Mode},
    mailer::{Mail, Mailer},
    notification_worker,
};
use payvy_store::{self as store, DEFAULT_ORG};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use uuid::Uuid;

type Outbox = Arc<Mutex<Vec<Mail>>>;

fn member(name: &str) -> Actor {
    Actor::person(DEFAULT_ORG, name)
}

/// frank (Admin) and pat (Payment releaser) are the open pool; cora
/// (Approver) signs big requests; olive asks; ivan (Vendor owner only)
/// reviews security.
async fn setup() -> Option<(TestDb, Outbox)> {
    let mut db = TestDb::new().await?;
    let sent = Arc::new(Mutex::new(vec![]));
    db.state = db.state.clone().with_auth(Auth::new(
        "https://payvy.example",
        Mailer::Memory(sent.clone()),
    ));
    for (name, roles) in [
        ("frank", json!(["admin"])),
        ("pat", json!(["payment_releaser"])),
        ("cora", json!(["approver"])),
        ("olive", json!(["vendor_owner"])),
        ("ivan", json!(["vendor_owner"])),
    ] {
        commit(
            &db.state,
            &person("operator"),
            "person.add",
            json!({"name": name, "actor": name, "email": format!("{name}@example.com"), "roles": roles}),
        )
        .await
        .unwrap();
    }
    Some((db, sent))
}

async fn enabled(db: &TestDb, on: bool) {
    commit(
        &db.state,
        &person("operator"),
        "notification.configure",
        json!({"enabled": on, "reminders": true}),
    )
    .await
    .unwrap();
}

fn def(mode: &str) -> Value {
    json!({
        "sections": [{"id": "data", "title": "Data", "fields": [
            {"id": "confidential", "label": "Confidential data?", "type": "yes_no", "required": true}
        ]}],
        "steps": [
            {"id": "security", "label": "Security review", "approvers": ["ivan"],
             "when": {"field": "confidential", "op": "eq", "value": true}},
            {"id": "finance", "label": "Finance"},
            {"id": "cfo", "label": "CFO", "approvers": ["cora"], "min_amount_cents": 1_000_000}
        ],
        "complete": {"mode": mode}
    })
}

async fn workflow(db: &TestDb, mode: &str) -> String {
    commit(
        &db.state,
        &member("frank"),
        "request_workflow.save",
        json!({"name": "Vendor intake", "outcome": "new_vendor", "definition": def(mode)}),
    )
    .await
    .unwrap()["result"]["workflow"]["id"]
        .as_str()
        .unwrap()
        .to_owned()
}

async fn run(db: &TestDb, who: &str, name: &str, input: Value) -> Result<Value, CommandError> {
    commit(&db.state, &member(who), name, input)
        .await
        .map(|v| v["result"].clone())
}

/// olive asks for a vendor and submits it.
async fn submitted(db: &TestDb, wf: &str, vendor: &str, confidential: bool) -> Uuid {
    let r = run(
        db,
        "olive",
        "request.create",
        json!({"workflow_id": wf, "core": {"purpose": "Launch work", "vendor_name": vendor,
               "email": format!("ap@{}.com", vendor.to_lowercase()),
               "expected_amount_cents": 50_000, "spend_kind": "one_time"},
               "answers": {"confidential": confidential}}),
    )
    .await
    .unwrap();
    let id: Uuid = r["request"]["id"].as_str().unwrap().parse().unwrap();
    run(db, "olive", "request.submit", json!({"request_id": id}))
        .await
        .unwrap();
    id
}

async fn approve(db: &TestDb, who: &str, id: Uuid, step: &str) {
    run(
        db,
        who,
        "request.approve",
        json!({"request_id": id, "step_id": step}),
    )
    .await
    .unwrap();
}

async fn history(db: &TestDb, id: Uuid) -> Vec<store::RequestNotification> {
    let mut tx = db.state.store.begin(DEFAULT_ORG).await.unwrap();
    store::request_notification_history(&mut tx, id)
        .await
        .unwrap()
}

async fn queue(db: &TestDb, id: Uuid) -> Result<Vec<Uuid>, CommandError> {
    commit(
        &db.state,
        &agent("notifications"),
        "request_notification.queue",
        json!({"request_id": id}),
    )
    .await
    .map(|v| serde_json::from_value(v["result"]["queued"].clone()).unwrap())
}

async fn deliver(db: &TestDb, id: Uuid) -> Result<Value, CommandError> {
    commit(
        &db.state,
        &agent("notifications"),
        "request_notification.deliver",
        json!({"notification_id": id}),
    )
    .await
    .map(|v| v["result"]["notification"].clone())
}

/// Takes the mail sent so far, as (recipient, subject, text), sorted.
fn drain(sent: &Outbox) -> Vec<(String, String, String)> {
    let mut out: Vec<_> = sent
        .lock()
        .unwrap()
        .drain(..)
        .map(|m| (m.to, m.subject, m.text))
        .collect();
    out.sort();
    out
}

fn to(mail: &[(String, String, String)]) -> Vec<&str> {
    mail.iter().map(|(t, _, _)| t.as_str()).collect()
}

#[tokio::test]
async fn reviewers_hear_only_about_the_step_they_are_on() {
    let Some((db, sent)) = setup().await else {
        return;
    };
    enabled(&db, true).await;
    let wf = workflow(&db, "manual").await;
    let id = submitted(&db, &wf, "Acme", true).await;

    // Security applies and comes first: only ivan, a Vendor owner named on
    // it. Not the open pool on Finance, nor cora on the skipped CFO step.
    notification_worker::tick(&db.state).await.unwrap();
    let mail = drain(&sent);
    assert_eq!(to(&mail), ["ivan@example.com"]);
    let (_, subject, text) = &mail[0];
    assert_eq!(subject, "Request approval needed · Payvy");
    assert!(text.contains("approval for Security review on a Vendor intake request (Acme, $500.00), requested by olive."), "{text}");
    assert!(text.contains(&format!("https://payvy.example/requests/{id}")));
    assert!(text.contains("does not approve the request"));
    // Nothing new is due on the next pass.
    notification_worker::tick(&db.state).await.unwrap();
    assert!(drain(&sent).is_empty());

    // Then Finance: anyone in the open pool.
    approve(&db, "ivan", id, "security").await;
    notification_worker::tick(&db.state).await.unwrap();
    assert_eq!(to(&drain(&sent)), ["frank@example.com", "pat@example.com"]);
    db.drop().await;
}

#[tokio::test]
async fn reminders_are_spaced_and_cancelled_once_the_step_is_done() {
    let Some((db, sent)) = setup().await else {
        return;
    };
    enabled(&db, true).await;
    let wf = workflow(&db, "manual").await;
    let id = submitted(&db, &wf, "Acme", false).await;
    notification_worker::tick(&db.state).await.unwrap();
    assert_eq!(drain(&sent).len(), 2);

    // Not before 48 hours.
    *db.clock.lock().unwrap() += Duration::hours(47);
    assert!(matches!(
        queue(&db, id).await,
        Err(CommandError::Conflict(_))
    ));
    *db.clock.lock().unwrap() += Duration::hours(1);
    let reminders = queue(&db, id).await.unwrap();
    assert_eq!(reminders.len(), 2);

    // frank approves before the reminders go: both are cancelled, his too.
    approve(&db, "frank", id, "finance").await;
    for n in reminders {
        let out = deliver(&db, n).await.unwrap();
        assert_eq!(out["status"], "cancelled");
        assert_eq!(out["reason"], "no_longer_actionable");
        assert_eq!(out["reminder"], 1);
    }
    // Approved: whoever can complete it hears next, and the requester, a
    // Vendor owner, doesn't.
    notification_worker::tick(&db.state).await.unwrap();
    let mail = drain(&sent);
    assert_eq!(to(&mail), ["frank@example.com", "pat@example.com"]);
    assert_eq!(mail[0].1, "Request ready to complete · Payvy");
    assert!(mail[0].2.contains("Open the request to create the vendor"));
    // Completing isn't reminded.
    db.advance(5);
    assert!(matches!(
        queue(&db, id).await,
        Err(CommandError::Conflict(_))
    ));
    db.drop().await;
}

#[tokio::test]
async fn a_send_back_tells_the_requester_and_resubmission_starts_notices_over() {
    let Some((db, sent)) = setup().await else {
        return;
    };
    enabled(&db, true).await;
    let wf = workflow(&db, "manual").await;
    let id = submitted(&db, &wf, "Acme", false).await;
    notification_worker::tick(&db.state).await.unwrap();
    drain(&sent);

    run(
        &db,
        "pat",
        "request.send_back",
        json!({"request_id": id, "note": "Add the contract\u{7} term"}),
    )
    .await
    .unwrap();
    notification_worker::tick(&db.state).await.unwrap();
    let mail = drain(&sent);
    assert_eq!(to(&mail), ["olive@example.com"]);
    assert_eq!(mail[0].1, "Request sent back for changes · Payvy");
    assert!(
        mail[0].2.contains(
            "pat sent back your Vendor intake request (Acme): \"Add the contract term\"."
        ),
        "{}",
        mail[0].2
    );

    // Revision 2: the reviewers are told again.
    run(&db, "olive", "request.submit", json!({"request_id": id}))
        .await
        .unwrap();
    notification_worker::tick(&db.state).await.unwrap();
    assert_eq!(to(&drain(&sent)), ["frank@example.com", "pat@example.com"]);
    let h = history(&db, id).await;
    assert_eq!(h.iter().filter(|n| n.revision == 2).count(), 2);
    assert_eq!(h.iter().filter(|n| n.kind == "sent_back").count(), 1);
    db.drop().await;
}

#[tokio::test]
async fn closing_notices_go_to_the_requester_never_to_whoever_closed_it() {
    let Some((db, sent)) = setup().await else {
        return;
    };
    enabled(&db, true).await;
    let manual = workflow(&db, "manual").await;

    // Manual: pat completes; olive hears, pat doesn't.
    let id = submitted(&db, &manual, "Acme", false).await;
    approve(&db, "frank", id, "finance").await;
    notification_worker::tick(&db.state).await.unwrap();
    drain(&sent);
    run(&db, "pat", "request.complete", json!({"request_id": id}))
        .await
        .unwrap();
    let closing: Vec<_> = history(&db, id)
        .await
        .into_iter()
        .filter(|n| n.kind == "completed")
        .map(|n| n.actor)
        .collect();
    assert_eq!(closing, ["olive"]);
    notification_worker::tick(&db.state).await.unwrap();
    let mail = drain(&sent);
    assert_eq!(to(&mail), ["olive@example.com"]);
    assert_eq!(mail[0].1, "Request completed · Payvy");
    assert!(
        mail[0].2.contains(
            "pat completed your Vendor intake request (Acme). The vendor has been created."
        ),
        "{}",
        mail[0].2
    );

    // Auto: the last approval completes it; nobody is asked to complete.
    let auto = workflow(&db, "auto").await;
    let id = submitted(&db, &auto, "Bolt", false).await;
    notification_worker::tick(&db.state).await.unwrap();
    drain(&sent);
    approve(&db, "frank", id, "finance").await;
    notification_worker::tick(&db.state).await.unwrap();
    let mail = drain(&sent);
    assert_eq!(to(&mail), ["olive@example.com"]);
    assert_eq!(mail[0].1, "Request completed · Payvy");
    assert!(!history(&db, id).await.iter().any(|n| n.kind == "complete"));

    // Declined, with the reason.
    let id = submitted(&db, &manual, "Crux", false).await;
    run(
        &db,
        "frank",
        "request.decline",
        json!({"request_id": id, "reason": "We have a supplier"}),
    )
    .await
    .unwrap();
    notification_worker::tick(&db.state).await.unwrap();
    let mail: Vec<_> = drain(&sent)
        .into_iter()
        .filter(|m| m.1.contains("declined"))
        .collect();
    assert_eq!(to(&mail), ["olive@example.com"]);
    assert!(
        mail[0]
            .2
            .contains("frank declined your Vendor intake request (Crux): \"We have a supplier\".")
    );

    // Requests closed while notifications were off are never backfilled.
    enabled(&db, false).await;
    let quiet = submitted(&db, &manual, "Dune", false).await;
    run(
        &db,
        "frank",
        "request.decline",
        json!({"request_id": quiet, "reason": "No"}),
    )
    .await
    .unwrap();
    enabled(&db, true).await;
    notification_worker::tick(&db.state).await.unwrap();
    assert!(history(&db, quiet).await.is_empty());
    assert!(drain(&sent).is_empty());
    db.drop().await;
}

#[tokio::test]
async fn a_removed_or_downgraded_person_is_not_emailed() {
    let Some((db, sent)) = setup().await else {
        return;
    };
    enabled(&db, true).await;
    let wf = workflow(&db, "manual").await;
    let id = submitted(&db, &wf, "Acme", false).await;
    let ids = queue(&db, id).await.unwrap();
    assert_eq!(ids.len(), 2);
    // Another Admin, so frank isn't the last one who can sign in.
    commit(
        &db.state,
        &person("operator"),
        "person.add",
        json!({"name": "ada", "actor": "ada", "email": "ada@example.com", "roles": ["admin"]}),
    )
    .await
    .unwrap();
    commit(
        &db.state,
        &person("operator"),
        "person.set_roles",
        json!({"actor": "pat", "roles": ["approver"]}),
    )
    .await
    .unwrap();
    commit(
        &db.state,
        &person("operator"),
        "person.remove",
        json!({"actor": "frank"}),
    )
    .await
    .unwrap();
    for n in ids {
        assert_eq!(deliver(&db, n).await.unwrap()["status"], "cancelled");
    }
    assert!(drain(&sent).is_empty());
    db.drop().await;
}

#[tokio::test]
async fn vendor_owners_other_companies_and_interrupted_sends_are_kept_out() {
    let Some((db, sent)) = setup().await else {
        return;
    };
    enabled(&db, true).await;
    let wf = workflow(&db, "manual").await;
    let id = submitted(&db, &wf, "Acme", true).await;
    let ids = queue(&db, id).await.unwrap();

    // A Vendor owner, even one party to the request, never sees who was
    // emailed, and can't queue or send.
    for (name, input) in [
        ("request_notification.list", json!({"request_id": id})),
        ("request_notification.queue", json!({"request_id": id})),
        (
            "request_notification.deliver",
            json!({"notification_id": ids[0]}),
        ),
    ] {
        assert!(
            matches!(
                run(&db, "olive", name, input).await,
                Err(CommandError::Forbidden(_))
            ),
            "{name}"
        );
    }
    let listed = run(
        &db,
        "frank",
        "request_notification.list",
        json!({"request_id": id}),
    )
    .await
    .unwrap();
    assert_eq!(listed["notifications"][0]["actor"], "ivan");

    // Another company sees nothing.
    let other = db.add_org().await;
    assert!(matches!(
        commit(
            &db.state,
            &Actor::agent(other, "notifications"),
            "request_notification.deliver",
            json!({"notification_id": ids[0]}),
        )
        .await,
        Err(CommandError::NotFound(_))
    ));
    assert!(matches!(
        commit(
            &db.state,
            &Actor::administrator(other, "admin"),
            "request_notification.list",
            json!({"request_id": id}),
        )
        .await,
        Err(CommandError::NotFound(_))
    ));

    // A preview sends nothing.
    commands::run(
        &db.state,
        &agent("notifications"),
        "request_notification.deliver",
        json!({"notification_id": ids[0]}),
        Mode::Preview,
    )
    .await
    .unwrap();
    assert!(drain(&sent).is_empty());

    // A send interrupted after its claim settles as unknown and is never
    // sent again or reminded.
    let mut tx = db.state.store.begin(DEFAULT_ORG).await.unwrap();
    store::claim_request_notification(&mut tx, ids[0], (db.state.clock)())
        .await
        .unwrap();
    tx.commit().await.unwrap();
    assert!(deliver(&db, ids[0]).await.is_err());
    *db.clock.lock().unwrap() += Duration::minutes(6);
    assert_eq!(deliver(&db, ids[0]).await.unwrap()["status"], "unknown");
    db.advance(5);
    notification_worker::tick(&db.state).await.unwrap();
    assert!(drain(&sent).is_empty());
    assert_eq!(history(&db, id).await.len(), 1);
    db.drop().await;
}

#[tokio::test]
async fn rate_limits_back_off_and_uncertain_sends_are_never_replayed() {
    use axum::{Router, http::StatusCode, routing::post};
    use std::sync::atomic::{AtomicU16, AtomicUsize, Ordering};
    let Some((mut db, _)) = setup().await else {
        return;
    };
    let status = Arc::new(AtomicU16::new(429));
    let calls = Arc::new(AtomicUsize::new(0));
    let (s, c) = (status.clone(), calls.clone());
    let app = Router::new().route(
        "/v2/email/outbound-emails",
        post(move || {
            let (s, c) = (s.clone(), c.clone());
            async move {
                c.fetch_add(1, Ordering::SeqCst);
                (
                    StatusCode::from_u16(s.load(Ordering::SeqCst)).unwrap(),
                    "secret-provider-detail",
                )
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let mut mailer = Mailer::ses("us-east-1", "fake", "fake", "payvy@example.com").unwrap();
    if let Mailer::Ses { endpoint, .. } = &mut mailer {
        *endpoint = format!("http://{addr}");
    }
    db.state = db
        .state
        .clone()
        .with_auth(Auth::new("https://payvy.example", mailer));
    enabled(&db, true).await;
    let wf = workflow(&db, "manual").await;

    // Rate limited: queued again with a retry time, sent once it's due.
    let id = submitted(&db, &wf, "Acme", true).await;
    let ids = queue(&db, id).await.unwrap();
    let out = deliver(&db, ids[0]).await.unwrap();
    assert_eq!(out["status"], "queued");
    assert_eq!(out["reason"], "rate_limited");
    assert!(deliver(&db, ids[0]).await.is_err());
    *db.clock.lock().unwrap() += Duration::minutes(2);
    status.store(200, Ordering::SeqCst);
    assert_eq!(deliver(&db, ids[0]).await.unwrap()["status"], "sent");

    // Uncertain: settled as unknown, never tried again; the provider's
    // words stay out of history.
    status.store(500, Ordering::SeqCst);
    let id = submitted(&db, &wf, "Bolt", true).await;
    let ids = queue(&db, id).await.unwrap();
    let out = deliver(&db, ids[0]).await.unwrap();
    assert_eq!(out["status"], "unknown");
    assert!(!out.to_string().contains("secret-provider"));
    assert!(deliver(&db, ids[0]).await.is_err());
    notification_worker::tick(&db.state).await.unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    server.abort();
    db.drop().await;
}
