//! The vendor portal's groundwork: contacts a person adds, invitations and
//! sign-in links, portal sessions, and the wall between the portal and the
//! company app. Through the real router where a browser would go.

use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use base64::Engine;
use chrono::{DateTime, Duration, NaiveDate, Utc};
use http_body_util::BodyExt;
use payvy_domain::commands::COMMANDS;
use payvy_domain::permissions::Permission;
use payvy_server::auth::{Auth, CLIENT_HEADER};
use payvy_server::commands::{self, CommandError, Mode};
use payvy_server::mailer::{Mail, Mailer};
use payvy_server::portal::Portal;
use payvy_server::{Actor, hash_key, new_api_key};
use payvy_store::{self as store, ActorKind, DEFAULT_ORG, ExtractionRead, NewExtraction};
use serde_json::{Value, json};
use sqlx::Connection;
use tower::ServiceExt;
use uuid::Uuid;

mod common;
use common::{TestDb, agent, bill, commit, confirm, person, set_workflow, vendor};

const APP: &str = "https://app.example.com";
const PORTAL: &str = "https://vendors.example.com";

async fn db() -> Option<(TestDb, Arc<Mutex<Vec<Mail>>>)> {
    let mut db = TestDb::new().await?;
    let sent = Arc::new(Mutex::new(Vec::new()));
    db.state = db
        .state
        .clone()
        .with_auth(Auth::new(APP, Mailer::Memory(sent.clone())))
        .with_portal(Portal::new(PORTAL).unwrap());
    Some((db, sent))
}

struct Res {
    status: StatusCode,
    cookie: Option<String>,
    body: Value,
}

async fn call(db: &TestDb, req: Request<Body>) -> Res {
    let res = payvy_server::router(db.state.clone())
        .oneshot(req)
        .await
        .unwrap();
    let status = res.status();
    let cookie = res
        .headers()
        .get(header::SET_COOKIE)
        .map(|v| v.to_str().unwrap().to_owned());
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    Res {
        status,
        cookie,
        body: serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    }
}

fn post(path: &str, body: Value) -> Request<Body> {
    Request::post(path)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}

/// A portal command, as the portal page sends it.
fn portal_call(cookie: &str, name: &str, input: Value) -> Request<Body> {
    Request::post(format!("/portal/api/commands/{name}"))
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::COOKIE, cookie)
        .header(CLIENT_HEADER, "portal")
        .body(Body::from(json!({ "input": input }).to_string()))
        .unwrap()
}

async fn ask_for_link(db: &TestDb, email: &str) -> Res {
    call(db, post("/portal/auth/link", json!({ "email": email }))).await
}

/// Mail is sent in the background (sign-in) or after the commit
/// (invitations); wait for it.
async fn mails(sent: &Arc<Mutex<Vec<Mail>>>, n: usize) -> Vec<Mail> {
    for _ in 0..100 {
        if sent.lock().unwrap().len() >= n {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    sent.lock().unwrap().clone()
}

/// Gives the background a moment, then what was sent.
async fn settled(sent: &Arc<Mutex<Vec<Mail>>>) -> Vec<Mail> {
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    sent.lock().unwrap().clone()
}

fn token_in(mail: &Mail) -> String {
    let at = mail.text.find("#token=").expect("a link") + "#token=".len();
    mail.text[at..at + 64].to_owned()
}

fn minutes(db: &TestDb, n: i64) {
    *db.clock.lock().unwrap() += Duration::minutes(n);
}

async fn portal_on(db: &TestDb) {
    commit(
        &db.state,
        &person("robert"),
        "vendor_portal.configure",
        json!({ "enabled": true }),
    )
    .await
    .unwrap();
}

async fn add_contact(db: &TestDb, vendor_id: &str, email: &str) -> String {
    let c = commit(
        &db.state,
        &person("robert"),
        "vendor.contact_add",
        json!({ "vendor_id": vendor_id, "email": email, "name": "Pat Vendor" }),
    )
    .await
    .unwrap();
    c["result"]["contact"]["id"].as_str().unwrap().to_owned()
}

/// Invites the contact and returns the emailed token.
async fn invite(db: &TestDb, sent: &Arc<Mutex<Vec<Mail>>>, contact: &str) -> String {
    let before = sent.lock().unwrap().len();
    commit(
        &db.state,
        &person("robert"),
        "vendor.portal_invite",
        json!({ "contact_id": contact }),
    )
    .await
    .unwrap();
    token_in(&mails(sent, before + 1).await[before])
}

async fn open(db: &TestDb, token: &str) -> Res {
    call(db, post("/portal/auth/session", json!({ "token": token }))).await
}

/// `payvy_portal_session=...` from a Set-Cookie header.
fn session(res: &Res) -> String {
    assert_eq!(res.status, StatusCode::OK, "{}", res.body);
    res.cookie
        .as_deref()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned()
}

/// A vendor with a contact signed in to the portal: (vendor, contact, cookie).
async fn signed_in(
    db: &TestDb,
    sent: &Arc<Mutex<Vec<Mail>>>,
    vendor_name: &str,
    email: &str,
) -> (String, String, String) {
    let v = vendor(&db.state, &person("robert"), vendor_name).await;
    let c = add_contact(db, &v, email).await;
    let token = invite(db, sent, &c).await;
    let cookie = session(&open(db, &token).await);
    (v, c, cookie)
}

async fn whoami(db: &TestDb, cookie: &str) -> Res {
    call(db, portal_call(cookie, "portal.whoami", json!({}))).await
}

fn uuid(s: &str) -> Uuid {
    s.parse().unwrap()
}

#[tokio::test]
async fn an_invitation_opens_once_and_starts_a_portal_session() {
    let Some((db, sent)) = db().await else { return };
    portal_on(&db).await;
    commit(
        &db.state,
        &person("robert"),
        "vendor_portal.configure",
        json!({ "enabled": true, "sender_name": "Acme Payables", "reply_to": "AP@acme.example" }),
    )
    .await
    .unwrap();
    let v = vendor(&db.state, &person("robert"), "Quarry Supply").await;
    let c = add_contact(&db, &v, " Pat@Quarry.Example ").await;

    commit(
        &db.state,
        &person("robert"),
        "vendor.portal_invite",
        json!({ "contact_id": c }),
    )
    .await
    .unwrap();
    let mail = mails(&sent, 1).await.remove(0);
    assert_eq!(mail.to, "pat@quarry.example");
    assert_eq!(mail.from_name.as_deref(), Some("Acme Payables"));
    assert_eq!(mail.reply_to.as_deref(), Some("ap@acme.example"));
    assert!(
        mail.text
            .contains(&format!("{PORTAL}/portal/sign-in#token=")),
        "{}",
        mail.text
    );
    assert!(mail.text.contains("7 days"), "{}", mail.text);
    let token = token_in(&mail);

    let res = open(&db, &token).await;
    assert_eq!(res.status, StatusCode::OK, "{}", res.body);
    assert_eq!(res.body["vendor"]["name"], "Quarry Supply");
    assert_eq!(res.body["company"]["name"], "Default");
    assert_eq!(res.body["contact"]["email"], "pat@quarry.example");
    let set = res.cookie.clone().unwrap();
    assert!(set.starts_with("payvy_portal_session="), "{set}");
    for part in [
        "HttpOnly",
        "Secure",
        "SameSite=Lax",
        "Path=/portal",
        "Max-Age=43200",
    ] {
        assert!(set.contains(part), "{part} missing from {set}");
    }
    let cookie = session(&res);
    let me = whoami(&db, &cookie).await;
    assert_eq!(me.status, StatusCode::OK, "{}", me.body);
    assert_eq!(me.body["result"]["vendor"]["name"], "Quarry Supply");

    // Once only.
    let again = open(&db, &token).await;
    assert_eq!(again.status, StatusCode::UNAUTHORIZED);
    assert_eq!(again.body["error"]["code"], "link_expired");

    // The sign-in is the contact's event, on the vendor's page.
    let listed = commit(
        &db.state,
        &person("robert"),
        "vendor.contacts",
        json!({ "vendor_id": v }),
    )
    .await
    .unwrap();
    let contact = &listed["result"]["contacts"][0];
    assert!(contact["last_signed_in_at"].is_string(), "{contact}");
    assert!(contact["invitation_open_until"].is_null(), "{contact}");
    assert_eq!(
        listed["result"]["portal"],
        json!({ "enabled": true, "available": true })
    );
    let activity = listed["result"]["activity"].as_array().unwrap();
    let kinds: Vec<&str> = activity
        .iter()
        .map(|e| e["kind"].as_str().unwrap())
        .collect();
    assert_eq!(
        kinds,
        [
            "portal.signed_in",
            "vendor.portal_invited",
            "vendor.contact_added"
        ]
    );
    assert_eq!(activity[0]["actor"], format!("vendor_contact:{c}"));
    assert_eq!(activity[0]["payload"]["via"], "invite");

    // Signing out ends the session and is recorded.
    let out = call(
        &db,
        Request::delete("/portal/auth/session")
            .header(header::COOKIE, &cookie)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(out.status, StatusCode::NO_CONTENT);
    assert_eq!(whoami(&db, &cookie).await.status, StatusCode::UNAUTHORIZED);
    db.drop().await;
}

#[tokio::test]
async fn invitations_last_seven_days_and_a_new_one_replaces_the_old() {
    let Some((db, sent)) = db().await else { return };
    portal_on(&db).await;
    let v = vendor(&db.state, &person("robert"), "Quarry Supply").await;
    let c = add_contact(&db, &v, "pat@quarry.example").await;

    let first = invite(&db, &sent, &c).await;
    let second = invite(&db, &sent, &c).await;
    assert_eq!(open(&db, &first).await.status, StatusCode::UNAUTHORIZED);

    db.advance(7);
    minutes(&db, 1);
    let late = open(&db, &second).await;
    assert_eq!(late.status, StatusCode::UNAUTHORIZED);
    assert_eq!(late.body["error"]["code"], "link_expired");

    let third = invite(&db, &sent, &c).await;
    db.advance(6);
    session(&open(&db, &third).await);
    db.drop().await;
}

#[tokio::test]
async fn asking_for_a_link_answers_the_same_for_any_address() {
    let Some((db, sent)) = db().await else { return };
    portal_on(&db).await;
    let v = vendor(&db.state, &person("robert"), "Quarry Supply").await;
    add_contact(&db, &v, "pat@quarry.example").await;
    // A person at the company, not a vendor contact: no portal link.
    commit(
        &db.state,
        &person("robert"),
        "person.add",
        json!({ "email": "clerk@acme.example", "name": "Clerk" }),
    )
    .await
    .unwrap();
    // A contact who may not sign in.
    commit(
        &db.state,
        &person("robert"),
        "vendor.contact_add",
        json!({ "vendor_id": v, "email": "noaccess@quarry.example", "name": "No", "portal_access": false }),
    )
    .await
    .unwrap();

    let known = ask_for_link(&db, "PAT@quarry.example").await;
    let unknown = ask_for_link(&db, "nobody@quarry.example").await;
    let person_address = ask_for_link(&db, "clerk@acme.example").await;
    let no_access = ask_for_link(&db, "noaccess@quarry.example").await;
    for other in [&unknown, &person_address, &no_access] {
        assert_eq!(known.status, other.status);
        assert_eq!(known.body, other.body);
        assert_eq!(known.cookie, other.cookie);
    }
    assert_eq!(known.status, StatusCode::ACCEPTED);

    let sent_now = settled(&sent).await;
    assert_eq!(sent_now.len(), 1, "only the contact gets a link");
    assert_eq!(sent_now[0].to, "pat@quarry.example");
    assert!(sent_now[0].text.contains("30 minutes"));
    let token = token_in(&sent_now[0]);

    // Thirty minutes, once.
    minutes(&db, 31);
    assert_eq!(open(&db, &token).await.status, StatusCode::UNAUTHORIZED);
    ask_for_link(&db, "pat@quarry.example").await;
    let fresh = token_in(&mails(&sent, 2).await[1]);
    minutes(&db, 29);
    let res = open(&db, &fresh).await;
    session(&res);
    assert_eq!(open(&db, &fresh).await.status, StatusCode::UNAUTHORIZED);

    // Not an email at all is the only different answer.
    assert_eq!(
        ask_for_link(&db, "not an address").await.status,
        StatusCode::BAD_REQUEST
    );
    db.drop().await;
}

#[tokio::test]
async fn asking_is_rate_limited_per_address_and_per_client() {
    let Some((db, sent)) = db().await else { return };
    portal_on(&db).await;
    let v = vendor(&db.state, &person("robert"), "Quarry Supply").await;
    add_contact(&db, &v, "pat@quarry.example").await;

    for _ in 0..8 {
        let res = ask_for_link(&db, "pat@quarry.example").await;
        // The address limit is silent: the answer stays the same.
        assert_eq!(res.status, StatusCode::ACCEPTED);
    }
    assert_eq!(settled(&sent).await.len(), 5);

    let from = |n: usize| {
        Request::post("/portal/auth/link")
            .header(header::CONTENT_TYPE, "application/json")
            .header("x-forwarded-for", "203.0.113.50")
            .body(Body::from(
                json!({ "email": format!("someone{n}@example.com") }).to_string(),
            ))
            .unwrap()
    };
    let mut limited = None;
    for n in 0..40 {
        if call(&db, from(n)).await.status == StatusCode::TOO_MANY_REQUESTS {
            limited = Some(n);
            break;
        }
    }
    assert_eq!(limited, Some(30), "one client asks 30 times per window");
    // Another client isn't held up by it.
    assert_eq!(
        ask_for_link(&db, "pat@quarry.example").await.status,
        StatusCode::ACCEPTED
    );
    db.drop().await;
}

#[tokio::test]
async fn sessions_end_after_an_idle_hour_and_after_twelve_hours() {
    let Some((db, sent)) = db().await else { return };
    portal_on(&db).await;
    let (_, _, cookie) = signed_in(&db, &sent, "Quarry Supply", "pat@quarry.example").await;

    // Used every 50 minutes, it lasts until 12 hours after it started.
    for _ in 0..14 {
        minutes(&db, 50);
        assert_eq!(whoami(&db, &cookie).await.status, StatusCode::OK);
    }
    minutes(&db, 50);
    assert_eq!(whoami(&db, &cookie).await.status, StatusCode::UNAUTHORIZED);

    let (_, _, idle) = signed_in(&db, &sent, "Granite Co", "lee@granite.example").await;
    minutes(&db, 59);
    assert_eq!(whoami(&db, &idle).await.status, StatusCode::OK);
    minutes(&db, 61);
    let res = whoami(&db, &idle).await;
    assert_eq!(res.status, StatusCode::UNAUTHORIZED);
    assert_eq!(res.body["error"]["code"], "signed_out");
    db.drop().await;
}

#[tokio::test]
async fn a_removed_contact_or_one_without_access_is_cut_off_at_once() {
    let Some((db, sent)) = db().await else { return };
    portal_on(&db).await;
    let (v, c, cookie) = signed_in(&db, &sent, "Quarry Supply", "pat@quarry.example").await;
    let unused = invite(&db, &sent, &c).await;

    let removed = commit(
        &db.state,
        &person("robert"),
        "vendor.contact_remove",
        json!({ "contact_id": c }),
    )
    .await
    .unwrap();
    assert_eq!(removed["events"], json!(["vendor.contact_removed"]));
    assert_eq!(removed["result"]["ended"]["sessions_ended"], 1);
    assert_eq!(removed["result"]["ended"]["links_revoked"], 1);
    assert_eq!(whoami(&db, &cookie).await.status, StatusCode::UNAUTHORIZED);
    assert_eq!(open(&db, &unused).await.status, StatusCode::UNAUTHORIZED);
    // Asking for a link sends nothing now.
    let before = sent.lock().unwrap().len();
    ask_for_link(&db, "pat@quarry.example").await;
    assert_eq!(settled(&sent).await.len(), before);
    // Removing twice is not a quiet success.
    assert!(matches!(
        commit(
            &db.state,
            &person("robert"),
            "vendor.contact_remove",
            json!({ "contact_id": c }),
        )
        .await,
        Err(CommandError::Conflict(_))
    ));
    // The address can be added again, as a new contact with no old sessions.
    let again = add_contact(&db, &v, "pat@quarry.example").await;
    assert_ne!(again, c);

    // Stopping access works the same way, and starting it again lets the
    // contact ask for a link.
    let (_, c2, cookie2) = signed_in(&db, &sent, "Granite Co", "lee@granite.example").await;
    let link = invite(&db, &sent, &c2).await;
    let off = commit(
        &db.state,
        &person("robert"),
        "vendor.contact_set_access",
        json!({ "contact_id": c2, "portal_access": false }),
    )
    .await
    .unwrap();
    assert_eq!(off["result"]["ended"]["sessions_ended"], 1);
    assert_eq!(whoami(&db, &cookie2).await.status, StatusCode::UNAUTHORIZED);
    assert_eq!(open(&db, &link).await.status, StatusCode::UNAUTHORIZED);
    assert!(matches!(
        commit(
            &db.state,
            &person("robert"),
            "vendor.portal_invite",
            json!({ "contact_id": c2 }),
        )
        .await,
        Err(CommandError::Conflict(_))
    ));
    commit(
        &db.state,
        &person("robert"),
        "vendor.contact_set_access",
        json!({ "contact_id": c2, "portal_access": true }),
    )
    .await
    .unwrap();
    let before = sent.lock().unwrap().len();
    ask_for_link(&db, "lee@granite.example").await;
    session(&open(&db, &token_in(&mails(&sent, before + 1).await[before])).await);
    db.drop().await;
}

#[tokio::test]
async fn a_portal_that_is_off_refuses_links_sessions_and_invitations() {
    let Some((db, sent)) = db().await else { return };
    let v = vendor(&db.state, &person("robert"), "Quarry Supply").await;
    let c = add_contact(&db, &v, "pat@quarry.example").await;

    // Off by default.
    let s = commit(
        &db.state,
        &person("robert"),
        "vendor_portal.settings",
        json!({}),
    )
    .await
    .unwrap();
    assert_eq!(s["result"]["settings"]["enabled"], false);
    assert_eq!(s["result"]["available"], true);
    assert_eq!(
        s["result"]["sign_in_page"],
        format!("{PORTAL}/portal/sign-in")
    );
    assert!(matches!(
        commit(
            &db.state,
            &person("robert"),
            "vendor.portal_invite",
            json!({ "contact_id": c }),
        )
        .await,
        Err(CommandError::Conflict(_))
    ));
    ask_for_link(&db, "pat@quarry.example").await;
    assert!(settled(&sent).await.is_empty());

    portal_on(&db).await;
    let cookie = session(&open(&db, &invite(&db, &sent, &c).await).await);
    let link = invite(&db, &sent, &c).await;

    let off = commit(
        &db.state,
        &person("robert"),
        "vendor_portal.configure",
        json!({ "enabled": false }),
    )
    .await
    .unwrap();
    assert_eq!(off["events"], json!(["vendor_portal.configured"]));
    assert_eq!(whoami(&db, &cookie).await.status, StatusCode::UNAUTHORIZED);
    assert_eq!(open(&db, &link).await.status, StatusCode::UNAUTHORIZED);
    // Turning it on again revives nothing.
    portal_on(&db).await;
    assert_eq!(whoami(&db, &cookie).await.status, StatusCode::UNAUTHORIZED);
    assert_eq!(open(&db, &link).await.status, StatusCode::UNAUTHORIZED);
    // The same settings again is an error, not a quiet success.
    assert!(matches!(
        commit(
            &db.state,
            &person("robert"),
            "vendor_portal.configure",
            json!({ "enabled": true }),
        )
        .await,
        Err(CommandError::Conflict(_))
    ));
    db.drop().await;
}

#[tokio::test]
async fn a_server_with_the_portal_off_has_no_portal() {
    let Some(mut db) = TestDb::new().await else {
        return;
    };
    let sent = Arc::new(Mutex::new(Vec::new()));
    db.state = db
        .state
        .clone()
        .with_auth(Auth::new(APP, Mailer::Memory(sent.clone())));
    let v = vendor(&db.state, &person("robert"), "Quarry Supply").await;
    let c = add_contact(&db, &v, "pat@quarry.example").await;
    assert!(matches!(
        commit(
            &db.state,
            &person("robert"),
            "vendor_portal.configure",
            json!({ "enabled": true }),
        )
        .await,
        Err(CommandError::NotConfigured(_))
    ));
    assert!(matches!(
        commit(
            &db.state,
            &person("robert"),
            "vendor.portal_invite",
            json!({ "contact_id": c }),
        )
        .await,
        Err(CommandError::NotConfigured(_))
    ));
    let res = ask_for_link(&db, "pat@quarry.example").await;
    assert_eq!(res.status, StatusCode::NOT_FOUND);
    assert_eq!(res.body["error"]["code"], "not_configured");
    assert_eq!(
        open(&db, &"0".repeat(64)).await.status,
        StatusCode::NOT_FOUND
    );
    db.drop().await;
}

#[tokio::test]
async fn agents_read_contacts_but_never_add_remove_or_invite() {
    let Some((db, sent)) = db().await else { return };
    portal_on(&db).await;
    let v = vendor(&db.state, &person("robert"), "Quarry Supply").await;
    let c = add_contact(&db, &v, "pat@quarry.example").await;
    let bot = agent("bot");
    for (name, input) in [
        (
            "vendor.contact_add",
            json!({ "vendor_id": v, "email": "x@quarry.example", "name": "X" }),
        ),
        ("vendor.contact_remove", json!({ "contact_id": c })),
        (
            "vendor.contact_set_access",
            json!({ "contact_id": c, "portal_access": false }),
        ),
        ("vendor.portal_invite", json!({ "contact_id": c })),
        ("vendor_portal.configure", json!({ "enabled": false })),
    ] {
        let res = commit(&db.state, &bot, name, input.clone()).await;
        assert!(
            matches!(res, Err(CommandError::PersonOnly(_))),
            "{name}: {res:?}"
        );
        let preview = commands::run(&db.state, &bot, name, input, Mode::Preview).await;
        assert!(
            matches!(preview, Err(CommandError::PersonOnly(_))),
            "{name}"
        );
    }
    assert!(settled(&sent).await.is_empty());
    let listed = commit(
        &db.state,
        &bot,
        "vendor.contacts",
        json!({ "vendor_id": v }),
    )
    .await
    .unwrap();
    assert_eq!(
        listed["result"]["contacts"][0]["email"],
        "pat@quarry.example"
    );

    // And they aren't offered them: an agent key's command list.
    let (key, hash) = new_api_key().unwrap();
    db.state
        .store
        .insert_api_key(DEFAULT_ORG, "bot", ActorKind::Agent, &hash)
        .await
        .unwrap();
    let res = call(
        &db,
        Request::get("/api/commands")
            .header(header::AUTHORIZATION, format!("Bearer {key}"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    let names: Vec<&str> = res.body["commands"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["name"].as_str().unwrap())
        .collect();
    assert!(names.contains(&"vendor.contacts"));
    for hidden in [
        "vendor.contact_add",
        "vendor.portal_invite",
        "portal.whoami",
        "portal.invoices",
        "portal.invoice",
        "portal.payments",
        "portal.payment",
        "portal.payment_pdf",
    ] {
        assert!(!names.contains(&hidden), "{hidden} offered to an agent");
    }
    db.drop().await;
}

#[tokio::test]
async fn only_a_vendor_contact_runs_portal_commands_and_nothing_else() {
    let Some((db, sent)) = db().await else { return };
    portal_on(&db).await;
    let (v, c, cookie) = signed_in(&db, &sent, "Quarry Supply", "pat@quarry.example").await;
    commit(
        &db.state,
        &person("robert"),
        "person.add",
        json!({ "email": "ada@acme.example", "name": "Ada", "actor": "ada", "roles": ["admin"] }),
    )
    .await
    .unwrap();

    let portal_specs: Vec<_> = COMMANDS
        .iter()
        .filter(|s| s.permission == Permission::Portal)
        .collect();
    assert!(!portal_specs.is_empty());
    let company_callers = [
        Actor::administrator(DEFAULT_ORG, "admin"),
        Actor::person(DEFAULT_ORG, "ada"),
        agent("bot"),
        Actor::connection(
            DEFAULT_ORG,
            Uuid::new_v4(),
            "claude",
            vec!["prepare".into()],
        ),
    ];
    for spec in &portal_specs {
        for who in &company_callers {
            for mode in [
                Mode::Preview,
                Mode::Commit {
                    confirm_token: None,
                },
            ] {
                let res = commands::run(&db.state, who, spec.name, json!({}), mode).await;
                assert!(
                    matches!(res, Err(CommandError::Forbidden(_))),
                    "{} ran {}: {res:?}",
                    who.name,
                    spec.name
                );
            }
        }
        // The operator credential has no company commands at all.
        assert!(
            payvy_server::operator::run(
                &db.state,
                spec.name,
                json!({}),
                Mode::Commit {
                    confirm_token: None
                },
            )
            .await
            .is_err()
        );
    }

    // The contact, the other way round: every other command is refused,
    // read or write, whatever it is given.
    let contact = Actor::vendor_contact(DEFAULT_ORG, uuid(&v), uuid(&c));
    for spec in COMMANDS
        .iter()
        .filter(|s| s.permission != Permission::Portal)
    {
        for input in [json!({}), json!({ "vendor_id": v })] {
            let res = commit(&db.state, &contact, spec.name, input).await;
            assert!(
                matches!(res, Err(CommandError::Forbidden(_))),
                "a vendor contact ran {}: {res:?}",
                spec.name
            );
        }
    }
    let ok = commit(&db.state, &contact, "portal.whoami", json!({}))
        .await
        .unwrap();
    assert_eq!(ok["result"]["vendor"]["name"], "Quarry Supply");

    // Over HTTP: the portal cookie opens nothing in the company app, and
    // company credentials open nothing in the portal.
    let app = call(
        &db,
        Request::post("/api/commands/vendor.list")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::COOKIE, &cookie)
            .header(CLIENT_HEADER, "web")
            .body(Body::from(json!({ "input": {} }).to_string()))
            .unwrap(),
    )
    .await;
    assert_eq!(app.status, StatusCode::UNAUTHORIZED);
    let mcp = call(
        &db,
        Request::post("/mcp")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::COOKIE, &cookie)
            .body(Body::from(
                json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }).to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(mcp.status, StatusCode::UNAUTHORIZED);
    // Through the portal endpoint, a company command is refused too.
    let other = call(&db, portal_call(&cookie, "vendor.list", json!({}))).await;
    assert_eq!(other.status, StatusCode::FORBIDDEN, "{}", other.body);

    let (key, hash) = new_api_key().unwrap();
    db.state
        .store
        .insert_api_key(DEFAULT_ORG, "ada", ActorKind::Person, &hash)
        .await
        .unwrap();
    let keyed = call(
        &db,
        Request::post("/portal/api/commands/portal.whoami")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::AUTHORIZATION, format!("Bearer {key}"))
            .header(CLIENT_HEADER, "portal")
            .body(Body::from(json!({ "input": {} }).to_string()))
            .unwrap(),
    )
    .await;
    assert_eq!(keyed.status, StatusCode::UNAUTHORIZED);
    let via_api = call(
        &db,
        Request::post("/api/commands/portal.whoami")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::AUTHORIZATION, format!("Bearer {key}"))
            .body(Body::from(json!({ "input": {} }).to_string()))
            .unwrap(),
    )
    .await;
    assert_eq!(via_api.status, StatusCode::FORBIDDEN);
    // A person's app cookie isn't a portal cookie.
    let person_cookie = call(
        &db,
        Request::post("/portal/api/commands/portal.whoami")
            .header(header::CONTENT_TYPE, "application/json")
            .header(
                header::COOKIE,
                cookie.replace("payvy_portal_session", "payvy_session"),
            )
            .header(CLIENT_HEADER, "portal")
            .body(Body::from(json!({ "input": {} }).to_string()))
            .unwrap(),
    )
    .await;
    assert_eq!(person_cookie.status, StatusCode::UNAUTHORIZED);
    // Without the client header a cross-site form can't use the cookie.
    let no_header = call(
        &db,
        Request::post("/portal/api/commands/portal.whoami")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::COOKIE, &cookie)
            .body(Body::from(json!({ "input": {} }).to_string()))
            .unwrap(),
    )
    .await;
    assert_eq!(no_header.status, StatusCode::FORBIDDEN);
    db.drop().await;
}

#[tokio::test]
async fn a_contact_of_one_vendor_never_reads_another_vendor() {
    let Some((db, sent)) = db().await else { return };
    portal_on(&db).await;
    let (a, contact_a, cookie) = signed_in(&db, &sent, "Quarry Supply", "pat@quarry.example").await;
    let (b, contact_b, _) = signed_in(&db, &sent, "Granite Co", "lee@granite.example").await;

    // The portal command takes no ids: naming another vendor is refused.
    for input in [
        json!({ "vendor_id": b }),
        json!({ "contact_id": contact_b }),
    ] {
        let res = call(&db, portal_call(&cookie, "portal.whoami", input)).await;
        assert_eq!(res.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", res.body);
    }
    let me = whoami(&db, &cookie).await;
    assert_eq!(me.body["result"]["vendor"]["name"], "Quarry Supply");

    // A session that somehow named vendor B with contact A gets nothing:
    // the store's door checks the contact belongs to the vendor.
    let forged = Actor::vendor_contact(DEFAULT_ORG, uuid(&b), uuid(&contact_a));
    assert!(matches!(
        commit(&db.state, &forged, "portal.whoami", json!({})).await,
        Err(CommandError::Forbidden(_))
    ));
    let mut tx = db.state.store.begin(DEFAULT_ORG).await.unwrap();
    for (vendor, contact) in [(&b, &contact_a), (&a, &contact_b)] {
        assert!(
            payvy_store::portal::scope(&mut tx, DEFAULT_ORG, uuid(vendor), uuid(contact))
                .await
                .unwrap()
                .is_none()
        );
    }
    // Probing made-up ids finds nothing either.
    assert!(
        payvy_store::portal::scope(&mut tx, DEFAULT_ORG, Uuid::new_v4(), uuid(&contact_a))
            .await
            .unwrap()
            .is_none()
    );
    tx.rollback().await.unwrap();
    db.drop().await;
}

#[tokio::test]
async fn a_contact_of_one_company_never_reaches_another() {
    let Some((db, sent)) = db().await else { return };
    portal_on(&db).await;
    let (v, c, cookie) = signed_in(&db, &sent, "Quarry Supply", "pat@quarry.example").await;

    let other = db.add_org().await;
    let them = Actor::administrator(other, "admin");
    commit(
        &db.state,
        &them,
        "vendor_portal.configure",
        json!({ "enabled": true }),
    )
    .await
    .unwrap();
    let theirs = vendor(&db.state, &them, "Quarry Supply").await;
    let their_contact = commit(
        &db.state,
        &them,
        "vendor.contact_add",
        json!({ "vendor_id": theirs, "email": "pat@quarry.example", "name": "Pat" }),
    )
    .await
    .unwrap()["result"]["contact"]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    // The session is one company's: whoami answers for Default only.
    let me = whoami(&db, &cookie).await;
    assert_eq!(me.body["result"]["company"]["name"], "Default");

    // Moving a contact's ids into the other company gets nothing.
    for forged in [
        Actor::vendor_contact(other, uuid(&v), uuid(&c)),
        Actor::vendor_contact(other, uuid(&theirs), uuid(&c)),
        Actor::vendor_contact(DEFAULT_ORG, uuid(&theirs), uuid(&their_contact)),
    ] {
        assert!(
            matches!(
                commit(&db.state, &forged, "portal.whoami", json!({})).await,
                Err(CommandError::Forbidden(_))
            ),
            "{forged:?}"
        );
    }
    // A company person can't see the other company's contacts either.
    assert!(matches!(
        commit(
            &db.state,
            &person("robert"),
            "vendor.contacts",
            json!({ "vendor_id": theirs }),
        )
        .await,
        Err(CommandError::NotFound(_))
    ));
    // The same address at both companies gets one link per company, each
    // for its own vendor.
    let before = sent.lock().unwrap().len();
    ask_for_link(&db, "pat@quarry.example").await;
    let got = mails(&sent, before + 2).await;
    assert_eq!(got.len(), before + 2);
    let mut companies = Vec::new();
    for mail in &got[before..] {
        let res = open(&db, &token_in(mail)).await;
        companies.push(res.body["company"]["name"].as_str().unwrap().to_owned());
    }
    companies.sort();
    assert_eq!(companies, ["Default", "Other"]);
    db.drop().await;
}

#[tokio::test]
async fn contact_tables_are_isolated_by_company() {
    let Some((db, _)) = db().await else { return };
    let mut conn = sqlx::PgConnection::connect(&db.app_url).await.unwrap();
    for table in ["vendor_contacts", "portal_settings"] {
        let (enabled, forced): (bool, bool) = sqlx::query_as(
            "SELECT relrowsecurity, relforcerowsecurity FROM pg_class WHERE relname = $1",
        )
        .bind(table)
        .fetch_one(&mut conn)
        .await
        .unwrap();
        assert!(enabled && forced, "{table}");
    }
    // Hashes and ids only in the tables read before sign-in.
    let v = vendor(&db.state, &person("robert"), "Quarry Supply").await;
    add_contact(&db, &v, "pat@quarry.example").await;
    let (hash,): (String,) = sqlx::query_as("SELECT email_hash FROM portal_contact_routes")
        .fetch_one(&mut conn)
        .await
        .unwrap();
    assert_eq!(hash, hash_key("pat@quarry.example"));
    db.drop().await;
}

#[tokio::test]
async fn contacts_are_checked_when_added() {
    let Some((db, _)) = db().await else { return };
    let v = vendor(&db.state, &person("robert"), "Quarry Supply").await;
    add_contact(&db, &v, "pat@quarry.example").await;
    for (input, ok) in [
        (
            json!({ "vendor_id": v, "email": "PAT@quarry.example", "name": "Pat" }),
            "conflict",
        ),
        (
            json!({ "vendor_id": v, "email": "not-an-address", "name": "Pat" }),
            "invalid",
        ),
        (
            json!({ "vendor_id": v, "email": "a@b.example", "name": "  " }),
            "invalid",
        ),
        (
            json!({ "vendor_id": Uuid::new_v4(), "email": "a@b.example", "name": "A" }),
            "not_found",
        ),
    ] {
        let res = commit(&db.state, &person("robert"), "vendor.contact_add", input).await;
        let code = match res {
            Err(CommandError::Conflict(_)) => "conflict",
            Err(CommandError::Invalid(_)) => "invalid",
            Err(CommandError::NotFound(_)) => "not_found",
            other => panic!("{other:?}"),
        };
        assert_eq!(code, ok);
    }
    // A vendor's ordinary email never becomes a contact.
    commit(
        &db.state,
        &person("robert"),
        "vendor.update",
        json!({ "vendor_id": v, "email": "billing@quarry.example" }),
    )
    .await
    .unwrap();
    let listed = commit(
        &db.state,
        &person("robert"),
        "vendor.contacts",
        json!({ "vendor_id": v }),
    )
    .await
    .unwrap();
    let emails: Vec<&str> = listed["result"]["contacts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["email"].as_str().unwrap())
        .collect();
    assert_eq!(emails, ["pat@quarry.example"]);
    db.drop().await;
}

const PUBLIC_KEYS: &[&str] = &[
    "id",
    "invoice_number",
    "invoice_date",
    "amount_cents",
    "payable_cents",
    "withheld_cents",
    "vendor_note",
    "status",
    "label",
    "due",
    "site",
    "account",
    "paid_on",
    "method",
    "account_mask",
    "reason",
    "duplicate_of",
    "custom",
    "currency",
    "currency",
    "value",
    "invoices",
    "invoice",
    "payments",
    "payment",
    "date",
    "bank_memo",
    "returned",
    "number",
    "paid_cents",
    "invoiced_cents",
    "credits",
    "withheld_cents",
    "reference",
    "filename",
    "pdf_base64",
    "company",
    "vendor",
    "office_converter_available",
    "contact",
    "name",
    "email",
];

/// Every object key in a portal result is on the public list. A shared
/// serializer that added a bill field would fail here.
fn assert_public_keys(value: &Value) {
    match value {
        Value::Object(map) => {
            for (key, child) in map {
                assert!(
                    PUBLIC_KEYS.contains(&key.as_str()),
                    "portal response has key {key}"
                );
                assert_public_keys(child);
            }
        }
        Value::Array(items) => {
            for item in items {
                assert_public_keys(item);
            }
        }
        _ => {}
    }
}

fn invoice_numbers(body: &Value) -> Vec<&str> {
    body["result"]["invoices"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["invoice_number"].as_str().unwrap())
        .collect()
}

async fn portal_invoices(db: &TestDb, cookie: &str, q: Option<&str>) -> Res {
    let input = match q {
        Some(q) => json!({ "q": q }),
        None => json!({}),
    };
    call(db, portal_call(cookie, "portal.invoices", input)).await
}

async fn portal_invoice(db: &TestDb, cookie: &str, id: &str) -> Res {
    call(
        db,
        portal_call(cookie, "portal.invoice", json!({ "id": id })),
    )
    .await
}

fn not_found_body() -> Value {
    json!({ "error": { "code": "not_found", "message": "invoice not found" } })
}

/// An inbox reading. The draft is only what the portal's glance reads.
async fn plant_inbox(
    db: &TestDb,
    vendor_match: Value,
    draft: Value,
    invoices: Option<Value>,
) -> Uuid {
    let now = *db.clock.lock().unwrap();
    let mut tx = db.state.store.begin(DEFAULT_ORG).await.unwrap();
    let doc_id = Uuid::new_v4();
    let hash = format!("hash-{doc_id}");
    sqlx::query(
        "INSERT INTO documents (id, org_id, sha256, content_type, size_bytes, filename, storage_key, source, status, received_at, created_by, supporting_upload) \
         VALUES ($1, $2, $3, 'application/pdf', 100, 'invoice.pdf', $3, 'upload', 'inbox', $4, 'robert', false)",
    )
    .bind(doc_id)
    .bind(DEFAULT_ORG)
    .bind(&hash)
    .bind(now)
    .execute(&mut *tx)
    .await
    .unwrap();
    store::insert_extraction(
        &mut tx,
        DEFAULT_ORG,
        &NewExtraction {
            document_id: doc_id,
            provider: "fake",
            model: "fake-model",
            outcome: Ok(ExtractionRead {
                answer: &json!({}),
                draft: &draft,
                checks: &json!([]),
                vendor_match: &vendor_match,
                invoices: invoices.as_ref(),
                page_kinds: None,
            }),
            created_at: now,
            created_by: "reader",
            arrangement_version: 0,
        },
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    doc_id
}

fn matched(vendor_id: &str, confidence: &str) -> Value {
    json!({
        "result": "matched",
        "vendor_id": vendor_id,
        "name": "Quarry Supply",
        "confidence": confidence,
        "reasons": ["SECRET"]
    })
}

fn glance(kind: &str, number: &str, date: Option<&str>, cents: i64) -> Value {
    let mut draft = json!({
        "kind": kind,
        "invoice_number": number,
        "total_cents": cents,
        "lines": []
    });
    if let Some(date) = date {
        draft["invoice_date"] = json!(date);
    }
    draft
}

#[tokio::test]
async fn a_vendor_sees_only_its_own_invoices_with_a_public_status() {
    let Some((db, sent)) = db().await else { return };
    portal_on(&db).await;
    let settings = commit(
        &db.state,
        &person("robert"),
        "vendor_portal.settings",
        json!({}),
    )
    .await
    .unwrap();
    assert_eq!(settings["result"]["settings"]["show_due_dates"], false);
    assert_eq!(
        settings["result"]["settings"]["show_address_on_remittances"],
        false
    );

    let (a, _, cookie) = signed_in(&db, &sent, "Quarry Supply", "pat@quarry.example").await;
    let (b, _, _) = signed_in(&db, &sent, "Granite Co", "lee@granite.example").await;
    commit(
        &db.state,
        &person("robert"),
        "vendor.add_account",
        json!({ "vendor_id": a, "account_number": "CUST-441" }),
    )
    .await
    .unwrap();
    let job = commit(
        &db.state,
        &person("robert"),
        "custom_field.define",
        json!({
            "key": "job_code",
            "label": "Job code",
            "applies_to": ["bill"],
            "kind": "text"
        }),
    )
    .await
    .unwrap();
    let job_id = job["result"]["custom_field"]["id"].as_str().unwrap();
    assert_eq!(job["result"]["custom_field"]["vendor_visible"], false);
    commit(
        &db.state,
        &person("robert"),
        "custom_field.define",
        json!({
            "key": "internal_note",
            "label": "Internal note",
            "applies_to": ["bill"],
            "kind": "text"
        }),
    )
    .await
    .unwrap();

    let old = bill(&db.state, &person("robert"), &a, "OLD-1", 100).await;
    minutes(&db, 5);
    let new_id = bill(&db.state, &person("robert"), &a, "NEW-1", 200).await;
    bill(&db.state, &person("robert"), &a, "QX-189727", 45_900).await;
    commit(
        &db.state,
        &person("robert"),
        "bill.update",
        json!({
            "bill_id": new_id,
            "custom": { "job_code": "JOB-44", "internal_note": "HIDDEN-FIELD-77" }
        }),
    )
    .await
    .unwrap();

    set_workflow(
        &db.state,
        &person("robert"),
        Some(&a),
        json!([
            {"id":"cooling-step","type":"hold","days":14},
            {"id":"pay","type":"pay","release":"manual","by":["Ada Approver"]}
        ]),
    )
    .await;
    let hold = commit(
        &db.state,
        &person("robert"),
        "bill.create",
        json!({
            "vendor_id": a,
            "invoice_number": "HOLD-1",
            "invoice_date": "2027-01-15",
            "amount_cents": 2200,
            "memo": "INTERNAL-MEMO-77",
            "external_ref": "SECRET-EXT-77"
        }),
    )
    .await
    .unwrap()["result"]["bill"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let rejected = bill(&db.state, &person("robert"), &a, "REJECT-1", 3300).await;
    commit(
        &db.state,
        &person("robert"),
        "bill.reject",
        json!({ "bill_id": rejected, "reason": "This invoice is not ours" }),
    )
    .await
    .unwrap();
    let voided = bill(&db.state, &person("robert"), &a, "VOID-1", 4400).await;
    confirm(
        &db.state,
        &person("robert"),
        "bill.void",
        json!({ "bill_id": voided, "reason": "VOID-REASON-XYZ" }),
    )
    .await
    .unwrap();
    let theirs = bill(&db.state, &person("robert"), &b, "GRANITE-SECRET-9", 5500).await;
    let other = db.add_org().await;
    let them = Actor::administrator(other, "admin");
    let other_vendor = vendor(&db.state, &them, "Elsewhere Supply").await;
    let other_bill = bill(&db.state, &them, &other_vendor, "OTHER-CO-1", 6600).await;

    let listed = portal_invoices(&db, &cookie, None).await;
    assert_eq!(listed.status, StatusCode::OK, "{}", listed.body);
    let numbers = invoice_numbers(&listed.body);
    let at = |name| numbers.iter().position(|n| *n == name).unwrap();
    assert!(at("NEW-1") < at("OLD-1"), "{numbers:?}");
    for hidden in ["GRANITE-SECRET-9", "OTHER-CO-1"] {
        assert!(!numbers.contains(&hidden), "{numbers:?}");
    }
    assert_eq!(
        listed.body["result"]["invoices"][at("QX-189727")]["account"],
        "CUST-441"
    );
    assert!(
        listed.body["result"]["invoices"][at("NEW-1")]
            .get("due")
            .is_none()
    );
    assert!(!listed.body.to_string().contains("JOB-44"));
    assert_public_keys(&listed.body["result"]);

    let hold_row = portal_invoice(&db, &cookie, &hold).await;
    assert_eq!(hold_row.status, StatusCode::OK, "{}", hold_row.body);
    assert_eq!(hold_row.body["result"]["invoice"]["status"], "in_review");
    assert_eq!(hold_row.body["result"]["invoice"]["label"], "In review");
    assert!(hold_row.body["result"]["invoice"].get("reason").is_none());
    let company = commit(
        &db.state,
        &person("robert"),
        "bill.get",
        json!({ "bill_id": hold }),
    )
    .await
    .unwrap();
    assert_eq!(
        company["result"]["visible_to_vendor"]["status"],
        "in_review"
    );
    assert_eq!(
        company["result"]["visible_to_vendor"]["label"],
        hold_row.body["result"]["invoice"]["label"]
    );
    let company_text = company.to_string();
    for leaked in [
        "Ada Approver",
        "cooling-step",
        "INTERNAL-MEMO-77",
        "SECRET-EXT-77",
        "robert",
    ] {
        assert!(
            company_text.contains(leaked),
            "{leaked} missing from the company bill"
        );
        assert!(
            !hold_row.body.to_string().contains(leaked),
            "{leaked} leaked to the portal"
        );
    }

    let rejected_row = portal_invoice(&db, &cookie, &rejected).await;
    assert_eq!(
        rejected_row.body["result"]["invoice"]["status"],
        "not_payable"
    );
    assert_eq!(
        rejected_row.body["result"]["invoice"]["label"],
        "Not payable"
    );
    // What a person wrote when rejecting is internal: never shown.
    assert!(
        rejected_row.body["result"]["invoice"]
            .get("reason")
            .is_none()
    );
    assert!(
        !rejected_row
            .body
            .to_string()
            .contains("This invoice is not ours")
    );
    let void_row = portal_invoice(&db, &cookie, &voided).await;
    assert_eq!(void_row.body["result"]["invoice"]["status"], "not_payable");
    assert!(void_row.body["result"]["invoice"].get("reason").is_none());
    assert!(!void_row.body.to_string().contains("VOID-REASON-XYZ"));

    let by_number = portal_invoices(&db, &cookie, Some("QX-189727")).await;
    assert_eq!(invoice_numbers(&by_number.body), ["QX-189727"]);
    let by_amount = portal_invoices(&db, &cookie, Some("459")).await;
    assert_eq!(invoice_numbers(&by_amount.body), ["QX-189727"]);
    let by_theirs = portal_invoices(&db, &cookie, Some("GRANITE-SECRET-9")).await;
    assert_eq!(invoice_numbers(&by_theirs.body), Vec::<&str>::new());

    let missing = portal_invoice(&db, &cookie, &Uuid::new_v4().to_string()).await;
    assert_eq!(missing.status, StatusCode::NOT_FOUND);
    assert_eq!(missing.body, not_found_body());
    for id in [&theirs, &other_bill] {
        let res = portal_invoice(&db, &cookie, id).await;
        assert_eq!(res.status, missing.status);
        assert_eq!(res.body, missing.body, "{id}");
    }
    let own = portal_invoice(&db, &cookie, &old).await;
    assert_eq!(own.status, StatusCode::OK, "{}", own.body);
    assert_eq!(own.body["result"]["invoice"]["status"], "approved");

    let due = company_due(&db, &new_id).await;
    commit(
        &db.state,
        &person("robert"),
        "vendor_portal.configure",
        json!({ "enabled": true, "show_due_dates": true }),
    )
    .await
    .unwrap();
    let with_due = portal_invoice(&db, &cookie, &new_id).await;
    assert_eq!(with_due.body["result"]["invoice"]["due"], due);
    assert!(with_due.body["result"]["invoice"].get("custom").is_none());

    commit(
        &db.state,
        &person("robert"),
        "custom_field.update",
        json!({ "field_id": job_id, "vendor_visible": true }),
    )
    .await
    .unwrap();
    let shown = portal_invoice(&db, &cookie, &new_id).await;
    assert_eq!(
        shown.body["result"]["invoice"]["custom"],
        json!([{ "label": "Job code", "value": "JOB-44" }])
    );
    let shown_text = shown.body.to_string();
    assert!(!shown_text.contains("job_code"));
    assert!(!shown_text.contains("internal_note"));
    assert!(!shown_text.contains("HIDDEN-FIELD-77"));

    for who in [person("robert"), agent("bot")] {
        for (name, input) in [
            ("portal.invoices", json!({})),
            ("portal.invoice", json!({ "id": hold })),
        ] {
            assert!(
                matches!(
                    commit(&db.state, &who, name, input).await,
                    Err(CommandError::Forbidden(_))
                ),
                "{name} allowed for {}",
                who.name
            );
        }
    }

    let me = whoami(&db, &cookie).await;
    assert_public_keys(&me.body["result"]);
    assert_public_keys(&with_due.body["result"]);
    assert_public_keys(&shown.body["result"]);
    assert_public_keys(&portal_invoices(&db, &cookie, None).await.body["result"]);
    db.drop().await;
}

async fn company_due(db: &TestDb, bill_id: &str) -> String {
    let got = commit(
        &db.state,
        &person("robert"),
        "bill.get",
        json!({ "bill_id": bill_id }),
    )
    .await
    .unwrap();
    got["result"]["bill"]["due_date"]
        .as_str()
        .unwrap()
        .to_owned()
}

#[tokio::test]
async fn a_short_payment_under_a_dispute_is_partly_paid() {
    let Some((db, sent)) = db().await else { return };
    portal_on(&db).await;
    let (vendor_id, _, cookie) = signed_in(&db, &sent, "Quarry Supply", "pat@quarry.example").await;
    commit(
        &db.state,
        &person("robert"),
        "person.add",
        json!({ "email": "ada@acme.example", "name": "Ada", "actor": "ada", "roles": ["admin"] }),
    )
    .await
    .unwrap();
    let id = bill(&db.state, &person("robert"), &vendor_id, "SHORT-1", 10_000).await;
    commit(
        &db.state,
        &person("robert"),
        "bill.dispute",
        json!({
            "bill_id": id,
            "disputed_cents": 2500,
            "reason": "Short the liner by a roll"
        }),
    )
    .await
    .unwrap();
    let ada = Actor::person(DEFAULT_ORG, "ada");
    confirm(
        &db.state,
        &ada,
        "bill.release",
        json!({ "bill_id": id, "pay_elsewhere": true, "send_remittance": false }),
    )
    .await
    .unwrap();
    confirm(
        &db.state,
        &ada,
        "bill.mark_paid",
        json!({
            "bill_id": id,
            "paid_on": "2027-01-20",
            "method": "check",
            "reference": "CHK-998877-SECRET",
            "send_remittance": false
        }),
    )
    .await
    .unwrap();

    let row = portal_invoice(&db, &cookie, &id).await;
    assert_eq!(row.status, StatusCode::OK, "{}", row.body);
    let invoice = &row.body["result"]["invoice"];
    assert_eq!(invoice["status"], "partly_paid");
    assert_eq!(invoice["label"], "Partly paid");
    assert_eq!(invoice["amount_cents"], 10_000);
    assert_eq!(invoice["payable_cents"], 7_500);
    // A dispute's reason is internal. With no vendor note, only the amount is shown.
    assert!(invoice.get("reason").is_none());
    assert!(invoice.get("vendor_note").is_none());
    assert_eq!(invoice["withheld_cents"], 2_500);
    assert!(!invoice.to_string().contains("Short the liner"));
    assert_eq!(invoice["method"], "Check");
    assert_eq!(invoice["paid_on"], "2027-01-20");
    assert!(invoice.get("account_mask").is_none());
    let text = row.body.to_string();
    assert!(!text.contains("CHK-998877"));
    assert!(!text.contains("opened_by"));
    assert!(!text.contains("ada"));
    assert_public_keys(&row.body["result"]);
    db.drop().await;
}

#[tokio::test]
async fn an_unread_invoice_is_received_only_when_the_match_is_sure() {
    let Some((db, sent)) = db().await else { return };
    portal_on(&db).await;
    let (a, _, cookie) = signed_in(&db, &sent, "Quarry Supply", "pat@quarry.example").await;
    let (b, _, _) = signed_in(&db, &sent, "Granite Co", "lee@granite.example").await;
    let earlier = bill(&db.state, &person("robert"), &a, "INV-42", 111).await;

    let sure = plant_inbox(
        &db,
        matched(&a, "high"),
        glance("invoice", "SURE-1", Some("2027-01-15"), 1800),
        None,
    )
    .await;
    plant_inbox(
        &db,
        matched(&a, "medium"),
        glance("invoice", "MEDIUM-1", Some("2027-01-15"), 1800),
        None,
    )
    .await;
    plant_inbox(
        &db,
        json!({ "result": "ambiguous", "vendor_ids": [a, b] }),
        glance("invoice", "AMBIG-1", Some("2027-01-15"), 1800),
        None,
    )
    .await;
    let other_doc = plant_inbox(
        &db,
        matched(&b, "high"),
        glance("invoice", "OTHER-VENDOR-1", Some("2027-01-15"), 1800),
        None,
    )
    .await;
    plant_inbox(
        &db,
        matched(&a, "high"),
        glance("invoice", "MULTI-1", Some("2027-01-15"), 1800),
        Some(json!([{ "n": 1 }, { "n": 2 }])),
    )
    .await;
    plant_inbox(
        &db,
        matched(&a, "high"),
        glance("invoice", "NODATE-1", None, 1800),
        None,
    )
    .await;
    plant_inbox(
        &db,
        matched(&a, "high"),
        glance("statement", "STMT-1", Some("2027-01-15"), 1800),
        None,
    )
    .await;
    let duplicate = plant_inbox(
        &db,
        matched(&a, "high"),
        glance("invoice", "INV-00042", Some("2027-01-15"), 111),
        None,
    )
    .await;
    plant_inbox(
        &db,
        matched(&a, "high"),
        glance("invoice", "TWIN-9", Some("2027-01-15"), 900),
        None,
    )
    .await;
    plant_inbox(
        &db,
        matched(&a, "high"),
        glance("invoice", "twin 9", Some("2027-01-15"), 900),
        None,
    )
    .await;

    let listed = portal_invoices(&db, &cookie, None).await;
    assert_eq!(listed.status, StatusCode::OK, "{}", listed.body);
    let numbers = invoice_numbers(&listed.body);
    for absent in [
        "MEDIUM-1",
        "AMBIG-1",
        "OTHER-VENDOR-1",
        "MULTI-1",
        "NODATE-1",
        "STMT-1",
    ] {
        assert!(!numbers.contains(&absent), "{absent} in {numbers:?}");
    }
    assert!(numbers.contains(&"SURE-1"));
    assert!(numbers.contains(&"TWIN-9"));
    assert!(numbers.contains(&"twin 9"));
    let text = listed.body.to_string();
    assert!(!text.contains("SECRET"));
    assert_public_keys(&listed.body["result"]);

    let received = portal_invoice(&db, &cookie, &sure.to_string()).await;
    assert_eq!(received.body["result"]["invoice"]["status"], "received");
    assert_eq!(received.body["result"]["invoice"]["label"], "Received");
    assert!(
        received.body["result"]["invoice"]
            .get("duplicate_of")
            .is_none()
    );
    assert!(!received.body.to_string().contains("SECRET"));

    let dup = portal_invoice(&db, &cookie, &duplicate.to_string()).await;
    assert_eq!(dup.body["result"]["invoice"]["status"], "duplicate");
    assert_eq!(dup.body["result"]["invoice"]["label"], "Duplicate");
    assert_eq!(dup.body["result"]["invoice"]["duplicate_of"], earlier);

    let twins = ["TWIN-9", "twin 9"];
    for number in twins {
        let row = listed.body["result"]["invoices"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["invoice_number"] == number)
            .unwrap();
        assert_eq!(row["status"], "received");
        assert!(row.get("duplicate_of").is_none());
    }

    let missing = portal_invoice(&db, &cookie, &Uuid::new_v4().to_string()).await;
    let foreign = portal_invoice(&db, &cookie, &other_doc.to_string()).await;
    assert_eq!(foreign.status, StatusCode::NOT_FOUND);
    assert_eq!(foreign.body, missing.body);
    assert_eq!(foreign.body, not_found_body());
    db.drop().await;
}

fn day(n: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(2027, 1, n).unwrap()
}

fn instant(n: u32, hour: u32) -> DateTime<Utc> {
    format!("2027-01-{n:02}T{hour:02}:00:00Z").parse().unwrap()
}

fn payment_missing() -> Value {
    json!({ "error": { "code": "not_found", "message": "payment not found" } })
}

async fn portal_payments(db: &TestDb, cookie: &str) -> Res {
    call(db, portal_call(cookie, "portal.payments", json!({}))).await
}

async fn portal_payment(db: &TestDb, cookie: &str, id: &str) -> Res {
    call(
        db,
        portal_call(cookie, "portal.payment", json!({ "id": id })),
    )
    .await
}

struct Planted {
    sent: Uuid,
    returned: Uuid,
    pending: Uuid,
    failed: Uuid,
    group: Uuid,
    member: Uuid,
    card: Uuid,
    card_pending: Uuid,
    other_vendor: Uuid,
    other_company: Uuid,
}

struct PlantBills {
    vendor: Uuid,
    other_vendor: Uuid,
    sent_bill: Uuid,
    returned_bill: Uuid,
    pending_bill: Uuid,
    failed_bill: Uuid,
    group_a: Uuid,
    group_b: Uuid,
    card_bill: Uuid,
    card_pending_bill: Uuid,
    other_bill: Uuid,
    other_org: Uuid,
    other_org_vendor: Uuid,
    other_org_bill: Uuid,
}

/// Bank, card and returned rows planted directly. Remittances stay off, so
/// nothing writes a remittance except the returned row this function inserts
/// on purpose. Secrets sit in columns the portal must not select.
async fn plant_payments(db: &TestDb, bills: PlantBills) -> Planted {
    let PlantBills {
        vendor,
        other_vendor,
        sent_bill,
        returned_bill,
        pending_bill,
        failed_bill,
        group_a,
        group_b,
        card_bill,
        card_pending_bill,
        other_bill,
        other_org,
        other_org_vendor,
        other_org_bill,
    } = bills;
    let now = *db.clock.lock().unwrap();
    let mut tx = db.state.store.begin(DEFAULT_ORG).await.unwrap();
    let connection = Uuid::new_v4();
    let payee = Uuid::new_v4();
    let other_payee = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO bank_connections (id, org_id, provider, environment, mode, account_id, account_name, token_sealed, created_at, created_by)
         VALUES ($1, $2, 'mercury', 'sandbox', 'direct', 'acct-SECRET', 'Ops SECRET', $3, $4, 'APPROVER-NAME-SECRET')",
    )
    .bind(connection)
    .bind(DEFAULT_ORG)
    .bind(b"sealed-token-SECRET".as_slice())
    .bind(now)
    .execute(&mut *tx)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO vendor_payees (id, org_id, vendor_id, connection_id, recipient_id, recipient_name, method, destination, status, proposed_by, created_at)
         VALUES ($1, $2, $3, $4, 'rcp-SECRET', 'Acme SECRET', 'fednow', '4821', 'active', 'APPROVER-NAME-SECRET', $5)",
    )
    .bind(payee)
    .bind(DEFAULT_ORG)
    .bind(vendor)
    .bind(connection)
    .bind(now)
    .execute(&mut *tx)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO vendor_payees (id, org_id, vendor_id, connection_id, recipient_id, recipient_name, method, destination, status, proposed_by, created_at)
         VALUES ($1, $2, $3, $4, 'rcp-OTHER-SECRET', 'Granite', 'ach', '9999', 'active', 'APPROVER-NAME-SECRET', $5)",
    )
    .bind(other_payee)
    .bind(DEFAULT_ORG)
    .bind(other_vendor)
    .bind(connection)
    .bind(now)
    .execute(&mut *tx)
    .await
    .unwrap();

    let sent = Uuid::new_v4();
    let returned = Uuid::new_v4();
    let pending = Uuid::new_v4();
    let failed = Uuid::new_v4();
    let group = Uuid::new_v4();
    let member = Uuid::new_v4();
    let member_b = Uuid::new_v4();
    let other_vendor_payment = Uuid::new_v4();
    insert_payment(
        &mut tx,
        connection,
        now,
        BankPayment {
            id: sent,
            bill: sent_bill,
            payee,
            cents: 8_000,
            method: "fednow",
            status: "sent",
            group_id: None,
            failure: Some("BANK-FAILURE-SECRET"),
        },
    )
    .await;
    insert_payment(
        &mut tx,
        connection,
        now,
        BankPayment {
            id: returned,
            bill: returned_bill,
            payee,
            cents: 6_000,
            method: "ach",
            status: "returned",
            group_id: None,
            failure: Some("R01-SECRET-RETURN"),
        },
    )
    .await;
    insert_payment(
        &mut tx,
        connection,
        now,
        BankPayment {
            id: pending,
            bill: pending_bill,
            payee,
            cents: 2_100,
            method: "ach",
            status: "pending",
            group_id: None,
            failure: Some("BANK-FAILURE-SECRET"),
        },
    )
    .await;
    insert_payment(
        &mut tx,
        connection,
        now,
        BankPayment {
            id: failed,
            bill: failed_bill,
            payee,
            cents: 2_200,
            method: "ach",
            status: "failed",
            group_id: None,
            failure: Some("FAILED-AFTER-SEND-SECRET"),
        },
    )
    .await;
    sqlx::query(
        "INSERT INTO payment_groups (id, org_id, connection_id, payee_id, vendor_id, amount_cents, method, idempotency_key, status, request_id, transaction_id, failure, link, created_at, created_by, updated_at, checked_at)
         VALUES ($1, $2, $3, $4, $5, 7000, 'ach', $6, 'sent', 'req-SECRET-GROUP', 'TXN-SECRET-GROUP', 'BANK-FAILURE-SECRET', 'https://bank.example/group', $7, 'APPROVER-NAME-SECRET', $7, $7)",
    )
    .bind(group)
    .bind(DEFAULT_ORG)
    .bind(connection)
    .bind(payee)
    .bind(vendor)
    .bind(format!("idem-SECRET-{group}"))
    .bind(now)
    .execute(&mut *tx)
    .await
    .unwrap();
    insert_payment(
        &mut tx,
        connection,
        now,
        BankPayment {
            id: member,
            bill: group_a,
            payee,
            cents: 4_000,
            method: "ach",
            status: "sent",
            group_id: Some(group),
            failure: None,
        },
    )
    .await;
    insert_payment(
        &mut tx,
        connection,
        now,
        BankPayment {
            id: member_b,
            bill: group_b,
            payee,
            cents: 3_000,
            method: "ach",
            status: "sent",
            group_id: Some(group),
            failure: None,
        },
    )
    .await;
    insert_payment(
        &mut tx,
        connection,
        now,
        BankPayment {
            id: other_vendor_payment,
            bill: other_bill,
            payee: other_payee,
            cents: 9_000,
            method: "ach",
            status: "sent",
            group_id: None,
            failure: Some("BANK-FAILURE-SECRET"),
        },
    )
    .await;
    sqlx::query("UPDATE bills SET paid_on = $2, memo = 'MEMO-SECRET' WHERE id = $1")
        .bind(sent_bill)
        .bind(day(16))
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("UPDATE bills SET paid_on = $2 WHERE id = ANY($1)")
        .bind(vec![group_a, group_b])
        .bind(day(18))
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO remittances (id, org_id, kind, source_id, payment_id, bill_id, vendor_id, email, bank_memo, status, created_at, next_attempt_at, reason, payment_later)
         VALUES ($1, $2, 'bank', $3, $3, $4, $5, 'ap-secret@example.com', 'PAID RET-1', 'sent', $6, $6, 'R01-SECRET-RETURN', 'returned')",
    )
    .bind(Uuid::new_v4())
    .bind(DEFAULT_ORG)
    .bind(returned)
    .bind(returned_bill)
    .bind(vendor)
    .bind(instant(19, 15))
    .execute(&mut *tx)
    .await
    .unwrap();

    let card_row = Uuid::new_v4();
    let charge = Uuid::new_v4();
    let charge_pending = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO vendor_cards (id, org_id, vendor_id, connection_id, card_id, last_four, kind, charges_from, status, linked_by, linked_at)
         VALUES ($1, $2, $3, $4, 'card-SECRET', '4242', 'credit', $5, 'active', 'APPROVER-NAME-SECRET', $6)",
    )
    .bind(card_row)
    .bind(DEFAULT_ORG)
    .bind(vendor)
    .bind(connection)
    .bind(day(1))
    .bind(now)
    .execute(&mut *tx)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO card_charges (id, org_id, connection_id, vendor_card_id, vendor_id, transaction_id, amount_cents, status, counterparty, charged_at, posted_at, link, created_at, updated_at)
         VALUES ($1, $2, $3, $4, $5, 'TXN-CARD-SECRET', 5000, 'posted', 'COUNTERPARTY-SECRET', $6, $7, 'https://bank.example/card', $6, $6)",
    )
    .bind(charge)
    .bind(DEFAULT_ORG)
    .bind(connection)
    .bind(card_row)
    .bind(vendor)
    .bind(now)
    .bind(instant(17, 12))
    .execute(&mut *tx)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO card_charge_bills (org_id, charge_id, bill_id, amount_cents, rule, matched_by, matched_at)
         VALUES ($1, $2, $3, 5000, 'person', 'seed', $4)",
    )
    .bind(DEFAULT_ORG)
    .bind(charge)
    .bind(card_bill)
    .bind(now)
    .execute(&mut *tx)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO card_charges (id, org_id, connection_id, vendor_card_id, vendor_id, transaction_id, amount_cents, status, charged_at, link, created_at, updated_at)
         VALUES ($1, $2, $3, $4, $5, 'TXN-CARD-PENDING-SECRET', 1500, 'pending', $6, 'https://bank.example/pending', $6, $6)",
    )
    .bind(charge_pending)
    .bind(DEFAULT_ORG)
    .bind(connection)
    .bind(card_row)
    .bind(vendor)
    .bind(now)
    .execute(&mut *tx)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO card_charge_bills (org_id, charge_id, bill_id, amount_cents, rule, matched_by, matched_at)
         VALUES ($1, $2, $3, 1500, 'person', 'seed', $4)",
    )
    .bind(DEFAULT_ORG)
    .bind(charge_pending)
    .bind(card_pending_bill)
    .bind(now)
    .execute(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();

    let mut tx = db.state.store.begin(other_org).await.unwrap();
    let other_connection = Uuid::new_v4();
    let other_company_payee = Uuid::new_v4();
    let other_company_payment = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO bank_connections (id, org_id, provider, environment, mode, account_id, account_name, token_sealed, created_at, created_by)
         VALUES ($1, $2, 'mercury', 'sandbox', 'direct', 'acct-OTHER', 'Other', $3, $4, 'other')",
    )
    .bind(other_connection)
    .bind(other_org)
    .bind(b"other-token".as_slice())
    .bind(now)
    .execute(&mut *tx)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO vendor_payees (id, org_id, vendor_id, connection_id, recipient_id, recipient_name, method, destination, status, proposed_by, created_at)
         VALUES ($1, $2, $3, $4, 'rcp-other', 'Elsewhere', 'ach', '7777', 'active', 'other', $5)",
    )
    .bind(other_company_payee)
    .bind(other_org)
    .bind(other_org_vendor)
    .bind(other_connection)
    .bind(now)
    .execute(&mut *tx)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO payments (id, org_id, bill_id, connection_id, payee_id, amount_cents, method, idempotency_key, status, created_at, created_by, updated_at, checked_at)
         VALUES ($1, $2, $3, $4, $5, 6600, 'ach', 'idem-other', 'sent', $6, 'other', $6, $6)",
    )
    .bind(other_company_payment)
    .bind(other_org)
    .bind(other_org_bill)
    .bind(other_connection)
    .bind(other_company_payee)
    .bind(now)
    .execute(&mut *tx)
    .await
    .unwrap();
    sqlx::query("UPDATE bills SET paid_on = $2 WHERE id = $1")
        .bind(other_org_bill)
        .bind(day(16))
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();

    Planted {
        sent,
        returned,
        pending,
        failed,
        group,
        member,
        card: charge,
        card_pending: charge_pending,
        other_vendor: other_vendor_payment,
        other_company: other_company_payment,
    }
}

struct BankPayment<'a> {
    id: Uuid,
    bill: Uuid,
    payee: Uuid,
    cents: i64,
    method: &'a str,
    status: &'a str,
    group_id: Option<Uuid>,
    failure: Option<&'a str>,
}

async fn insert_payment(
    tx: &mut payvy_store::Tx,
    connection: Uuid,
    now: DateTime<Utc>,
    payment: BankPayment<'_>,
) {
    let BankPayment {
        id,
        bill,
        payee,
        cents,
        method,
        status,
        group_id,
        failure,
    } = payment;
    sqlx::query(
        "INSERT INTO payments (id, org_id, bill_id, connection_id, payee_id, amount_cents, method, idempotency_key, status, request_id, transaction_id, failure, link, created_at, created_by, updated_at, checked_at, group_id)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, 'https://bank.example/txn', $13, 'APPROVER-NAME-SECRET', $14, $14, $15)",
    )
    .bind(id)
    .bind(DEFAULT_ORG)
    .bind(bill)
    .bind(connection)
    .bind(payee)
    .bind(cents)
    .bind(method)
    .bind(format!("idem-SECRET-{id}"))
    .bind(status)
    .bind(format!("req-SECRET-{id}"))
    .bind(format!("TXN-SECRET-{id}"))
    .bind(failure)
    .bind(now)
    .bind(now)
    .bind(group_id)
    .execute(&mut **tx)
    .await
    .unwrap();
}

fn forbid_secrets(text: &str) {
    for secret in [
        "DISPUTE-REASON-SECRET",
        "APPROVER-NAME-SECRET",
        "BANK-FAILURE-SECRET",
        "R01-SECRET-RETURN",
        "FAILED-AFTER-SEND-SECRET",
        "TXN-SECRET",
        "TXN-CARD",
        "req-SECRET",
        "idem-SECRET",
        "rcp-SECRET",
        "ap-secret@",
        "bank.example",
        "MEMO-SECRET",
        "COUNTERPARTY-SECRET",
        "sealed-token",
        "4111",
        "GRANITE-PAY-SECRET",
        "acct-SECRET",
    ] {
        assert!(!text.contains(secret), "{secret} leaked: {text}");
    }
}

#[tokio::test]
async fn a_vendor_sees_payments_a_remittance_would_and_nothing_else() {
    let Some((db, sent_mail)) = db().await else {
        return;
    };
    portal_on(&db).await;
    let (vendor_id, _, cookie) =
        signed_in(&db, &sent_mail, "Quarry Supply", "pat@quarry.example").await;
    let (granite, _, _) = signed_in(&db, &sent_mail, "Granite Co", "lee@granite.example").await;
    commit(
        &db.state,
        &person("robert"),
        "person.add",
        json!({ "email": "ada@acme.example", "name": "Ada", "actor": "ada", "roles": ["admin"] }),
    )
    .await
    .unwrap();
    let ada = Actor::person(DEFAULT_ORG, "ada");

    let outside = bill(&db.state, &person("robert"), &vendor_id, "OUT-1", 10_000).await;
    let credit = commit(
        &db.state,
        &person("robert"),
        "credit.create",
        json!({
            "vendor_id": vendor_id,
            "credit_number": "CM-PORTAL",
            "credit_date": "2027-01-15",
            "amount_cents": 500
        }),
    )
    .await
    .unwrap();
    commit(
        &db.state,
        &person("robert"),
        "credit.apply",
        json!({
            "credit_id": credit["result"]["credit"]["id"],
            "bill_id": outside,
            "amount_cents": 500
        }),
    )
    .await
    .unwrap();
    commit(
        &db.state,
        &person("robert"),
        "bill.dispute",
        json!({
            "bill_id": outside,
            "disputed_cents": 2000,
            "reason": "DISPUTE-REASON-SECRET"
        }),
    )
    .await
    .unwrap();
    confirm(
        &db.state,
        &ada,
        "bill.release",
        json!({ "bill_id": outside, "pay_elsewhere": true, "send_remittance": false }),
    )
    .await
    .unwrap();
    confirm(
        &db.state,
        &ada,
        "bill.mark_paid",
        json!({
            "bill_id": outside,
            "paid_on": "2027-01-20",
            "method": "check",
            "reference": "Check 1042 acct 4111 1111 1111 1111",
            "send_remittance": false
        }),
    )
    .await
    .unwrap();

    let sent_bill = uuid(&bill(&db.state, &person("robert"), &vendor_id, "SENT-1", 8_000).await);
    let returned_bill = uuid(&bill(&db.state, &person("robert"), &vendor_id, "RET-1", 6_000).await);
    let pending_bill = bill(&db.state, &person("robert"), &vendor_id, "PEND-1", 2_100).await;
    let failed_bill = uuid(&bill(&db.state, &person("robert"), &vendor_id, "FAIL-1", 2_200).await);
    let group_a = uuid(&bill(&db.state, &person("robert"), &vendor_id, "G-1", 4_000).await);
    let group_b = uuid(&bill(&db.state, &person("robert"), &vendor_id, "G-2", 3_000).await);
    let card_bill = uuid(&bill(&db.state, &person("robert"), &vendor_id, "CARD-1", 5_000).await);
    let card_pending_bill =
        uuid(&bill(&db.state, &person("robert"), &vendor_id, "CARD-PEND", 1_500).await);
    let granite_bill = uuid(
        &bill(
            &db.state,
            &person("robert"),
            &granite,
            "GRANITE-PAY-SECRET",
            9_000,
        )
        .await,
    );
    let other = db.add_org().await;
    let them = Actor::administrator(other, "admin");
    let other_vendor = uuid(&vendor(&db.state, &them, "Elsewhere Supply").await);
    let other_bill = uuid(
        &bill(
            &db.state,
            &them,
            &other_vendor.to_string(),
            "OTHER-CO-PAY",
            6_600,
        )
        .await,
    );
    let planted = plant_payments(
        &db,
        PlantBills {
            vendor: uuid(&vendor_id),
            other_vendor: uuid(&granite),
            sent_bill,
            returned_bill,
            pending_bill: uuid(&pending_bill),
            failed_bill,
            group_a,
            group_b,
            card_bill,
            card_pending_bill,
            other_bill: granite_bill,
            other_org: other,
            other_org_vendor: other_vendor,
            other_org_bill: other_bill,
        },
    )
    .await;

    let mut check = db.state.store.begin(DEFAULT_ORG).await.unwrap();
    let remitted: i64 =
        sqlx::query_scalar("SELECT count(*)::bigint FROM remittances WHERE source_id = $1")
            .bind(planted.sent)
            .fetch_one(&mut *check)
            .await
            .unwrap();
    assert_eq!(remitted, 0, "emails off still leaves no remittance row");
    check.commit().await.unwrap();

    let listed = portal_payments(&db, &cookie).await;
    assert_eq!(listed.status, StatusCode::OK, "{}", listed.body);
    let rows = listed.body["result"]["payments"].as_array().unwrap();
    let dates: Vec<&str> = rows
        .iter()
        .map(|row| row["date"].as_str().unwrap())
        .collect();
    assert_eq!(
        dates,
        [
            "2027-01-20",
            "2027-01-19",
            "2027-01-18",
            "2027-01-17",
            "2027-01-16",
        ]
    );
    let ids: Vec<String> = rows
        .iter()
        .map(|row| row["id"].as_str().unwrap().to_owned())
        .collect();
    assert!(ids.contains(&outside));
    assert!(ids.contains(&planted.sent.to_string()));
    assert!(ids.contains(&planted.group.to_string()));
    assert!(!ids.contains(&planted.member.to_string()));
    assert!(!ids.contains(&planted.pending.to_string()));
    assert!(!ids.contains(&planted.failed.to_string()));
    assert!(!ids.contains(&planted.card_pending.to_string()));
    assert!(!ids.contains(&sent_bill.to_string()));
    forbid_secrets(&listed.body.to_string());
    assert_public_keys(&listed.body["result"]);

    let find = |number: &str| {
        rows.iter()
            .find(|row| {
                row["invoices"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|invoice| invoice["number"] == number)
            })
            .unwrap_or_else(|| panic!("{number} missing"))
    };
    let sent_row = find("SENT-1");
    assert_eq!(sent_row["id"], planted.sent.to_string());
    assert_eq!(sent_row["method"], "FedNow instant payment");
    assert_eq!(sent_row["account_mask"], "••4821");
    assert_eq!(sent_row["bank_memo"], "Invoice SENT-1");
    assert_eq!(sent_row["returned"], false);
    assert_eq!(sent_row["amount_cents"], 8_000);
    assert!(sent_row.get("reference").is_none());

    let returned_row = find("RET-1");
    assert_eq!(returned_row["id"], planted.returned.to_string());
    assert_eq!(returned_row["returned"], true);
    assert_eq!(returned_row["bank_memo"], "PAID RET-1");
    assert_eq!(returned_row["date"], "2027-01-19");
    assert_eq!(returned_row["method"], "ACH");

    let group_row = find("G-1");
    assert_eq!(group_row["id"], planted.group.to_string());
    assert_eq!(group_row["amount_cents"], 7_000);
    assert_eq!(group_row["bank_memo"], "Invoices G-1, G-2");
    assert_eq!(group_row["invoices"].as_array().unwrap().len(), 2);

    let card_row = find("CARD-1");
    assert_eq!(card_row["id"], planted.card.to_string());
    assert_eq!(card_row["method"], "Card");
    assert_eq!(card_row["account_mask"], "••4242");
    assert_eq!(card_row["date"], "2027-01-17");
    assert!(card_row.get("bank_memo").is_none());

    let outside_row = find("OUT-1");
    assert_eq!(outside_row["id"].as_str(), Some(outside.as_str()));
    assert_eq!(outside_row["amount_cents"], 7_500);
    assert_eq!(outside_row["method"], "Check");
    assert_eq!(outside_row["reference"], "Check 1042 acct [number]");
    assert!(outside_row.get("account_mask").is_none());
    assert!(outside_row.get("bank_memo").is_none());
    let line = &outside_row["invoices"][0];
    assert_eq!(line["paid_cents"], 7_500);
    assert_eq!(line["invoiced_cents"], 10_000);
    assert_eq!(line["withheld_cents"], 2_000);
    assert_eq!(line["credits"][0]["number"], "CM-PORTAL");
    assert_eq!(line["credits"][0]["amount_cents"], 500);
    assert!(line.get("reason").is_none());

    let scheduled = portal_invoice(&db, &cookie, &pending_bill).await;
    assert_eq!(scheduled.body["result"]["invoice"]["status"], "scheduled");
    assert_eq!(scheduled.body["result"]["invoice"]["label"], "Scheduled");

    let shown = portal_payment(&db, &cookie, &planted.sent.to_string()).await;
    assert_eq!(shown.status, StatusCode::OK, "{}", shown.body);
    assert_eq!(
        shown.body["result"]["payment"]["bank_memo"],
        "Invoice SENT-1"
    );
    forbid_secrets(&shown.body.to_string());
    assert_public_keys(&shown.body["result"]);

    let pdf = call(
        &db,
        portal_call(&cookie, "portal.payment_pdf", json!({ "id": outside })),
    )
    .await;
    assert_eq!(pdf.status, StatusCode::OK, "{}", pdf.body);
    assert_eq!(pdf.body["result"]["filename"], "remittance-2027-01-20.pdf");
    assert_public_keys(&pdf.body["result"]);
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(pdf.body["result"]["pdf_base64"].as_str().unwrap())
        .unwrap();
    assert!(bytes.starts_with(b"%PDF-1.4"));
    lopdf::Document::load_mem(&bytes).expect("the remittance pdf loads");
    let pdf_text = String::from_utf8_lossy(&bytes);
    assert!(pdf_text.contains("Amount: $75.00"));
    assert!(pdf_text.contains("Withheld as disputed: $20.00"));
    assert!(pdf_text.contains("Credit CM-PORTAL: $5.00"));
    assert!(pdf_text.contains("Check 1042"));
    assert!(pdf_text.contains("[number]"));
    assert!(!pdf_text.contains("/URI"));
    assert!(!pdf_text.contains("href"));
    assert!(!pdf_text.contains("http"));
    forbid_secrets(&pdf_text);

    let missing = portal_payment(&db, &cookie, &Uuid::new_v4().to_string()).await;
    assert_eq!(missing.status, StatusCode::NOT_FOUND);
    assert_eq!(missing.body, payment_missing());
    for hidden in [
        planted.pending,
        planted.failed,
        planted.member,
        planted.card_pending,
        planted.other_vendor,
        planted.other_company,
        sent_bill,
        uuid(&outside),
    ] {
        // The outside payment's id is the bill id, so skip that one below.
        if hidden == uuid(&outside) {
            continue;
        }
        let res = portal_payment(&db, &cookie, &hidden.to_string()).await;
        assert_eq!(res.status, StatusCode::NOT_FOUND, "{hidden}");
        assert_eq!(res.body, missing.body, "{hidden}");
    }
    let outside_detail = portal_payment(&db, &cookie, &outside).await;
    assert_eq!(
        outside_detail.status,
        StatusCode::OK,
        "{}",
        outside_detail.body
    );

    for who in [person("robert"), agent("bot")] {
        for (name, input) in [
            ("portal.payments", json!({})),
            ("portal.payment", json!({ "id": planted.sent })),
            ("portal.payment_pdf", json!({ "id": planted.sent })),
        ] {
            assert!(
                matches!(
                    commit(&db.state, &who, name, input).await,
                    Err(CommandError::Forbidden(_))
                ),
                "{name} allowed for {}",
                who.name
            );
        }
    }
    db.drop().await;
}

#[tokio::test]
async fn a_remittance_prints_the_portal_address_only_when_the_company_opts_in() {
    let Some((db, sent)) = db().await else { return };
    portal_on(&db).await;
    let (vendor_id, _, _) = signed_in(&db, &sent, "Quarry Supply", "pat@quarry.example").await;
    commit(
        &db.state,
        &person("robert"),
        "remittance.configure",
        json!({ "enabled": true, "reply_to": "ap@acme.example" }),
    )
    .await
    .unwrap();
    commit(
        &db.state,
        &person("robert"),
        "vendor.set_remittance_email",
        json!({ "vendor_id": vendor_id, "email": "ar@quarry.example" }),
    )
    .await
    .unwrap();

    async fn record(db: &TestDb, vendor_id: &str, number: &str) {
        let id = bill(&db.state, &person("robert"), vendor_id, number, 4_000).await;
        confirm(
            &db.state,
            &person("robert"),
            "bill.release",
            json!({ "bill_id": id, "pay_elsewhere": true }),
        )
        .await
        .unwrap();
        confirm(
            &db.state,
            &person("robert"),
            "bill.mark_paid",
            json!({ "bill_id": id, "paid_on": "2027-01-20", "method": "check", "reference": "1042" }),
        )
        .await
        .unwrap();
    }
    record(&db, &vendor_id, "MAIL-OFF").await;
    let before = sent.lock().unwrap().len();
    payvy_server::notification_worker::tick(&db.state)
        .await
        .unwrap();
    let off = mails(&sent, before + 1).await;
    let off_mail = off
        .iter()
        .find(|mail| mail.subject.contains("MAIL-OFF"))
        .unwrap();
    assert!(!off_mail.text.contains("http"), "{}", off_mail.text);
    assert!(
        !off_mail.text.contains("vendor portal"),
        "{}",
        off_mail.text
    );
    let off_html = off_mail.html.as_deref().unwrap();
    assert!(!off_html.contains("href="));
    assert!(!off_html.contains("<a"));

    commit(
        &db.state,
        &person("robert"),
        "vendor_portal.configure",
        json!({ "enabled": true, "show_address_on_remittances": true }),
    )
    .await
    .unwrap();
    record(&db, &vendor_id, "MAIL-ON").await;
    let before = sent.lock().unwrap().len();
    payvy_server::notification_worker::tick(&db.state)
        .await
        .unwrap();
    let on = mails(&sent, before + 1).await;
    let on_mail = on
        .iter()
        .find(|mail| mail.subject.contains("MAIL-ON"))
        .unwrap();
    let address = format!("{PORTAL}/portal/sign-in");
    assert!(
        on_mail
            .text
            .contains(&format!("Your vendor portal: {address}")),
        "{}",
        on_mail.text
    );
    let html = on_mail.html.as_deref().unwrap();
    assert!(html.contains(&address), "{html}");
    assert!(!html.contains("href="), "{html}");
    assert!(!html.contains("<a"), "{html}");
    assert!(!on_mail.text.contains("4821"));
    db.drop().await;
}
