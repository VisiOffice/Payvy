//! The vendor portal's groundwork: contacts a person adds, invitations and
//! sign-in links, portal sessions, and the wall between the portal and the
//! company app. Through the real router where a browser would go.

use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use chrono::Duration;
use http_body_util::BodyExt;
use payvy_domain::commands::COMMANDS;
use payvy_domain::permissions::Permission;
use payvy_server::auth::{Auth, CLIENT_HEADER};
use payvy_server::commands::{self, CommandError, Mode};
use payvy_server::mailer::{Mail, Mailer};
use payvy_server::portal::Portal;
use payvy_server::{Actor, hash_key, new_api_key};
use payvy_store::{ActorKind, DEFAULT_ORG};
use serde_json::{Value, json};
use sqlx::Connection;
use tower::ServiceExt;
use uuid::Uuid;

mod common;
use common::{TestDb, agent, commit, person, vendor};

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
