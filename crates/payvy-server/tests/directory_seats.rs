//! Integration tests for directory-backed invitations, pending role grants,
//! and paid seats (#289, PR 2) against a real Postgres database and local
//! in-process fakes (`FakeOrganisationDirectory` + fake OIDC provider).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, Request, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Form, Json, Router};
use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use chrono::{DateTime, Utc};
use payvy_domain::directory::{DirectoryError, DirectoryRole, SeatRefusal};
use payvy_server::auth::Auth;
use payvy_server::commands::{CommandError, Mode};
use payvy_server::directory::{FakeOrganisationDirectory, OrganisationDirectory};
use payvy_server::directory_webhook::{self, MembershipWebhookConfig};
use payvy_server::directory_worker;
use payvy_server::mailer::{Mail, Mailer};
use payvy_server::secrets::Sealer;
use payvy_server::suite_auth::SuiteConfig;
use payvy_server::{Actor, AppState, Bank};
use ring::rand::SystemRandom;
use ring::signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, KeyPair};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::{Connection, PgConnection, Row};
use tower::ServiceExt;
use uuid::Uuid;

mod common;
use common::{TestDb, commit};

const APP_URL: &str = "https://app.northwind.example";
const SECRETS_KEY: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const CLIENT_ID: &str = "payvy-shared-client";
const CLIENT_SECRET: &str = "SHARED_OIDC_TEST_SECRET_987654321";
const WEBHOOK_SECRET: &str = "membership-webhook-test-secret-0123456789";

// ── In-process fake shared OIDC provider ────────────────────────────────────

#[derive(Clone)]
struct NextUser {
    sub: String,
    email: String,
    name: Option<String>,
    email_verified: Option<bool>,
    sid: Option<String>,
    apps: Option<Vec<String>>,
}

struct IssuedCode {
    nonce: String,
    code_challenge: String,
    redirect_uri: String,
    user: NextUser,
}

struct FakeSuiteIdpState {
    issuer: String,
    clock: Arc<Mutex<DateTime<Utc>>>,
    kp: EcdsaKeyPair,
    jwk: Value,
    next_user: Mutex<NextUser>,
    codes: Mutex<HashMap<String, IssuedCode>>,
}

struct FakeSuiteIdp {
    issuer: String,
    state: Arc<FakeSuiteIdpState>,
    _handle: tokio::task::JoinHandle<()>,
}

impl FakeSuiteIdp {
    async fn start(clock: Arc<Mutex<DateTime<Utc>>>) -> Self {
        let rng = SystemRandom::new();
        let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng).unwrap();
        let kp = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, pkcs8.as_ref(), &rng)
            .unwrap();
        let pub_bytes = kp.public_key().as_ref();
        let jwk = json!({
            "kty": "EC",
            "crv": "P-256",
            "alg": "ES256",
            "use": "sig",
            "kid": "suite-k1",
            "x": URL_SAFE_NO_PAD.encode(&pub_bytes[1..33]),
            "y": URL_SAFE_NO_PAD.encode(&pub_bytes[33..65]),
        });

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let issuer = format!("http://{addr}");

        let state = Arc::new(FakeSuiteIdpState {
            issuer: issuer.clone(),
            clock,
            kp,
            jwk,
            next_user: Mutex::new(NextUser {
                sub: "sub-alice-001".into(),
                email: "alice@northwind.example".into(),
                name: Some("Alice North".into()),
                email_verified: Some(true),
                sid: Some("sid-browser-1".into()),
                apps: Some(vec!["payvy".into()]),
            }),
            codes: Mutex::new(HashMap::new()),
        });

        let app = Router::new()
            .route("/.well-known/openid-configuration", get(fake_discovery))
            .route("/jwks", get(fake_jwks))
            .route("/authorize", get(fake_authorize))
            .route("/token", post(fake_token))
            .with_state(state.clone());

        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        Self {
            issuer,
            state,
            _handle: handle,
        }
    }

    fn set_user(&self, user: NextUser) {
        *self.state.next_user.lock().unwrap() = user;
    }
}

fn sign_es256(kp: &EcdsaKeyPair, header: &Value, payload: &Value) -> String {
    let h = URL_SAFE_NO_PAD.encode(serde_json::to_vec(header).unwrap());
    let p = URL_SAFE_NO_PAD.encode(serde_json::to_vec(payload).unwrap());
    let msg = format!("{h}.{p}");
    let rng = SystemRandom::new();
    let sig = kp.sign(&rng, msg.as_bytes()).unwrap();
    format!("{msg}.{}", URL_SAFE_NO_PAD.encode(sig.as_ref()))
}

async fn fake_discovery(State(s): State<Arc<FakeSuiteIdpState>>) -> Response {
    Json(json!({
        "issuer": s.issuer,
        "authorization_endpoint": format!("{}/authorize", s.issuer),
        "token_endpoint": format!("{}/token", s.issuer),
        "jwks_uri": format!("{}/jwks", s.issuer),
        "end_session_endpoint": format!("{}/logout", s.issuer),
        "token_endpoint_auth_methods_supported": ["client_secret_basic"],
    }))
    .into_response()
}

async fn fake_jwks(State(s): State<Arc<FakeSuiteIdpState>>) -> Response {
    Json(json!({ "keys": [s.jwk] })).into_response()
}

async fn fake_authorize(
    State(s): State<Arc<FakeSuiteIdpState>>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let challenge = q.get("code_challenge").unwrap().clone();
    let nonce = q.get("nonce").unwrap().clone();
    let state = q.get("state").unwrap().clone();
    let redirect_uri = q.get("redirect_uri").unwrap().clone();
    let code = format!("code-{}", Uuid::new_v4().simple());
    let user = s.next_user.lock().unwrap().clone();
    s.codes.lock().unwrap().insert(
        code.clone(),
        IssuedCode {
            nonce,
            code_challenge: challenge,
            redirect_uri: redirect_uri.clone(),
            user,
        },
    );
    let loc = format!("{redirect_uri}?code={code}&state={state}");
    (StatusCode::FOUND, [(header::LOCATION, loc)]).into_response()
}

async fn fake_token(
    State(s): State<Arc<FakeSuiteIdpState>>,
    headers: HeaderMap,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    let basic = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Basic "))
        .expect("token endpoint requires client_secret_basic");
    let decoded = String::from_utf8(STANDARD.decode(basic).unwrap()).unwrap();
    let (cid, csec) = decoded.split_once(':').unwrap();
    assert_eq!(cid, CLIENT_ID);
    assert_eq!(csec, CLIENT_SECRET);

    let code = form.get("code").unwrap();
    let verifier = form.get("code_verifier").unwrap();
    let redirect_uri = form.get("redirect_uri").unwrap();
    let issued = s.codes.lock().unwrap().remove(code).unwrap();
    assert_eq!(&issued.redirect_uri, redirect_uri);
    let computed = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    assert_eq!(computed, issued.code_challenge);

    let now = s.clock.lock().unwrap().timestamp();
    let header_json = json!({ "alg": "ES256", "kid": "suite-k1", "typ": "JWT" });
    let mut payload = json!({
        "iss": s.issuer,
        "sub": issued.user.sub,
        "aud": CLIENT_ID,
        "exp": now + 300,
        "iat": now,
        "nonce": issued.nonce,
        "email": issued.user.email,
    });
    if let Some(ev) = issued.user.email_verified {
        payload["email_verified"] = json!(ev);
    }
    if let Some(name) = issued.user.name {
        payload["name"] = json!(name);
    }
    if let Some(sid) = issued.user.sid {
        payload["sid"] = json!(sid);
    }
    if let Some(apps) = issued.user.apps {
        payload["apps"] = json!(apps);
    }
    let id_token = sign_es256(&s.kp, &header_json, &payload);
    Json(json!({ "id_token": id_token, "token_type": "Bearer" })).into_response()
}

// ── Test helpers ────────────────────────────────────────────────────────────

fn capturing_mailer() -> (Mailer, Arc<Mutex<Vec<Mail>>>) {
    let sent = Arc::new(Mutex::new(Vec::new()));
    (Mailer::Memory(sent.clone()), sent)
}

fn with_suite_stack(
    state: AppState,
    idp: &FakeSuiteIdp,
    dir: Arc<dyn OrganisationDirectory>,
) -> (AppState, Arc<Mutex<Vec<Mail>>>) {
    let (mailer, sent) = capturing_mailer();
    let suite = SuiteConfig::new(&idp.issuer, CLIENT_ID, CLIENT_SECRET, None, None).unwrap();
    let wh = MembershipWebhookConfig::new(WEBHOOK_SECRET, None).unwrap();
    let bank = Bank::new(Sealer::from_hex(SECRETS_KEY).unwrap());
    let state = state
        .with_auth(Auth::new(APP_URL, mailer))
        .with_bank(bank)
        .with_suite(suite)
        .with_directory(dir)
        .with_membership_webhook(wh);
    (state, sent)
}

fn extract_cookie(res: &Response, name: &str) -> Option<String> {
    let prefix = format!("{name}=");
    res.headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .find_map(|s| {
            let first = s.split(';').next()?.trim();
            let val = first.strip_prefix(&prefix)?;
            (!val.is_empty()).then(|| val.to_owned())
        })
}

async fn drive_suite_sign_in(app: &Router) -> (StatusCode, String, Option<String>) {
    let start_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/auth/suite/start")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(start_res.status(), StatusCode::FOUND);
    let bind_cookie = extract_cookie(&start_res, "payvy_suite_bind").unwrap();
    let auth_url = start_res
        .headers()
        .get(header::LOCATION)
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();

    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let idp_res = client.get(&auth_url).send().await.unwrap();
    assert_eq!(idp_res.status(), reqwest::StatusCode::FOUND);
    let cb_full = idp_res
        .headers()
        .get(reqwest::header::LOCATION)
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    let cb_path = cb_full.strip_prefix(APP_URL).unwrap();

    let cb_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(cb_path)
                .header(header::COOKIE, format!("payvy_suite_bind={bind_cookie}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = cb_res.status();
    let loc = cb_res
        .headers()
        .get(header::LOCATION)
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    let session = extract_cookie(&cb_res, "payvy_session");
    (status, loc, session)
}

async fn send_webhook(app: &Router, now: DateTime<Utc>, body: &Value) -> StatusCode {
    let raw = serde_json::to_vec(body).unwrap();
    let ts = now.timestamp();
    let sig = directory_webhook::sign(WEBHOOK_SECRET.as_bytes(), ts, &raw);
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/webhooks/directory")
                .header("x-webhook-timestamp", ts.to_string())
                .header("x-webhook-signature", sig)
                .header("content-type", "application/json")
                .body(Body::from(raw))
                .unwrap(),
        )
        .await
        .unwrap();
    res.status()
}

async fn setup_linked_company(
    db: &TestDb,
) -> (
    AppState,
    FakeSuiteIdp,
    Arc<FakeOrganisationDirectory>,
    Arc<Mutex<Vec<Mail>>>,
    Uuid,
    Uuid,
    Actor,
) {
    let idp = FakeSuiteIdp::start(db.clock.clone()).await;
    let dir = Arc::new(FakeOrganisationDirectory::new());
    let dir_org_id = Uuid::new_v4();
    let now = (db.state.clock)();
    dir.add_org(dir_org_id, "Northwind Org", true);
    dir.add_member(
        dir_org_id,
        "sub-alice-001",
        "Alice Owner",
        "alice@northwind.example",
        DirectoryRole::Owner,
        now,
    );

    let (state, sent_mail) = with_suite_stack(db.state.clone(), &idp, dir.clone());
    let org = payvy_store::DEFAULT_ORG;

    // Add Alice as initial Admin before linking, then link the company.
    commit(
        &state,
        &Actor::administrator(org, "bootstrap"),
        "person.add",
        json!({
            "email": "alice@northwind.example",
            "name": "Alice Owner",
            "actor": "alice",
            "roles": ["admin"]
        }),
    )
    .await
    .unwrap();

    let alice_with_sub = Actor::person(org, "alice").with_suite_sub("sub-alice-001");
    let prev = payvy_server::commands::run(
        &state,
        &alice_with_sub,
        "suite.link",
        json!({ "directory_organisation_id": dir_org_id }),
        Mode::Preview,
    )
    .await
    .unwrap();
    let token = prev["confirm_token"].as_str().unwrap().to_owned();
    payvy_server::commands::run(
        &state,
        &alice_with_sub,
        "suite.link",
        json!({ "directory_organisation_id": dir_org_id }),
        Mode::Commit {
            confirm_token: Some(token),
        },
    )
    .await
    .unwrap();

    // Note: subsequent calls use plain `Actor::person(org, "alice")` (bound in `suite_subjects`).
    let alice = Actor::person(org, "alice");
    (state, idp, dir, sent_mail, org, dir_org_id, alice)
}

async fn list_events(state: &AppState, org: Uuid) -> Vec<Value> {
    let r = commit(
        state,
        &Actor::administrator(org, "alice"),
        "event.list",
        json!({ "limit": 100 }),
    )
    .await
    .unwrap();
    r["result"]["events"]
        .as_array()
        .cloned()
        .unwrap_or_default()
}

// ── Test 1: Unlinked company is unchanged and makes zero directory calls ───

#[tokio::test]
async fn unlinked_company_person_add_unchanged_no_directory_calls() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let idp = FakeSuiteIdp::start(db.clock.clone()).await;
    let dir = Arc::new(FakeOrganisationDirectory::new());
    let (state, _sent) = with_suite_stack(db.state.clone(), &idp, dir.clone());

    let admin = Actor::administrator(payvy_store::DEFAULT_ORG, "admin");
    let preview = payvy_server::commands::run(
        &state,
        &admin,
        "person.add",
        json!({
            "email": "dana@example.com",
            "name": "Dana",
            "roles": ["approver"]
        }),
        Mode::Preview,
    )
    .await
    .unwrap();
    assert!(preview["result"].get("adds_paid_seat").is_none());
    assert!(preview["result"].get("seat_note").is_none());

    let added = commit(
        &state,
        &admin,
        "person.add",
        json!({
            "email": "dana@example.com",
            "name": "Dana",
            "roles": ["approver"],
            "send_invitation": true
        }),
    )
    .await
    .unwrap();
    assert_eq!(added["result"]["person"]["email"], "dana@example.com");
    assert_eq!(added["result"]["invitation"], "sent");
    assert!(added["result"].get("pending_grant").is_none());
    assert!(dir.invite_calls().is_empty());
    assert!(dir.seat_calls().is_empty());
    assert_eq!(dir.list_members_calls(), 0);

    let listed = commit(&state, &admin, "person.list", json!({}))
        .await
        .unwrap();
    assert!(listed["result"].get("pending_grants").is_none());
    assert!(listed["result"].get("directory_linked").is_none());

    db.drop().await;
}

// ── Test 2: Linked company, already a member -> created, bound, seat added ──

#[tokio::test]
async fn linked_company_existing_member_created_bound_and_seat_added_once() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let (state, _idp, dir, _sent, org, dir_org_id, alice) = setup_linked_company(&db).await;
    let now = (state.clock)();
    dir.add_member(
        dir_org_id,
        "sub-bob-002",
        "Bob Member",
        "bob@northwind.example",
        DirectoryRole::Member,
        now,
    );

    // Preview says "Adds 1 paid seat" and makes NO invite or seat calls.
    let preview = payvy_server::commands::run(
        &state,
        &alice,
        "person.add",
        json!({
            "email": "bob@northwind.example",
            "name": "Bob Member",
            "roles": ["approver"]
        }),
        Mode::Preview,
    )
    .await
    .unwrap();
    assert_eq!(preview["result"]["adds_paid_seat"], json!(true));
    assert_eq!(preview["result"]["seat_note"], "Adds 1 paid seat");
    assert!(dir.invite_calls().is_empty());
    assert!(dir.seat_calls().is_empty());

    // Commit creates person, binds sub, and adds seat once.
    let res = commit(
        &state,
        &alice,
        "person.add",
        json!({
            "email": "bob@northwind.example",
            "name": "Bob Member",
            "roles": ["approver"]
        }),
    )
    .await
    .unwrap();
    assert_eq!(res["result"]["person"]["actor"], "bob");
    assert_eq!(res["result"]["person"]["roles"], json!(["approver"]));
    assert_eq!(res["result"]["seat"]["status"], "added");
    assert_eq!(res["result"]["seat"]["added"], json!(true));
    let events: Vec<&str> = res["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert_eq!(events, vec!["person.added", "person.seat_added"]);

    let seat_calls = dir.seat_calls();
    assert_eq!(seat_calls.len(), 1);
    assert_eq!(seat_calls[0].organisation_id, dir_org_id);
    assert_eq!(seat_calls[0].sub, "sub-bob-002");

    // Verify subject binding was recorded.
    let suite_info = commit(&state, &alice, "suite.get", json!({}))
        .await
        .unwrap();
    let bound: Vec<&str> = suite_info["result"]["bound_people"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["actor"].as_str().unwrap())
        .collect();
    assert!(bound.contains(&"bob"));

    // Changing between company roles does NOT add another seat.
    let changed = commit(
        &state,
        &alice,
        "person.set_roles",
        json!({ "actor": "bob", "roles": ["approver", "payment_releaser"] }),
    )
    .await
    .unwrap();
    assert_eq!(changed["result"]["adds_paid_seat"], json!(false));
    assert_eq!(dir.seat_calls().len(), 1);

    // `person.invite` refuses to email Payvy's link to a company member in a linked company.
    let err = commit(&state, &alice, "person.invite", json!({ "actor": "bob" }))
        .await
        .unwrap_err();
    assert!(matches!(err, CommandError::Conflict(_)));

    let _ = org;
    db.drop().await;
}

// ── Test 3: Not a member -> pending grant, one invite, repeat errors, role update ──

#[tokio::test]
async fn linked_company_non_member_creates_grant_and_updates_without_second_invite() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let (state, _idp, dir, _sent, _org, dir_org_id, alice) = setup_linked_company(&db).await;

    // Preview says "Adds 1 paid seat when they join" and calls neither invite_member nor add_seat.
    let preview = payvy_server::commands::run(
        &state,
        &alice,
        "person.add",
        json!({
            "email": "carol@northwind.example",
            "name": "Carol Pending",
            "roles": ["approver"]
        }),
        Mode::Preview,
    )
    .await
    .unwrap();
    assert_eq!(preview["result"]["adds_paid_seat"], json!(true));
    assert_eq!(
        preview["result"]["seat_note"],
        "Adds 1 paid seat when they join"
    );
    assert!(dir.invite_calls().is_empty());
    assert!(dir.seat_calls().is_empty());

    // Commit creates a pending grant (not an active person) and sends one invite with sign-in open_url.
    let created = commit(
        &state,
        &alice,
        "person.add",
        json!({
            "email": "carol@northwind.example",
            "name": "Carol Pending",
            "roles": ["approver"]
        }),
    )
    .await
    .unwrap();
    assert!(created["result"].get("person").is_none());
    let grant = &created["result"]["pending_grant"];
    assert_eq!(grant["email"], "carol@northwind.example");
    assert_eq!(grant["roles"], json!(["approver"]));
    assert_eq!(grant["state"], "pending");
    assert_eq!(created["events"], json!(["person.grant_created"]));

    let invites = dir.invite_calls();
    assert_eq!(invites.len(), 1);
    assert_eq!(invites[0].organisation_id, dir_org_id);
    assert_eq!(invites[0].inviter_sub, "sub-alice-001");
    assert_eq!(invites[0].email, "carol@northwind.example");
    assert_eq!(
        invites[0].open_url.as_deref(),
        Some("https://app.northwind.example/sign-in")
    );
    assert!(dir.seat_calls().is_empty());

    // person.list shows pending_grants and does NOT show Carol in active people.
    let listed = commit(&state, &alice, "person.list", json!({}))
        .await
        .unwrap();
    assert_eq!(listed["result"]["directory_linked"], json!(true));
    assert_eq!(listed["result"]["people"].as_array().unwrap().len(), 1);
    let grants = listed["result"]["pending_grants"].as_array().unwrap();
    assert_eq!(grants.len(), 1);
    assert_eq!(grants[0]["email"], "carol@northwind.example");
    assert_eq!(grants[0]["state"], "pending");

    // Repeat with same roles is an error ("already invited with these roles") and sends NO invite.
    let dup = commit(
        &state,
        &alice,
        "person.add",
        json!({
            "email": "carol@northwind.example",
            "name": "Carol Pending",
            "roles": ["approver"]
        }),
    )
    .await
    .unwrap_err();
    assert!(matches!(dup, CommandError::Conflict(_)));
    assert!(dup.to_string().contains("already invited with these roles"));
    assert_eq!(dir.invite_calls().len(), 1);

    // Repeat with changed roles updates the grant with an event and sends NO second invite.
    let updated = commit(
        &state,
        &alice,
        "person.add",
        json!({
            "email": "carol@northwind.example",
            "name": "Carol Pending",
            "roles": ["approver", "payment_releaser"]
        }),
    )
    .await
    .unwrap();
    assert_eq!(updated["result"]["updated"], json!(true));
    assert_eq!(
        updated["result"]["pending_grant"]["roles"],
        json!(["approver", "payment_releaser"])
    );
    assert_eq!(updated["events"], json!(["person.grant_updated"]));
    assert_eq!(dir.invite_calls().len(), 1);

    // person.invite re-checks the pending grant with invite_member and says they haven't joined yet.
    let grant_id = updated["result"]["pending_grant"]["id"].as_str().unwrap();
    let check = commit(
        &state,
        &alice,
        "person.invite",
        json!({ "grant_id": grant_id }),
    )
    .await
    .unwrap();
    assert_eq!(check["result"]["joined"], json!(false));
    assert_eq!(check["result"]["email_sent"], json!(false));
    assert_eq!(dir.invite_calls().len(), 2);

    db.drop().await;
}

// ── Test 4: member.joined webhook applies grant, adds seat, dedupes repeats ─

#[tokio::test]
async fn member_joined_webhook_applies_grant_adds_seat_and_is_idempotent() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let (state, _idp, dir, _sent, org, dir_org_id, alice) = setup_linked_company(&db).await;
    let app = payvy_server::router(state.clone());

    let created = commit(
        &state,
        &alice,
        "person.add",
        json!({
            "email": "dave@northwind.example",
            "name": "Dave Joiner",
            "roles": ["ap_clerk", "approver"]
        }),
    )
    .await
    .unwrap();
    let grant_id = created["result"]["pending_grant"]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    // Dave accepts the org invitation and joins the directory organisation.
    let now = (state.clock)();
    dir.add_member(
        dir_org_id,
        "sub-dave-004",
        "Dave Joiner",
        "dave@northwind.example",
        DirectoryRole::Member,
        now,
    );

    // Signed `member.joined` webhook (sub + role, no email in payload).
    let webhook_body = json!({
        "id": "evt-join-1",
        "type": "member.joined",
        "organisation_id": dir_org_id,
        "sub": "sub-dave-004",
        "role": "member"
    });
    assert_eq!(send_webhook(&app, now, &webhook_body).await, StatusCode::OK);

    // Dave is now an active person with those roles, bound to sub-dave-004, and seat added.
    let listed = commit(&state, &alice, "person.list", json!({}))
        .await
        .unwrap();
    let dave = listed["result"]["people"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["email"] == "dave@northwind.example")
        .expect("Dave must be an active person");
    assert_eq!(dave["roles"], json!(["ap_clerk", "approver"]));
    assert!(
        listed["result"]["pending_grants"]
            .as_array()
            .unwrap()
            .is_empty()
    );

    assert_eq!(dir.seat_calls().len(), 1);
    assert_eq!(dir.seat_calls()[0].sub, "sub-dave-004");

    // Check `person.added` event has `via: "directory_grant"` and `grant_id`.
    let events = list_events(&state, org).await;
    let added_ev = events
        .iter()
        .find(|e| e["kind"] == "person.added" && e["payload"]["email"] == "dave@northwind.example")
        .expect("person.added event must exist");
    assert_eq!(added_ev["payload"]["via"], "directory_grant");
    assert_eq!(added_ev["payload"]["grant_id"], grant_id);

    let seat_ev = events
        .iter()
        .find(|e| e["kind"] == "person.seat_added" && e["payload"]["actor"] == "dave")
        .expect("person.seat_added event must exist");
    assert_eq!(seat_ev["payload"]["added"], json!(true));

    // Duplicate webhook with same event_id is a no-op.
    assert_eq!(send_webhook(&app, now, &webhook_body).await, StatusCode::OK);
    assert_eq!(dir.seat_calls().len(), 1);

    // Even a new webhook event_id for the same already-applied grant is a no-op, not an error.
    let second_body = json!({
        "id": "evt-join-2",
        "type": "member.joined",
        "organisation_id": dir_org_id,
        "sub": "sub-dave-004",
        "role": "member"
    });
    assert_eq!(send_webhook(&app, now, &second_body).await, StatusCode::OK);
    assert_eq!(dir.seat_calls().len(), 1);

    db.drop().await;
}

// ── Test 5: First shared sign-in applies grant; unverified email never does ─

#[tokio::test]
async fn first_shared_sign_in_applies_grant_and_refuses_unverified_email() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let (state, idp, dir, _sent, org, dir_org_id, alice) = setup_linked_company(&db).await;
    let app = payvy_server::router(state.clone());

    let created = commit(
        &state,
        &alice,
        "person.add",
        json!({
            "email": "erin@northwind.example",
            "name": "Erin Signin",
            "roles": ["payment_releaser"]
        }),
    )
    .await
    .unwrap();
    let grant_id = created["result"]["pending_grant"]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    // Erin joins the directory org, but signs in first with `email_verified: false`.
    let now = (state.clock)();
    dir.add_member(
        dir_org_id,
        "sub-erin-005",
        "Erin Signin",
        "erin@northwind.example",
        DirectoryRole::Member,
        now,
    );
    idp.set_user(NextUser {
        sub: "sub-erin-005".into(),
        email: "erin@northwind.example".into(),
        name: Some("Erin Signin".into()),
        email_verified: Some(false),
        sid: Some("sid-erin-1".into()),
        apps: Some(vec!["payvy".into()]),
    });

    let (status, loc, cookie) = drive_suite_sign_in(&app).await;
    assert_eq!(status, StatusCode::FOUND);
    assert!(loc.contains("suite_error="));
    assert!(cookie.is_none());
    // Grant must NOT have been applied!
    let listed = commit(&state, &alice, "person.list", json!({}))
        .await
        .unwrap();
    assert_eq!(listed["result"]["people"].as_array().unwrap().len(), 1);
    assert_eq!(
        listed["result"]["pending_grants"].as_array().unwrap().len(),
        1
    );
    assert!(dir.seat_calls().is_empty());

    // Now Erin signs in with `email_verified: true`.
    idp.set_user(NextUser {
        sub: "sub-erin-005".into(),
        email: "erin@northwind.example".into(),
        name: Some("Erin Signin".into()),
        email_verified: Some(true),
        sid: Some("sid-erin-2".into()),
        apps: Some(vec!["payvy".into()]),
    });

    let (status, loc, cookie) = drive_suite_sign_in(&app).await;
    assert_eq!(status, StatusCode::FOUND);
    assert_eq!(loc, "/");
    assert!(cookie.is_some());

    // Grant took effect, person created with roles, bound, seat added.
    let listed = commit(&state, &alice, "person.list", json!({}))
        .await
        .unwrap();
    let erin = listed["result"]["people"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["email"] == "erin@northwind.example")
        .expect("Erin must be created on first shared sign-in");
    assert_eq!(erin["roles"], json!(["payment_releaser"]));
    assert!(
        listed["result"]["pending_grants"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert_eq!(dir.seat_calls().len(), 1);
    assert_eq!(dir.seat_calls()[0].sub, "sub-erin-005");

    let events = list_events(&state, org).await;
    let added_ev = events
        .iter()
        .find(|e| e["kind"] == "person.added" && e["payload"]["email"] == "erin@northwind.example")
        .unwrap();
    assert_eq!(added_ev["payload"]["via"], "directory_grant");
    assert_eq!(added_ev["payload"]["grant_id"], grant_id);

    db.drop().await;
}

// ── Test 6: Grant expiry (14 days) and cancel ───────────────────────────────

#[tokio::test]
async fn expired_grant_never_applies_and_cancel_errors_on_repeat() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let (state, idp, dir, _sent, _org, dir_org_id, alice) = setup_linked_company(&db).await;
    let app = payvy_server::router(state.clone());

    // Grant 1: will be cancelled.
    let g1 = commit(
        &state,
        &alice,
        "person.add",
        json!({
            "email": "frank@northwind.example",
            "name": "Frank Cancel",
            "roles": ["ap_clerk"]
        }),
    )
    .await
    .unwrap();
    let g1_id = g1["result"]["pending_grant"]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    // Grant 2: will expire after 14 days.
    let g2 = commit(
        &state,
        &alice,
        "person.add",
        json!({
            "email": "grace@northwind.example",
            "name": "Grace Expire",
            "roles": ["approver"]
        }),
    )
    .await
    .unwrap();
    let g2_id = g2["result"]["pending_grant"]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    // Cancel Grant 1: succeeds, says org invitation was not withdrawn, errors on repeat.
    let cancelled = commit(
        &state,
        &alice,
        "person.grant_cancel",
        json!({ "grant_id": g1_id }),
    )
    .await
    .unwrap();
    assert_eq!(cancelled["result"]["cancelled"], json!(true));
    assert!(
        cancelled["result"]["note"]
            .as_str()
            .unwrap()
            .contains("invitation was not withdrawn")
    );
    assert_eq!(cancelled["events"], json!(["person.grant_cancelled"]));

    let repeat_cancel = commit(
        &state,
        &alice,
        "person.grant_cancel",
        json!({ "grant_id": g1_id }),
    )
    .await
    .unwrap_err();
    assert!(matches!(repeat_cancel, CommandError::Conflict(_)));

    // Advance 14 days + 1 second: Grant 2 is now expired (still visible for 7 days).
    *db.clock.lock().unwrap() += chrono::Duration::days(14) + chrono::Duration::seconds(1);
    let now = (state.clock)();

    let listed = commit(&state, &alice, "person.list", json!({}))
        .await
        .unwrap();
    let grants = listed["result"]["pending_grants"].as_array().unwrap();
    assert_eq!(grants.len(), 1);
    assert_eq!(grants[0]["id"], g2_id);
    assert_eq!(grants[0]["state"], "expired");

    // Cancelling an expired grant is an error.
    let cancel_expired = commit(
        &state,
        &alice,
        "person.grant_cancel",
        json!({ "grant_id": g2_id }),
    )
    .await
    .unwrap_err();
    assert!(matches!(cancel_expired, CommandError::Conflict(_)));

    // Grace joins the org now: neither webhook, sign-in, nor reconciliation applies the expired grant!
    dir.add_member(
        dir_org_id,
        "sub-grace-006",
        "Grace Expire",
        "grace@northwind.example",
        DirectoryRole::Member,
        now,
    );
    assert_eq!(
        send_webhook(
            &app,
            now,
            &json!({
                "id": "evt-grace-join",
                "type": "member.joined",
                "organisation_id": dir_org_id,
                "sub": "sub-grace-006",
                "role": "member"
            })
        )
        .await,
        StatusCode::OK
    );

    idp.set_user(NextUser {
        sub: "sub-grace-006".into(),
        email: "grace@northwind.example".into(),
        name: Some("Grace Expire".into()),
        email_verified: Some(true),
        sid: Some("sid-grace".into()),
        apps: Some(vec!["payvy".into()]),
    });
    let (_status, loc, cookie) = drive_suite_sign_in(&app).await;
    assert!(loc.contains("suite_error=account"));
    assert!(cookie.is_none());

    let report = directory_worker::tick(&state).await.unwrap();
    assert_eq!(report.grants_applied, 0);

    let listed = commit(&state, &alice, "person.list", json!({}))
        .await
        .unwrap();
    assert_eq!(listed["result"]["people"].as_array().unwrap().len(), 1);
    assert!(dir.seat_calls().is_empty());

    // Advance another 7 days: expired grant is now hidden (> 7 days after expiry).
    db.advance(7);
    let listed = commit(&state, &alice, "person.list", json!({}))
        .await
        .unwrap();
    assert!(
        listed["result"]["pending_grants"]
            .as_array()
            .unwrap()
            .is_empty()
    );

    db.drop().await;
}

// ── Test 7: Seat refused -> role stands, notice appears, hourly retry + 24h backoff + clears on success ─

#[tokio::test]
async fn seat_refused_keeps_role_shows_notice_retries_and_clears_on_success() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let (state, _idp, dir, _sent, _org, dir_org_id, alice) = setup_linked_company(&db).await;
    let now = (state.clock)();
    dir.add_member(
        dir_org_id,
        "sub-heidi-007",
        "Heidi Refused",
        "heidi@northwind.example",
        DirectoryRole::Member,
        now,
    );
    dir.set_seat_error(Some(DirectoryError::SeatRefused(
        SeatRefusal::SeatLimitReached,
    )));

    let res = commit(
        &state,
        &alice,
        "person.add",
        json!({
            "email": "heidi@northwind.example",
            "name": "Heidi Refused",
            "roles": ["approver"]
        }),
    )
    .await
    .unwrap();
    // Role stands despite refusal!
    assert_eq!(res["result"]["person"]["actor"], "heidi");
    assert_eq!(res["result"]["person"]["roles"], json!(["approver"]));
    assert_eq!(res["result"]["seat"]["status"], "refused");
    assert_eq!(res["result"]["seat"]["reason"], "seat_limit_reached");
    assert_eq!(
        res["events"],
        json!(["person.added", "person.seat_refused"])
    );
    assert_eq!(dir.seat_calls().len(), 1);

    // Waiting-on-you notice appears for Admins with exact wording.
    let inbox = commit(&state, &alice, "inbox.get", json!({}))
        .await
        .unwrap();
    let notices = inbox["result"]["directory_notices"].as_array().unwrap();
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0]["kind"], "seat_refused");
    assert_eq!(
        notices[0]["message"],
        "Heidi Refused has a role but no paid seat: the organisation has reached its seat limit. An organisation owner can add a seat in the organisation's billing."
    );

    // Reconciliation within 30 minutes does NOT retry (at most once per person per hour).
    *db.clock.lock().unwrap() += chrono::Duration::minutes(30);
    let r0 = directory_worker::tick(&state).await.unwrap();
    assert_eq!(r0.seats_added, 0);
    assert_eq!(r0.seats_refused, 0);
    assert_eq!(dir.seat_calls().len(), 1);

    // Reconciliation at +1 hour retries once; same reason persists -> backs off to 24h.
    *db.clock.lock().unwrap() += chrono::Duration::minutes(31);
    let r1 = directory_worker::tick(&state).await.unwrap();
    assert_eq!(r1.seats_refused, 1);
    assert_eq!(dir.seat_calls().len(), 2);

    // Reconciliation 2 hours later is skipped (same reason persists < 24h).
    *db.clock.lock().unwrap() += chrono::Duration::hours(2);
    let r2 = directory_worker::tick(&state).await.unwrap();
    assert_eq!(r2.seats_refused, 0);
    assert_eq!(dir.seat_calls().len(), 2);

    // Owner increases seat limit; after 24h, reconciliation retries and succeeds, clearing the notice!
    dir.set_seat_error(None);
    *db.clock.lock().unwrap() += chrono::Duration::hours(22) + chrono::Duration::minutes(1);
    let r3 = directory_worker::tick(&state).await.unwrap();
    assert_eq!(r3.seats_added, 1);
    assert_eq!(dir.seat_calls().len(), 3);

    let inbox_after = commit(&state, &alice, "inbox.get", json!({}))
        .await
        .unwrap();
    assert!(
        inbox_after["result"]["directory_notices"]
            .as_array()
            .unwrap()
            .is_empty()
    );

    db.drop().await;
}

// ── Test 8: `added: false` is recorded as success ───────────────────────────

#[tokio::test]
async fn seat_added_false_is_recorded_as_success() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let (state, _idp, dir, _sent, _org, dir_org_id, alice) = setup_linked_company(&db).await;
    let now = (state.clock)();
    dir.add_member(
        dir_org_id,
        "sub-ivan-008",
        "Ivan Covered",
        "ivan@northwind.example",
        DirectoryRole::Member,
        now,
    );
    dir.set_seat_already_covered(true);

    let res = commit(
        &state,
        &alice,
        "person.add",
        json!({
            "email": "ivan@northwind.example",
            "name": "Ivan Covered",
            "roles": ["ap_clerk"]
        }),
    )
    .await
    .unwrap();
    assert_eq!(res["result"]["seat"]["status"], "added");
    assert_eq!(res["result"]["seat"]["added"], json!(false));
    assert_eq!(res["events"], json!(["person.added", "person.seat_added"]));

    let inbox = commit(&state, &alice, "inbox.get", json!({}))
        .await
        .unwrap();
    assert!(
        inbox["result"]["directory_notices"]
            .as_array()
            .unwrap()
            .is_empty()
    );

    db.drop().await;
}

// ── Test 9: Removing last company role / removing person never lowers seats ─

#[tokio::test]
async fn removing_last_role_or_person_never_calls_seats_and_preview_says_so() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let (state, _idp, dir, _sent, _org, dir_org_id, alice) = setup_linked_company(&db).await;
    let now = (state.clock)();
    dir.add_member(
        dir_org_id,
        "sub-judy-009",
        "Judy Role",
        "judy@northwind.example",
        DirectoryRole::Member,
        now,
    );

    commit(
        &state,
        &alice,
        "person.add",
        json!({
            "email": "judy@northwind.example",
            "name": "Judy Role",
            "roles": ["approver"]
        }),
    )
    .await
    .unwrap();
    assert_eq!(dir.seat_calls().len(), 1);

    // Preview of `person.set_roles` to vendor_owner-only says seat isn't removed.
    let prev_demote = payvy_server::commands::run(
        &state,
        &alice,
        "person.set_roles",
        json!({ "actor": "judy", "roles": ["vendor_owner"] }),
        Mode::Preview,
    )
    .await
    .unwrap();
    assert_eq!(prev_demote["result"]["adds_paid_seat"], json!(false));
    assert_eq!(
        prev_demote["result"]["seat_note"],
        "Their organisation seat isn't removed; an organisation owner manages seats."
    );
    assert_eq!(dir.seat_calls().len(), 1);

    // Commit demotion -> still 1 seat call (no lowering!).
    commit(
        &state,
        &alice,
        "person.set_roles",
        json!({ "actor": "judy", "roles": ["vendor_owner"] }),
    )
    .await
    .unwrap();
    assert_eq!(dir.seat_calls().len(), 1);

    // Re-promoting from vendor_owner-only back to a company role previews "Adds 1 paid seat" and calls add_seat!
    let prev_promote = payvy_server::commands::run(
        &state,
        &alice,
        "person.set_roles",
        json!({ "actor": "judy", "roles": ["ap_clerk"] }),
        Mode::Preview,
    )
    .await
    .unwrap();
    assert_eq!(prev_promote["result"]["adds_paid_seat"], json!(true));
    assert_eq!(prev_promote["result"]["seat_note"], "Adds 1 paid seat");
    assert_eq!(dir.seat_calls().len(), 1);

    let promoted = commit(
        &state,
        &alice,
        "person.set_roles",
        json!({ "actor": "judy", "roles": ["ap_clerk"] }),
    )
    .await
    .unwrap();
    assert_eq!(promoted["result"]["seat"]["status"], "added");
    assert_eq!(dir.seat_calls().len(), 2);

    // Preview & commit of `person.remove` says seat isn't removed and makes NO seat call.
    let prev_remove = payvy_server::commands::run(
        &state,
        &alice,
        "person.remove",
        json!({ "actor": "judy" }),
        Mode::Preview,
    )
    .await
    .unwrap();
    assert_eq!(
        prev_remove["result"]["seat_note"],
        "Their organisation seat isn't removed; an organisation owner manages seats."
    );
    commit(&state, &alice, "person.remove", json!({ "actor": "judy" }))
        .await
        .unwrap();
    assert_eq!(dir.seat_calls().len(), 2);

    db.drop().await;
}

// ── Test 10: Vendor owner-only stays outside directory: no invite, no seat ──

#[tokio::test]
async fn vendor_owner_only_has_no_directory_invite_or_seat() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let (state, _idp, dir, _sent, _org, _dir_org_id, alice) = setup_linked_company(&db).await;

    let res = commit(
        &state,
        &alice,
        "person.add",
        json!({
            "email": "outside@vendor.example",
            "name": "Outside Vendor Owner",
            "roles": ["vendor_owner"],
            "send_invitation": true
        }),
    )
    .await
    .unwrap();
    assert_eq!(res["result"]["person"]["email"], "outside@vendor.example");
    assert_eq!(res["result"]["invitation"], "sent");
    assert!(res["result"].get("pending_grant").is_none());
    assert!(dir.invite_calls().is_empty());
    assert!(dir.seat_calls().is_empty());

    db.drop().await;
}

// ── Test 11: Unbound or non-owner/admin inviter gets plain refusal, nothing stored ─

#[tokio::test]
async fn unbound_or_non_admin_directory_inviter_refused_and_nothing_stored() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let (state, _idp, dir, _sent, org, dir_org_id, alice) = setup_linked_company(&db).await;
    let now = (state.clock)();

    // Case A: Bound Payvy Admin who is only a `DirectoryRole::Member` in the directory.
    dir.add_member(
        dir_org_id,
        "sub-member-admin",
        "Member Admin",
        "member-admin@northwind.example",
        DirectoryRole::Member,
        now,
    );
    commit(
        &state,
        &alice,
        "person.add",
        json!({
            "email": "member-admin@northwind.example",
            "name": "Member Admin",
            "actor": "madmin",
            "roles": ["admin"]
        }),
    )
    .await
    .unwrap();
    let madmin = Actor::person(org, "madmin");
    let err = commit(
        &state,
        &madmin,
        "person.add",
        json!({
            "email": "someone@northwind.example",
            "name": "Someone",
            "roles": ["ap_clerk"]
        }),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, CommandError::Forbidden(_)));
    assert!(err.to_string().contains("organisation owner or admin"));

    // Case B: Unbound Payvy Admin (reset binding so they have no `suite_subjects` row).
    commit(
        &state,
        &alice,
        "suite.reset_person",
        json!({ "actor": "madmin" }),
    )
    .await
    .unwrap();
    let err_unbound = commit(
        &state,
        &madmin,
        "person.add",
        json!({
            "email": "someone2@northwind.example",
            "name": "Someone Two",
            "roles": ["ap_clerk"]
        }),
    )
    .await
    .unwrap_err();
    assert!(matches!(err_unbound, CommandError::Forbidden(_)));
    assert!(
        err_unbound
            .to_string()
            .contains("organisation owner or admin")
    );

    // Nothing was stored in people or pending_grants.
    let listed = commit(&state, &alice, "person.list", json!({}))
        .await
        .unwrap();
    assert!(
        listed["result"]["pending_grants"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert!(
        !listed["result"]["people"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["email"] == "someone@northwind.example"
                || p["email"] == "someone2@northwind.example")
    );

    db.drop().await;
}

// ── Test 12: RateLimited stores nothing and never auto-retries ──────────────

#[tokio::test]
async fn rate_limited_invite_stores_nothing_and_does_not_retry() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let (state, _idp, dir, _sent, _org, _dir_org_id, alice) = setup_linked_company(&db).await;
    dir.set_invite_error(Some(DirectoryError::RateLimited));

    let err = commit(
        &state,
        &alice,
        "person.add",
        json!({
            "email": "limited@northwind.example",
            "name": "Limited Person",
            "roles": ["approver"]
        }),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, CommandError::RateLimited(_)));
    // Called exactly once (no auto-retry).
    assert_eq!(dir.invite_calls().len(), 1);
    assert!(dir.seat_calls().is_empty());

    // Nothing stored.
    let listed = commit(&state, &alice, "person.list", json!({}))
        .await
        .unwrap();
    assert_eq!(listed["result"]["people"].as_array().unwrap().len(), 1);
    assert!(
        listed["result"]["pending_grants"]
            .as_array()
            .unwrap()
            .is_empty()
    );

    db.drop().await;
}

// ── Test 13: No HTTP while an advisory lock is held; add_seat runs after commit ─

#[tokio::test]
async fn no_advisory_lock_held_across_directory_http_and_seat_runs_after_commit() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let (state, _idp, dir, _sent, org, dir_org_id, alice) = setup_linked_company(&db).await;
    let now = (state.clock)();
    dir.add_member(
        dir_org_id,
        "sub-lockcheck-013",
        "Lock Check",
        "lockcheck@northwind.example",
        DirectoryRole::Member,
        now,
    );

    // Connect a separate inspection connection to the test database so we can
    // verify `pg_locks` and committed rows at the exact instant each directory
    // HTTP call runs!
    let db_url = db.app_url.clone();
    let observed = Arc::new(Mutex::new(Vec::<(&'static str, i64, bool)>::new()));
    let observed_clone = observed.clone();
    let db_url_clone = db_url.clone();

    dir.set_before_http_hook(Some(Arc::new(move |op: &'static str| {
        let observed = observed_clone.clone();
        let url = db_url_clone.clone();
        Box::pin(async move {
            let mut conn = PgConnection::connect(&url).await.unwrap();
            let lock_count: i64 = sqlx::query(
                "SELECT count(*) AS cnt
                   FROM pg_locks
                  WHERE locktype = 'advisory'
                    AND granted
                    AND database = (SELECT oid FROM pg_database WHERE datname = current_database())",
            )
            .fetch_one(&mut conn)
            .await
            .unwrap()
            .get("cnt");
            // Check whether the newly added person row is already committed!
            sqlx::query("SELECT set_config('payvy.org_id', $1, false)")
                .bind(org.to_string())
                .execute(&mut conn)
                .await
                .unwrap();
            let person_visible: bool = sqlx::query(
                "SELECT EXISTS (SELECT 1 FROM people WHERE org_id = $1 AND email = 'lockcheck@northwind.example' AND removed_at IS NULL) AS ok",
            )
            .bind(org)
            .fetch_one(&mut conn)
            .await
            .unwrap()
            .get("ok");
            observed.lock().unwrap().push((op, lock_count, person_visible));
        })
    })));

    commit(
        &state,
        &alice,
        "person.add",
        json!({
            "email": "lockcheck@northwind.example",
            "name": "Lock Check",
            "roles": ["approver"]
        }),
    )
    .await
    .unwrap();

    // Clear hook before dropping db.
    dir.set_before_http_hook(None);

    let obs = observed.lock().unwrap().clone();
    assert_eq!(
        obs.len(),
        2,
        "expected invite_member then add_seat: {obs:?}"
    );
    assert_eq!(obs[0].0, "invite_member");
    assert_eq!(obs[0].1, 0, "advisory lock held during invite_member!");
    assert!(!obs[0].2, "person should not exist before invite_member");

    assert_eq!(obs[1].0, "add_seat");
    assert_eq!(obs[1].1, 0, "advisory lock held during add_seat!");
    assert!(
        obs[1].2,
        "person row MUST already be committed before add_seat runs!"
    );

    db.drop().await;
}

// ── Extra: Hourly reconciliation applies unique pending grants, skips ambiguous ─

#[tokio::test]
async fn hourly_reconciliation_applies_live_grants_and_skips_ambiguous_members() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let (state, _idp, dir, _sent, _org, dir_org_id, alice) = setup_linked_company(&db).await;

    commit(
        &state,
        &alice,
        "person.add",
        json!({
            "email": "unique@northwind.example",
            "name": "Unique Joiner",
            "roles": ["approver"]
        }),
    )
    .await
    .unwrap();
    commit(
        &state,
        &alice,
        "person.add",
        json!({
            "email": "ambig@northwind.example",
            "name": "Ambiguous Joiner",
            "roles": ["ap_clerk"]
        }),
    )
    .await
    .unwrap();

    let now = (state.clock)();
    dir.add_member(
        dir_org_id,
        "sub-unique-1",
        "Unique Joiner",
        "unique@northwind.example",
        DirectoryRole::Member,
        now,
    );
    // Two members share the exact same email: reconciliation must NOT apply the grant.
    dir.add_member(
        dir_org_id,
        "sub-ambig-1",
        "Ambig One",
        "ambig@northwind.example",
        DirectoryRole::Member,
        now,
    );
    dir.add_member(
        dir_org_id,
        "sub-ambig-2",
        "Ambig Two",
        "ambig@northwind.example",
        DirectoryRole::Member,
        now,
    );

    let report = directory_worker::tick(&state).await.unwrap();
    assert_eq!(report.grants_applied, 1);
    assert_eq!(report.seats_added, 1);

    let listed = commit(&state, &alice, "person.list", json!({}))
        .await
        .unwrap();
    let people = listed["result"]["people"].as_array().unwrap();
    assert!(
        people
            .iter()
            .any(|p| p["email"] == "unique@northwind.example")
    );
    assert!(
        !people
            .iter()
            .any(|p| p["email"] == "ambig@northwind.example")
    );
    let grants = listed["result"]["pending_grants"].as_array().unwrap();
    assert_eq!(grants.len(), 1);
    assert_eq!(grants[0]["email"], "ambig@northwind.example");

    db.drop().await;
}
