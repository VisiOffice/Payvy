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

    // person.invite on a pending grant is throttled for 5 minutes (same as legacy path).
    let grant_id = updated["result"]["pending_grant"]["id"].as_str().unwrap();
    let throttled = commit(
        &state,
        &alice,
        "person.invite",
        json!({ "grant_id": grant_id }),
    )
    .await
    .unwrap_err();
    assert!(matches!(throttled, CommandError::Conflict(_)));
    assert!(throttled.to_string().contains("less than 5 minutes ago"));
    assert_eq!(dir.invite_calls().len(), 1);

    // Advance 5 minutes; updating roles does NOT reset last_invited_at, so
    // person.invite immediately succeeds afterwards.
    *db.clock.lock().unwrap() += chrono::Duration::minutes(5);
    let updated2 = commit(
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
    assert_eq!(updated2["result"]["updated"], json!(true));
    assert_eq!(dir.invite_calls().len(), 1);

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

    // Immediately re-inviting again is throttled for another 5 minutes.
    let throttled2 = commit(
        &state,
        &alice,
        "person.invite",
        json!({ "grant_id": grant_id }),
    )
    .await
    .unwrap_err();
    assert!(matches!(throttled2, CommandError::Conflict(_)));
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
    // Seat count (2) already covers both members (Alice + Judy), so the fake
    // returns its computed `added: false` rather than always `true`.
    assert_eq!(promoted["result"]["seat"]["added"], json!(false));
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

// ── Test 13: No advisory locks, row locks, or idle-in-tx across directory HTTP ─

#[derive(Debug, Clone)]
struct HttpLockObservation {
    op: &'static str,
    advisory_locks: i64,
    row_or_write_locks: i64,
    idle_in_tx: i64,
    lockcheck_person_visible: bool,
}

#[tokio::test]
async fn no_locks_or_idle_tx_held_across_directory_http_all_paths() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let (state, idp, dir, _sent, org, dir_org_id, alice) = setup_linked_company(&db).await;
    let app = payvy_server::router(state.clone());
    let now = (state.clock)();

    // Prepare subjects for each path:
    // 1. person.add (existing member)
    dir.add_member(
        dir_org_id,
        "sub-lockcheck-013",
        "Lock Check",
        "lockcheck@northwind.example",
        DirectoryRole::Member,
        now,
    );
    // 3. person.set_roles (unbound vendor_owner who is already a directory member)
    commit(
        &state,
        &alice,
        "person.add",
        json!({
            "email": "promote-lock@northwind.example",
            "name": "Promote Lock",
            "actor": "promotelock",
            "roles": ["vendor_owner"]
        }),
    )
    .await
    .unwrap();
    dir.add_member(
        dir_org_id,
        "sub-promote-lock",
        "Promote Lock",
        "promote-lock@northwind.example",
        DirectoryRole::Member,
        now,
    );

    // Connect a separate inspection connection to the test database so we can
    // assert zero advisory locks, zero row/write locks, and zero `idle in
    // transaction` sessions at the exact instant EVERY directory call runs.
    let db_url = db.app_url.clone();
    let observed = Arc::new(Mutex::new(Vec::<HttpLockObservation>::new()));
    let observed_clone = observed.clone();
    let db_url_clone = db_url.clone();

    dir.set_before_http_hook(Some(Arc::new(move |op: &'static str| {
        let observed = observed_clone.clone();
        let url = db_url_clone.clone();
        Box::pin(async move {
            let mut conn = PgConnection::connect(&url).await.unwrap();
            let advisory_locks: i64 = sqlx::query(
                "SELECT count(*) AS cnt
                   FROM pg_locks
                  WHERE locktype = 'advisory'
                    AND granted
                    AND pid <> pg_backend_pid()
                    AND database = (SELECT oid FROM pg_database WHERE datname = current_database())",
            )
            .fetch_one(&mut conn)
            .await
            .unwrap()
            .get("cnt");
            let row_or_write_locks: i64 = sqlx::query(
                "SELECT count(*) AS cnt
                   FROM pg_locks
                  WHERE granted
                    AND pid <> pg_backend_pid()
                    AND (
                        (locktype IN ('tuple', 'transactionid')
                            AND pid IN (
                                SELECT pid FROM pg_stat_activity
                                 WHERE datname = current_database()
                                   AND pid <> pg_backend_pid()
                            ))
                        OR (locktype = 'relation'
                            AND database = (SELECT oid FROM pg_database WHERE datname = current_database())
                            AND mode IN (
                                'RowShareLock',
                                'RowExclusiveLock',
                                'ShareUpdateExclusiveLock',
                                'ShareLock',
                                'ShareRowExclusiveLock',
                                'ExclusiveLock',
                                'AccessExclusiveLock'
                            ))
                    )",
            )
            .fetch_one(&mut conn)
            .await
            .unwrap()
            .get("cnt");
            let idle_in_tx: i64 = sqlx::query(
                "SELECT count(*) AS cnt
                   FROM pg_stat_activity
                  WHERE datname = current_database()
                    AND pid <> pg_backend_pid()
                    AND state IN ('idle in transaction', 'idle in transaction (aborted)')",
            )
            .fetch_one(&mut conn)
            .await
            .unwrap()
            .get("cnt");
            sqlx::query("SELECT set_config('payvy.org_id', $1, false)")
                .bind(org.to_string())
                .execute(&mut conn)
                .await
                .unwrap();
            let lockcheck_person_visible: bool = sqlx::query(
                "SELECT EXISTS (SELECT 1 FROM people WHERE org_id = $1 AND email = 'lockcheck@northwind.example' AND removed_at IS NULL) AS ok",
            )
            .bind(org)
            .fetch_one(&mut conn)
            .await
            .unwrap()
            .get("ok");
            observed.lock().unwrap().push(HttpLockObservation {
                op,
                advisory_locks,
                row_or_write_locks,
                idle_in_tx,
                lockcheck_person_visible,
            });
        })
    })));

    // Path 1: person.add (preview list_members, commit invite_member -> add_seat after commit)
    payvy_server::commands::run(
        &state,
        &alice,
        "person.add",
        json!({
            "email": "lockcheck@northwind.example",
            "name": "Lock Check",
            "roles": ["approver"]
        }),
        Mode::Preview,
    )
    .await
    .unwrap();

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

    let add_obs = observed.lock().unwrap().clone();
    assert_eq!(
        add_obs.len(),
        3,
        "expected list_members, invite_member, add_seat: {add_obs:?}"
    );
    assert_eq!(add_obs[0].op, "list_members");
    assert_eq!(add_obs[1].op, "invite_member");
    assert!(
        !add_obs[1].lockcheck_person_visible,
        "person should not exist before invite_member"
    );
    assert_eq!(add_obs[2].op, "add_seat");
    assert!(
        add_obs[2].lockcheck_person_visible,
        "person row MUST already be committed before add_seat runs!"
    );

    // Path 2: person.invite on a pending grant (invite_member -> AlreadyMember -> add_seat)
    let inv_grant = commit(
        &state,
        &alice,
        "person.add",
        json!({
            "email": "invite-lock@northwind.example",
            "name": "Invite Lock",
            "roles": ["ap_clerk"]
        }),
    )
    .await
    .unwrap();
    let inv_grant_id = inv_grant["result"]["pending_grant"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    *db.clock.lock().unwrap() += chrono::Duration::minutes(5);
    let t_inv = (state.clock)();
    dir.add_member(
        dir_org_id,
        "sub-invite-lock",
        "Invite Lock",
        "invite-lock@northwind.example",
        DirectoryRole::Member,
        t_inv,
    );
    commit(
        &state,
        &alice,
        "person.invite",
        json!({ "grant_id": inv_grant_id }),
    )
    .await
    .unwrap();

    // Path 3: person.set_roles (unbound -> first company role: list_members -> add_seat)
    commit(
        &state,
        &alice,
        "person.set_roles",
        json!({ "actor": "promotelock", "roles": ["approver"] }),
    )
    .await
    .unwrap();

    // Path 4: member.joined webhook applying a pending grant (list_members -> add_seat)
    commit(
        &state,
        &alice,
        "person.add",
        json!({
            "email": "wh-lock@northwind.example",
            "name": "Webhook Lock",
            "roles": ["ap_clerk"]
        }),
    )
    .await
    .unwrap();
    let t_wh = (state.clock)();
    dir.add_member(
        dir_org_id,
        "sub-wh-lock",
        "Webhook Lock",
        "wh-lock@northwind.example",
        DirectoryRole::Member,
        t_wh,
    );
    assert_eq!(
        send_webhook(
            &app,
            t_wh,
            &json!({
                "id": "evt-wh-lock-1",
                "type": "member.joined",
                "organisation_id": dir_org_id,
                "sub": "sub-wh-lock",
                "role": "member"
            })
        )
        .await,
        StatusCode::OK
    );

    // Path 5: Shared sign-in applying a pending grant (list_organisations -> check_membership -> add_seat)
    commit(
        &state,
        &alice,
        "person.add",
        json!({
            "email": "signin-lock@northwind.example",
            "name": "Signin Lock",
            "roles": ["approver"]
        }),
    )
    .await
    .unwrap();
    let t_si = (state.clock)();
    dir.add_member(
        dir_org_id,
        "sub-signin-lock",
        "Signin Lock",
        "signin-lock@northwind.example",
        DirectoryRole::Member,
        t_si,
    );
    idp.set_user(NextUser {
        sub: "sub-signin-lock".into(),
        email: "signin-lock@northwind.example".into(),
        name: Some("Signin Lock".into()),
        email_verified: Some(true),
        sid: Some("sid-signin-lock".into()),
        apps: Some(vec!["payvy".into()]),
    });
    let (status, loc, cookie) = drive_suite_sign_in(&app).await;
    assert_eq!(status, StatusCode::FOUND);
    assert_eq!(loc, "/");
    assert!(cookie.is_some());

    // Clear hook before dropping db.
    dir.set_before_http_hook(None);

    let all_obs = observed.lock().unwrap().clone();
    assert!(
        all_obs.len() >= 12,
        "expected observations across add, invite, set_roles, webhook, and sign-in: {all_obs:?}"
    );
    for obs in &all_obs {
        assert_eq!(
            obs.advisory_locks, 0,
            "advisory lock held during {}: {obs:?}",
            obs.op
        );
        assert_eq!(
            obs.row_or_write_locks, 0,
            "row/write lock held during {}: {obs:?}",
            obs.op
        );
        assert_eq!(
            obs.idle_in_tx, 0,
            "idle in transaction session open during {}: {obs:?}",
            obs.op
        );
    }

    db.drop().await;
}

// ── Test 14: Durable seat_pending on Unavailable -> 24h notice -> reconciliation recovers ─

#[tokio::test]
async fn seat_pending_survives_unavailable_surfaces_after_24h_and_reconciliation_recovers() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let (state, _idp, dir, _sent, org, dir_org_id, alice) = setup_linked_company(&db).await;
    let now = (state.clock)();
    dir.add_member(
        dir_org_id,
        "sub-unavail-14",
        "Uma Outage",
        "uma@northwind.example",
        DirectoryRole::Member,
        now,
    );
    dir.set_seat_error(Some(DirectoryError::Unavailable));

    let res = commit(
        &state,
        &alice,
        "person.add",
        json!({
            "email": "uma@northwind.example",
            "name": "Uma Outage",
            "roles": ["approver"]
        }),
    )
    .await
    .unwrap();
    let person_id: Uuid = res["result"]["person"]["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(res["result"]["person"]["actor"], "uma");
    assert!(res["result"].get("seat").is_none());
    assert_eq!(dir.seat_calls().len(), 1);

    // Durable `seat_pending` marker exists in DB.
    {
        let mut tx = state.store.begin(org).await.unwrap();
        let marker = payvy_store::suite::get_directory_notice(
            &mut tx,
            org,
            "seat_pending",
            &person_id.to_string(),
        )
        .await
        .unwrap();
        tx.rollback().await.unwrap();
        assert!(
            marker.is_some(),
            "seat_pending marker must exist after Unavailable"
        );
    }

    // Hidden from Waiting on you while retrying (< 24h).
    let inbox_early = commit(&state, &alice, "inbox.get", json!({}))
        .await
        .unwrap();
    assert!(
        inbox_early["result"]["directory_notices"]
            .as_array()
            .unwrap()
            .is_empty(),
        "seat_pending must stay hidden from Waiting on you before 24h"
    );

    // Within 1h, reconciliation skips.
    *db.clock.lock().unwrap() += chrono::Duration::minutes(30);
    let r0 = directory_worker::tick(&state).await.unwrap();
    assert_eq!(r0.seats_added, 0);
    assert_eq!(dir.seat_calls().len(), 1);

    // At +1h, reconciliation retries once, still gets Unavailable -> backs off to 24h.
    *db.clock.lock().unwrap() += chrono::Duration::minutes(31);
    let r1 = directory_worker::tick(&state).await.unwrap();
    assert_eq!(r1.seats_added, 0);
    assert_eq!(dir.seat_calls().len(), 2);

    // At +2h after retry, skipped (24h persistent backoff) and still hidden (< 24h total).
    *db.clock.lock().unwrap() += chrono::Duration::hours(2);
    let r2 = directory_worker::tick(&state).await.unwrap();
    assert_eq!(r2.seats_added, 0);
    assert_eq!(dir.seat_calls().len(), 2);

    // Advance to 24h after initial transient failure: Waiting on you now surfaces the notice!
    *db.clock.lock().unwrap() += chrono::Duration::hours(21);
    let inbox_24h = commit(&state, &alice, "inbox.get", json!({}))
        .await
        .unwrap();
    let notices = inbox_24h["result"]["directory_notices"].as_array().unwrap();
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0]["kind"], "seat_pending");
    assert_eq!(
        notices[0]["message"],
        "Couldn't add a paid seat for Uma Outage yet — retrying"
    );

    // Directory recovers; once 24h has elapsed since last attempt, reconciliation adds seat & clears marker.
    dir.set_seat_error(None);
    *db.clock.lock().unwrap() += chrono::Duration::hours(2);
    let r3 = directory_worker::tick(&state).await.unwrap();
    assert_eq!(r3.seats_added, 1);
    assert_eq!(dir.seat_calls().len(), 3);

    {
        let mut tx = state.store.begin(org).await.unwrap();
        let marker = payvy_store::suite::get_directory_notice(
            &mut tx,
            org,
            "seat_pending",
            &person_id.to_string(),
        )
        .await
        .unwrap();
        tx.rollback().await.unwrap();
        assert!(
            marker.is_none(),
            "seat_pending marker must be cleared after seat added"
        );
    }

    let inbox_after = commit(&state, &alice, "inbox.get", json!({}))
        .await
        .unwrap();
    assert!(
        inbox_after["result"]["directory_notices"]
            .as_array()
            .unwrap()
            .is_empty()
    );

    let events = list_events(&state, org).await;
    assert!(
        events
            .iter()
            .any(|e| e["kind"] == "person.seat_added" && e["payload"]["actor"] == "uma")
    );

    db.drop().await;
}

// ── Test 15: Crash between commit and add_seat -> reconciliation recovers ───

#[tokio::test]
async fn seat_pending_recovers_after_simulated_crash_before_add_seat() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let (state, _idp, dir, _sent, org, dir_org_id, alice) = setup_linked_company(&db).await;
    let now = (state.clock)();
    let suite_issuer = state.suite.as_ref().unwrap().issuer.clone();
    dir.add_member(
        dir_org_id,
        "sub-crash-15",
        "Carl Crash",
        "carl@northwind.example",
        DirectoryRole::Member,
        now,
    );

    // Simulate a committed role grant whose process crashed before
    // `execute_post_commit_seat` ever ran: person + company role + binding +
    // unattempted `seat_pending` marker committed, with ZERO `add_seat` calls.
    let person_id = {
        let mut tx = state.store.begin(org).await.unwrap();
        let person = payvy_store::insert_person(
            &mut tx,
            &payvy_store::NewPerson {
                org_id: org,
                actor: "carl",
                email: "carl@northwind.example",
                name: "Carl Crash",
                created_at: now,
                created_by: "alice",
            },
        )
        .await
        .unwrap()
        .unwrap();
        payvy_store::set_actor_roles(&mut tx, org, "carl", &[payvy_store::Role::Approver])
            .await
            .unwrap();
        payvy_store::suite::check_or_bind_subject(
            &mut tx,
            org,
            &suite_issuer,
            person.id,
            "sub-crash-15",
            now,
        )
        .await
        .unwrap();
        payvy_store::suite::upsert_directory_notice(
            &mut tx,
            org,
            "seat_pending",
            &person.id.to_string(),
            Some(person.id),
            &json!({
                "person_id": person.id,
                "actor": person.actor,
                "name": person.name,
                "email": person.email,
                "sub": "sub-crash-15",
                "last_error": Value::Null,
                "last_attempt_at": Value::Null,
                "first_failed_at": Value::Null,
                "same_reason_persisted": false,
            }),
            now,
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
        person.id
    };

    assert!(dir.seat_calls().is_empty());

    // While the never-attempted marker is younger than 5 minutes, reconciliation
    // skips it so it does not duplicate an in-flight post-commit call.
    let early = directory_worker::tick(&state).await.unwrap();
    assert_eq!(early.seats_added, 0);
    assert!(dir.seat_calls().is_empty());

    *db.clock.lock().unwrap() += chrono::Duration::minutes(4);
    let still_early = directory_worker::tick(&state).await.unwrap();
    assert_eq!(still_early.seats_added, 0);
    assert!(dir.seat_calls().is_empty());

    // Once the marker is at least 5 minutes old, reconciliation treats it as a
    // crash leftover and recovers the seat.
    *db.clock.lock().unwrap() += chrono::Duration::minutes(1);
    let report = directory_worker::tick(&state).await.unwrap();
    assert_eq!(report.seats_added, 1);
    assert_eq!(dir.seat_calls().len(), 1);
    assert_eq!(dir.seat_calls()[0].sub, "sub-crash-15");

    let mut tx = state.store.begin(org).await.unwrap();
    let marker = payvy_store::suite::get_directory_notice(
        &mut tx,
        org,
        "seat_pending",
        &person_id.to_string(),
    )
    .await
    .unwrap();
    tx.rollback().await.unwrap();
    assert!(marker.is_none());

    let events = list_events(&state, org).await;
    assert!(
        events
            .iter()
            .any(|e| e["kind"] == "person.seat_added" && e["payload"]["actor"] == "carl")
    );

    let _ = alice;
    db.drop().await;
}

// ── Test 16: person.set_roles "when they join" adds seat once bound ─────────

#[tokio::test]
async fn set_roles_when_they_join_adds_seat_on_signin_webhook_and_reconciliation() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let (state, idp, dir, _sent, org, dir_org_id, alice) = setup_linked_company(&db).await;
    let app = payvy_server::router(state.clone());

    // Add three unbound Vendor owner-only people (outside directory: no invite, no seat).
    for (actor, name, email) in [
        (
            "join-signin",
            "Join Signin",
            "join-signin@northwind.example",
        ),
        (
            "join-webhook",
            "Join Webhook",
            "join-webhook@northwind.example",
        ),
        (
            "join-reconcile",
            "Join Reconcile",
            "join-reconcile@northwind.example",
        ),
    ] {
        commit(
            &state,
            &alice,
            "person.add",
            json!({
                "email": email,
                "name": name,
                "actor": actor,
                "roles": ["vendor_owner"]
            }),
        )
        .await
        .unwrap();
    }
    assert!(dir.seat_calls().is_empty());

    // Promote all three to their first company role while none are in the directory yet.
    for actor in ["join-signin", "join-webhook", "join-reconcile"] {
        let prev = payvy_server::commands::run(
            &state,
            &alice,
            "person.set_roles",
            json!({ "actor": actor, "roles": ["approver"] }),
            Mode::Preview,
        )
        .await
        .unwrap();
        assert_eq!(prev["result"]["adds_paid_seat"], json!(true));
        assert_eq!(
            prev["result"]["seat_note"],
            "Adds 1 paid seat when they join"
        );

        let committed = commit(
            &state,
            &alice,
            "person.set_roles",
            json!({ "actor": actor, "roles": ["approver"] }),
        )
        .await
        .unwrap();
        assert_eq!(
            committed["result"]["seat_note"],
            "Adds 1 paid seat when they join"
        );
        assert!(committed["result"].get("seat").is_none());
    }
    assert!(dir.seat_calls().is_empty());

    // Even after 25 hours, unbound "when they join" markers do NOT surface as transient failures.
    *db.clock.lock().unwrap() += chrono::Duration::hours(25);
    let inbox = commit(&state, &alice, "inbox.get", json!({}))
        .await
        .unwrap();
    assert!(
        inbox["result"]["directory_notices"]
            .as_array()
            .unwrap()
            .is_empty()
    );

    let now = (state.clock)();

    // Path A: First shared sign-in (`EmailMatch::Matched` in suite_auth.rs) binds and adds seat.
    dir.add_member(
        dir_org_id,
        "sub-join-signin",
        "Join Signin",
        "join-signin@northwind.example",
        DirectoryRole::Member,
        now,
    );
    idp.set_user(NextUser {
        sub: "sub-join-signin".into(),
        email: "join-signin@northwind.example".into(),
        name: Some("Join Signin".into()),
        email_verified: Some(true),
        sid: Some("sid-js-1".into()),
        apps: Some(vec!["payvy".into()]),
    });
    let (status, loc, cookie) = drive_suite_sign_in(&app).await;
    assert_eq!(status, StatusCode::FOUND);
    assert_eq!(loc, "/");
    assert!(cookie.is_some());
    assert_eq!(dir.seat_calls().len(), 1);
    assert_eq!(dir.seat_calls()[0].sub, "sub-join-signin");

    // Path B: `member.joined` webhook binds and adds seat.
    dir.add_member(
        dir_org_id,
        "sub-join-webhook",
        "Join Webhook",
        "join-webhook@northwind.example",
        DirectoryRole::Member,
        now,
    );
    assert_eq!(
        send_webhook(
            &app,
            now,
            &json!({
                "id": "evt-setroles-wh-1",
                "type": "member.joined",
                "organisation_id": dir_org_id,
                "sub": "sub-join-webhook",
                "email_verified": true,
                "role": "member"
            })
        )
        .await,
        StatusCode::OK
    );
    assert_eq!(dir.seat_calls().len(), 2);
    assert_eq!(dir.seat_calls()[1].sub, "sub-join-webhook");

    // Path C: Hourly reconciliation binds and adds seat.
    dir.add_member(
        dir_org_id,
        "sub-join-reconcile",
        "Join Reconcile",
        "join-reconcile@northwind.example",
        DirectoryRole::Member,
        now,
    );
    let rep = directory_worker::tick(&state).await.unwrap();
    assert_eq!(rep.seats_added, 1);
    assert_eq!(dir.seat_calls().len(), 3);
    assert_eq!(dir.seat_calls()[2].sub, "sub-join-reconcile");

    // All three `seat_pending` markers are cleared.
    let mut tx = state.store.begin(org).await.unwrap();
    let remaining =
        payvy_store::suite::list_directory_notices_of_kind(&mut tx, org, "seat_pending")
            .await
            .unwrap();
    tx.rollback().await.unwrap();
    assert!(remaining.is_empty());

    // Negative check (same verified-email bind rules as sign-in): if a
    // `member.joined` webhook or reconciliation sees a `sub` already bound to
    // another person (or an ambiguous directory email), it refuses silently and
    // makes no `add_seat` call.
    commit(
        &state,
        &alice,
        "person.add",
        json!({
            "email": "conflict-bind@northwind.example",
            "name": "Conflict Bind",
            "actor": "conflictbind",
            "roles": ["vendor_owner"]
        }),
    )
    .await
    .unwrap();
    commit(
        &state,
        &alice,
        "person.set_roles",
        json!({ "actor": "conflictbind", "roles": ["approver"] }),
    )
    .await
    .unwrap();
    // Same `sub-join-signin` already bound to `join-signin` appears with conflictbind's email,
    // AND a second directory member shares the exact same email (ambiguous):
    // neither webhook nor reconciliation binds.
    dir.add_member(
        dir_org_id,
        "sub-join-signin",
        "Conflict One",
        "conflict-bind@northwind.example",
        DirectoryRole::Member,
        now,
    );
    dir.add_member(
        dir_org_id,
        "sub-ambig-conflict-2",
        "Conflict Two",
        "conflict-bind@northwind.example",
        DirectoryRole::Member,
        now,
    );
    assert_eq!(
        send_webhook(
            &app,
            now,
            &json!({
                "id": "evt-setroles-conflict-1",
                "type": "member.joined",
                "organisation_id": dir_org_id,
                "sub": "sub-join-signin",
                "email_verified": true,
                "role": "member"
            })
        )
        .await,
        StatusCode::OK
    );
    assert_eq!(
        send_webhook(
            &app,
            now,
            &json!({
                "id": "evt-setroles-conflict-2",
                "type": "member.joined",
                "organisation_id": dir_org_id,
                "sub": "sub-ambig-conflict-2",
                "email_verified": true,
                "role": "member"
            })
        )
        .await,
        StatusCode::OK
    );
    let rep_conflict = directory_worker::tick(&state).await.unwrap();
    assert_eq!(rep_conflict.seats_added, 0);
    assert_eq!(dir.seat_calls().len(), 3);

    db.drop().await;
}

// ── Test 17: Preview 60s member-list cache & live commit re-check ───────────

#[tokio::test]
async fn previews_use_60s_member_list_cache_and_commit_rechecks_live() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let (state, _idp, dir, _sent, _org, dir_org_id, alice) = setup_linked_company(&db).await;
    let app = payvy_server::router(state.clone());

    // Create an unbound vendor_owner so we can test person.set_roles preview too.
    commit(
        &state,
        &alice,
        "person.add",
        json!({
            "email": "cache-vo@northwind.example",
            "name": "Cache VO",
            "actor": "cachevo",
            "roles": ["vendor_owner"]
        }),
    )
    .await
    .unwrap();

    let before_calls = dir.list_members_calls();

    // Multiple previews within 60 seconds hit list_members only ONCE.
    for email in ["one@northwind.example", "two@northwind.example"] {
        let p = payvy_server::commands::run(
            &state,
            &alice,
            "person.add",
            json!({ "email": email, "name": "Preview", "roles": ["approver"] }),
            Mode::Preview,
        )
        .await
        .unwrap();
        assert_eq!(p["result"]["seat_note"], "Adds 1 paid seat when they join");
    }
    let p_roles = payvy_server::commands::run(
        &state,
        &alice,
        "person.set_roles",
        json!({ "actor": "cachevo", "roles": ["approver"] }),
        Mode::Preview,
    )
    .await
    .unwrap();
    assert_eq!(
        p_roles["result"]["seat_note"],
        "Adds 1 paid seat when they join"
    );
    assert_eq!(dir.list_members_calls(), before_calls + 1);

    // A new member joins while cache is warm: preview still uses cache, commit re-checks live!
    let now = (state.clock)();
    dir.add_member(
        dir_org_id,
        "sub-fresh-17",
        "Fresh Member",
        "fresh@northwind.example",
        DirectoryRole::Member,
        now,
    );
    let stale_prev = payvy_server::commands::run(
        &state,
        &alice,
        "person.add",
        json!({ "email": "fresh@northwind.example", "name": "Fresh Member", "roles": ["approver"] }),
        Mode::Preview,
    )
    .await
    .unwrap();
    assert_eq!(
        stale_prev["result"]["seat_note"],
        "Adds 1 paid seat when they join"
    );
    assert_eq!(dir.list_members_calls(), before_calls + 1);

    // Commit re-checks via invite_member and adds them directly as a member!
    let committed = commit(
        &state,
        &alice,
        "person.add",
        json!({ "email": "fresh@northwind.example", "name": "Fresh Member", "roles": ["approver"] }),
    )
    .await
    .unwrap();
    assert_eq!(
        committed["result"]["person"]["email"],
        "fresh@northwind.example"
    );
    assert_eq!(committed["result"]["seat"]["status"], "added");

    // Advancing 60 seconds expires the preview cache.
    *db.clock.lock().unwrap() += chrono::Duration::seconds(60);
    let refreshed = payvy_server::commands::run(
        &state,
        &alice,
        "person.add",
        json!({ "email": "three@northwind.example", "name": "Three", "roles": ["approver"] }),
        Mode::Preview,
    )
    .await
    .unwrap();
    assert_eq!(
        refreshed["result"]["seat_note"],
        "Adds 1 paid seat when they join"
    );
    assert_eq!(dir.list_members_calls(), before_calls + 2);

    // Outage / rate-limit during preview returns CommandError::Directory / RateLimited.
    *db.clock.lock().unwrap() += chrono::Duration::seconds(61);
    dir.set_outage(true);
    let err_add = payvy_server::commands::run(
        &state,
        &alice,
        "person.add",
        json!({ "email": "outage@northwind.example", "name": "Outage", "roles": ["approver"] }),
        Mode::Preview,
    )
    .await
    .unwrap_err();
    assert!(matches!(err_add, CommandError::Directory(_)));
    let err_roles = payvy_server::commands::run(
        &state,
        &alice,
        "person.set_roles",
        json!({ "actor": "cachevo", "roles": ["approver"] }),
        Mode::Preview,
    )
    .await
    .unwrap_err();
    assert!(matches!(err_roles, CommandError::Directory(_)));
    dir.set_outage(false);

    // Webhook invalidates the member-list cache immediately.
    let t_wh = (state.clock)();
    let _ = send_webhook(
        &app,
        t_wh,
        &json!({
            "id": "evt-cache-inv-1",
            "type": "member.role_changed",
            "organisation_id": dir_org_id,
            "sub": "sub-fresh-17",
            "role": "admin"
        }),
    )
    .await;
    let calls_before_recheck = dir.list_members_calls();
    payvy_server::commands::run(
        &state,
        &alice,
        "person.add",
        json!({ "email": "four@northwind.example", "name": "Four", "roles": ["approver"] }),
        Mode::Preview,
    )
    .await
    .unwrap();
    assert_eq!(dir.list_members_calls(), calls_before_recheck + 1);

    db.drop().await;
}

// ── Test 18: switch_suite_company re-confirms email against directory ───────

#[tokio::test]
async fn switch_suite_company_reconfirms_directory_email_before_applying_grant() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let (state, idp, dir, _sent, _org_a, dir_org_a, alice_a) = setup_linked_company(&db).await;
    let app = payvy_server::router(state.clone());
    let now = (state.clock)();

    // Create a second linked company (org_b) tied to dir_org_b.
    let org_b = db.add_org().await;
    let dir_org_b = Uuid::new_v4();
    dir.add_org(dir_org_b, "Southwind Org", true);
    dir.add_member(
        dir_org_b,
        "sub-owner-b",
        "Bob Owner B",
        "bob-b@southwind.example",
        DirectoryRole::Owner,
        now,
    );
    commit(
        &state,
        &Actor::administrator(org_b, "bootstrap"),
        "person.add",
        json!({
            "email": "bob-b@southwind.example",
            "name": "Bob Owner B",
            "actor": "bobb",
            "roles": ["admin"]
        }),
    )
    .await
    .unwrap();
    let bobb_with_sub = Actor::person(org_b, "bobb").with_suite_sub("sub-owner-b");
    let prev = payvy_server::commands::run(
        &state,
        &bobb_with_sub,
        "suite.link",
        json!({ "directory_organisation_id": dir_org_b }),
        Mode::Preview,
    )
    .await
    .unwrap();
    payvy_server::commands::run(
        &state,
        &bobb_with_sub,
        "suite.link",
        json!({ "directory_organisation_id": dir_org_b }),
        Mode::Commit {
            confirm_token: Some(prev["confirm_token"].as_str().unwrap().to_owned()),
        },
    )
    .await
    .unwrap();
    let bobb = Actor::person(org_b, "bobb");

    // Add Sam to org_a (already a member of dir_org_a) and sign Sam in to org_a.
    dir.add_member(
        dir_org_a,
        "sub-sam-18",
        "Sam Switch",
        "sam@northwind.example",
        DirectoryRole::Member,
        now,
    );
    commit(
        &state,
        &alice_a,
        "person.add",
        json!({
            "email": "sam@northwind.example",
            "name": "Sam Switch",
            "roles": ["ap_clerk"]
        }),
    )
    .await
    .unwrap();
    idp.set_user(NextUser {
        sub: "sub-sam-18".into(),
        email: "sam@northwind.example".into(),
        name: Some("Sam Switch".into()),
        email_verified: Some(true),
        sid: Some("sid-sam-18".into()),
        apps: Some(vec!["payvy".into()]),
    });
    let (status, loc, cookie) = drive_suite_sign_in(&app).await;
    assert_eq!(status, StatusCode::FOUND);
    assert_eq!(loc, "/");
    let session_tok = cookie.unwrap();
    let session_hash = payvy_server::hash_key(&session_tok);
    let current = state
        .store
        .session(&session_hash, now)
        .await
        .unwrap()
        .unwrap();

    // Create a pending grant in org_b for `sam@northwind.example`.
    commit(
        &state,
        &bobb,
        "person.add",
        json!({
            "email": "sam@northwind.example",
            "name": "Sam Switch",
            "roles": ["approver"]
        }),
    )
    .await
    .unwrap();

    // Case 1: In dir_org_b, sub-sam-18 has a DIFFERENT email -> switch MUST NOT apply grant!
    dir.add_member(
        dir_org_b,
        "sub-sam-18",
        "Sam Switch",
        "different@southwind.example",
        DirectoryRole::Member,
        now,
    );
    let refused = payvy_server::suite_auth::switch_suite_company(
        &state,
        &session_hash,
        &current,
        org_b,
        "new-session-tok-1",
    )
    .await
    .unwrap();
    assert_eq!(refused.err(), Some("not_member"));
    let listed_b = commit(&state, &bobb, "person.list", json!({}))
        .await
        .unwrap();
    assert_eq!(listed_b["result"]["people"].as_array().unwrap().len(), 1);
    assert_eq!(
        listed_b["result"]["pending_grants"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    // Case 2: In dir_org_b, sub-sam-18's directory email matches `sam@northwind.example` -> grant applies!
    dir.add_member(
        dir_org_b,
        "sub-sam-18",
        "Sam Switch",
        "sam@northwind.example",
        DirectoryRole::Member,
        now,
    );
    let switched = payvy_server::suite_auth::switch_suite_company(
        &state,
        &session_hash,
        &current,
        org_b,
        "new-session-tok-2",
    )
    .await
    .unwrap();
    let signed_b = switched.expect("switch must apply grant when directory email matches");
    assert_eq!(signed_b.person.org_id, org_b);
    assert_eq!(signed_b.person.email, "sam@northwind.example");

    let listed_b2 = commit(&state, &bobb, "person.list", json!({}))
        .await
        .unwrap();
    assert!(
        listed_b2["result"]["people"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["email"] == "sam@northwind.example")
    );
    assert!(
        listed_b2["result"]["pending_grants"]
            .as_array()
            .unwrap()
            .is_empty()
    );

    db.drop().await;
}

// ── Test 19: Commit paths re-read get_link and refuse if disabled/changed ───

#[tokio::test]
async fn commit_paths_recheck_link_and_refuse_if_disabled_during_preflight() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let (state, _idp, dir, _sent, org, dir_org_id, alice) = setup_linked_company(&db).await;
    let now = (state.clock)();
    dir.add_member(
        dir_org_id,
        "sub-race-member",
        "Race Member",
        "race-member@northwind.example",
        DirectoryRole::Member,
        now,
    );

    // Hook disables the company's suite link right when `invite_member` runs
    // (simulating a concurrent `suite.disable` between preflight and commit).
    let store_clone = state.store.clone();
    let clock_clone = state.clock.clone();
    dir.set_before_http_hook(Some(Arc::new(move |op: &'static str| {
        let store = store_clone.clone();
        let clock = clock_clone.clone();
        Box::pin(async move {
            if op == "invite_member" {
                let mut tx = store.begin(org).await.unwrap();
                payvy_store::suite::set_disabled(
                    &mut tx,
                    org,
                    Some("break-glass during preflight"),
                    "operator",
                    (clock)(),
                )
                .await
                .unwrap();
                tx.commit().await.unwrap();
            }
        })
    })));

    // Case A: AddInvited (non-member) refuses inside locked commit tx and stores no grant.
    let err_invited = commit(
        &state,
        &alice,
        "person.add",
        json!({
            "email": "race-new@northwind.example",
            "name": "Race New",
            "roles": ["approver"]
        }),
    )
    .await
    .unwrap_err();
    assert!(matches!(err_invited, CommandError::Conflict(_)));

    // Re-enable link for Case B.
    {
        let mut tx = state.store.begin(org).await.unwrap();
        payvy_store::suite::set_enabled(&mut tx, org, "alice", (state.clock)())
            .await
            .unwrap();
        tx.commit().await.unwrap();
    }

    // Case B: AddAlreadyMember (existing member) refuses inside locked commit tx and stores no person/seat.
    let err_member = commit(
        &state,
        &alice,
        "person.add",
        json!({
            "email": "race-member@northwind.example",
            "name": "Race Member",
            "roles": ["approver"]
        }),
    )
    .await
    .unwrap_err();
    assert!(matches!(err_member, CommandError::Conflict(_)));

    dir.set_before_http_hook(None);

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
    assert!(dir.seat_calls().is_empty());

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

// ── Test 20: Pre-HTTP seat re-check skips add_seat when role changes in between ─

#[tokio::test]
async fn worker_skips_add_seat_if_person_loses_company_role_before_http_call() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let (state, _idp, dir, _sent, org, dir_org_id, alice) = setup_linked_company(&db).await;
    let now = (state.clock)();

    // Set up person A (`grantperson`) as a pending grant so the worker puts
    // them in `seats_to_add` (executed first after commit), and person B
    // (`demoted`) with a `seat_pending` marker ready for retry in
    // `seats_to_retry` (executed second after commit).
    commit(
        &state,
        &alice,
        "person.add",
        json!({
            "email": "grant-first@northwind.example",
            "name": "Grant First",
            "actor": "grantperson",
            "roles": ["approver"]
        }),
    )
    .await
    .unwrap();

    dir.add_member(
        dir_org_id,
        "sub-demoted-20",
        "Demoted Person",
        "demoted@northwind.example",
        DirectoryRole::Member,
        now,
    );
    dir.set_seat_error(Some(DirectoryError::Unavailable));
    commit(
        &state,
        &alice,
        "person.add",
        json!({
            "email": "demoted@northwind.example",
            "name": "Demoted Person",
            "actor": "demoted",
            "roles": ["approver"]
        }),
    )
    .await
    .unwrap();
    assert_eq!(dir.seat_calls().len(), 1);
    dir.set_seat_error(None);

    // Advance past the 1-hour retry window and make `grantperson` join the directory.
    *db.clock.lock().unwrap() += chrono::Duration::hours(2);
    dir.add_member(
        dir_org_id,
        "sub-grant-first-20",
        "Grant First",
        "grant-first@northwind.example",
        DirectoryRole::Member,
        (state.clock)(),
    );

    // Hook runs when `grantperson`'s `add_seat` fires (after the worker has
    // already committed its transaction and queued `demoted` in `seats_to_retry`,
    // and strictly before `demoted`'s `execute_post_commit_seat` runs): an Admin
    // demotes `demoted` to `vendor_owner`.
    let state_clone = state.clone();
    let alice_clone = alice.clone();
    let triggered = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let triggered_clone = triggered.clone();
    dir.set_before_http_hook(Some(Arc::new(move |op: &'static str| {
        let state = state_clone.clone();
        let alice = alice_clone.clone();
        let triggered = triggered_clone.clone();
        Box::pin(async move {
            if op == "add_seat" && !triggered.swap(true, std::sync::atomic::Ordering::SeqCst) {
                commit(
                    &state,
                    &alice,
                    "person.set_roles",
                    json!({ "actor": "demoted", "roles": ["vendor_owner"] }),
                )
                .await
                .unwrap();
            }
        })
    })));

    let report = directory_worker::tick(&state).await.unwrap();
    dir.set_before_http_hook(None);

    assert!(triggered.load(std::sync::atomic::Ordering::SeqCst));
    assert_eq!(report.grants_applied, 1);
    assert_eq!(
        report.seats_added, 1,
        "only grantperson should receive a seat; demoted must be skipped before HTTP"
    );

    let seat_calls = dir.seat_calls();
    assert_eq!(seat_calls.len(), 2);
    assert_eq!(seat_calls[0].sub, "sub-demoted-20"); // initial failed attempt before demotion
    assert_eq!(seat_calls[1].sub, "sub-grant-first-20");

    let events = list_events(&state, org).await;
    assert!(
        !events
            .iter()
            .any(|e| e["kind"] == "person.seat_added" && e["payload"]["actor"] == "demoted"),
        "demoted person must not get a person.seat_added event"
    );
    assert!(
        events
            .iter()
            .any(|e| e["kind"] == "person.seat_added" && e["payload"]["actor"] == "grantperson")
    );

    db.drop().await;
}

// ── Test 21: Operator break-glass disable serialises against commit paths ───

#[tokio::test]
async fn operator_disable_suite_after_preflight_refuses_add_update_grant_commit() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let (state, _idp, _dir, _sent, org, _dir_org_id, alice) = setup_linked_company(&db).await;

    // Create an initial pending grant for `upd@northwind.example` with role `ap_clerk`.
    commit(
        &state,
        &alice,
        "person.add",
        json!({
            "email": "upd@northwind.example",
            "name": "Update Target",
            "actor": "upd",
            "roles": ["ap_clerk"]
        }),
    )
    .await
    .unwrap();

    // Simulate an operator break-glass `disable_suite` transaction holding
    // `lock_suite` while `person.add` runs preflight (MVCC snapshot still sees
    // `enforced == true`) and enters its commit transaction. Because commit
    // serialises on `lock_suite`, it waits for the disable to commit and then
    // refuses instead of slipping past.
    let mut op_tx = state.store.begin(org).await.unwrap();
    payvy_store::suite::lock_suite(&mut op_tx, org)
        .await
        .unwrap();

    let state_task = state.clone();
    let alice_task = alice.clone();
    let add_handle = tokio::spawn(async move {
        commit(
            &state_task,
            &alice_task,
            "person.add",
            json!({
                "email": "upd@northwind.example",
                "name": "Update Target",
                "roles": ["approver"]
            }),
        )
        .await
    });

    // Give `person.add` time to pass preflight and block on `lock_suite` in its commit tx.
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert!(
        !add_handle.is_finished(),
        "commit tx must block on lock_suite while operator disable_suite holds it"
    );

    payvy_store::suite::set_disabled(
        &mut op_tx,
        org,
        Some("break-glass before commit"),
        "operator",
        (state.clock)(),
    )
    .await
    .unwrap();
    op_tx.commit().await.unwrap();

    let err = add_handle.await.unwrap().unwrap_err();
    assert!(matches!(err, CommandError::Conflict(_)));

    // Grant roles must remain unchanged (`ap_clerk`), and no active person was written.
    let listed = commit(&state, &alice, "person.list", json!({}))
        .await
        .unwrap();
    assert_eq!(listed["result"]["people"].as_array().unwrap().len(), 1);
    let grants = listed["result"]["pending_grants"].as_array().unwrap();
    assert_eq!(grants.len(), 1);
    assert_eq!(grants[0]["roles"], json!(["ap_clerk"]));

    db.drop().await;
}

// ── Test 22: Daily sign-in does not reset seat backoff or 24h notice ────────

#[tokio::test]
async fn daily_sign_in_does_not_reset_seat_backoff_or_24h_notice() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let (state, idp, dir, _sent, org, dir_org_id, alice) = setup_linked_company(&db).await;
    let app = payvy_server::router(state.clone());
    let now = (state.clock)();

    dir.add_member(
        dir_org_id,
        "sub-diana-22",
        "Diana Daily",
        "diana@northwind.example",
        DirectoryRole::Member,
        now,
    );
    dir.set_seat_error(Some(DirectoryError::Unavailable));
    let added = commit(
        &state,
        &alice,
        "person.add",
        json!({
            "email": "diana@northwind.example",
            "name": "Diana Daily",
            "actor": "diana",
            "roles": ["approver"]
        }),
    )
    .await
    .unwrap();
    let person_id = Uuid::parse_str(added["result"]["person"]["id"].as_str().unwrap()).unwrap();
    assert_eq!(dir.seat_calls().len(), 1);

    // Record the initial `first_failed_at`.
    let first_failed_before = {
        let mut tx = state.store.begin(org).await.unwrap();
        let notice = payvy_store::suite::get_directory_notice(
            &mut tx,
            org,
            "seat_pending",
            &person_id.to_string(),
        )
        .await
        .unwrap()
        .unwrap();
        tx.rollback().await.unwrap();
        notice.details["first_failed_at"]
            .as_str()
            .unwrap()
            .to_owned()
    };

    // After 12 hours, Diana signs in via shared sign-in. Sign-in must NOT call
    // `add_seat` or reset `first_failed_at`.
    *db.clock.lock().unwrap() += chrono::Duration::hours(12);
    idp.set_user(NextUser {
        sub: "sub-diana-22".into(),
        email: "diana@northwind.example".into(),
        name: Some("Diana Daily".into()),
        email_verified: Some(true),
        sid: Some("sid-diana-1".into()),
        apps: Some(vec!["payvy".into()]),
    });
    let (status, loc, cookie) = drive_suite_sign_in(&app).await;
    assert_eq!(status, StatusCode::FOUND);
    assert_eq!(loc, "/");
    assert!(cookie.is_some());
    assert_eq!(
        dir.seat_calls().len(),
        1,
        "sign-in must not wait on or re-attempt an already-failing seat"
    );

    let first_failed_after_signin = {
        let mut tx = state.store.begin(org).await.unwrap();
        let notice = payvy_store::suite::get_directory_notice(
            &mut tx,
            org,
            "seat_pending",
            &person_id.to_string(),
        )
        .await
        .unwrap()
        .unwrap();
        tx.rollback().await.unwrap();
        notice.details["first_failed_at"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    assert_eq!(first_failed_after_signin, first_failed_before);

    // Advance another 13 hours (25 hours total since initial failure): Waiting on
    // you MUST surface the `seat_pending` notice.
    *db.clock.lock().unwrap() += chrono::Duration::hours(13);
    let inbox = commit(&state, &alice, "inbox.get", json!({}))
        .await
        .unwrap();
    let notices = inbox["result"]["directory_notices"].as_array().unwrap();
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0]["kind"], "seat_pending");
    assert_eq!(
        notices[0]["message"],
        "Couldn't add a paid seat for Diana Daily yet — retrying"
    );

    db.drop().await;
}

// ── Test 23: member.joined narrow binding, verified email, and events ───────

#[tokio::test]
async fn member_joined_binding_requires_verified_email_and_seat_pending_and_emits_events() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let (state, _idp, dir, _sent, org, dir_org_id, alice) = setup_linked_company(&db).await;
    let app = payvy_server::router(state.clone());
    let now = (state.clock)();
    let suite_issuer = state.suite.as_ref().unwrap().issuer.clone();

    // Person A: unbound with `seat_pending` (from `person.set_roles` promotion)
    // AND currently suspended in `directory_suspensions`.
    let added_a = commit(
        &state,
        &alice,
        "person.add",
        json!({
            "email": "pending-join@northwind.example",
            "name": "Pending Join",
            "actor": "pendingjoin",
            "roles": ["vendor_owner"]
        }),
    )
    .await
    .unwrap();
    let person_a_id = Uuid::parse_str(added_a["result"]["person"]["id"].as_str().unwrap()).unwrap();
    commit(
        &state,
        &alice,
        "person.set_roles",
        json!({ "actor": "pendingjoin", "roles": ["approver"] }),
    )
    .await
    .unwrap();
    {
        let mut tx = state.store.begin(org).await.unwrap();
        payvy_store::suite::record_directory_suspension(
            &mut tx,
            org,
            person_a_id,
            "directory_reconciled",
            now,
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
    }

    // Person B: unbound WITHOUT `seat_pending` (e.g. a vendor_owner-only person
    // or legacy unbound person without a pending seat).
    let added_b = commit(
        &state,
        &alice,
        "person.add",
        json!({
            "email": "no-pending@northwind.example",
            "name": "No Pending",
            "actor": "nopending",
            "roles": ["vendor_owner"]
        }),
    )
    .await
    .unwrap();
    let person_b_id = Uuid::parse_str(added_b["result"]["person"]["id"].as_str().unwrap()).unwrap();

    dir.add_member(
        dir_org_id,
        "sub-pending-a",
        "Pending Join",
        "pending-join@northwind.example",
        DirectoryRole::Member,
        now,
    );
    dir.add_member(
        dir_org_id,
        "sub-no-pending-b",
        "No Pending",
        "no-pending@northwind.example",
        DirectoryRole::Member,
        now,
    );

    // Case 1: `member.joined` with MISSING `email_verified` must NOT bind Person A.
    assert_eq!(
        send_webhook(
            &app,
            now,
            &json!({
                "id": "evt-unverified-a",
                "type": "member.joined",
                "organisation_id": dir_org_id,
                "sub": "sub-pending-a",
                "role": "member"
            })
        )
        .await,
        StatusCode::OK
    );
    {
        let mut tx = state.store.begin(org).await.unwrap();
        let sub_a =
            payvy_store::suite::subject_for_person(&mut tx, org, &suite_issuer, person_a_id)
                .await
                .unwrap();
        tx.rollback().await.unwrap();
        assert!(
            sub_a.is_none(),
            "missing email_verified must be treated as unverified and not bind"
        );
    }
    assert!(dir.seat_calls().is_empty());

    // Case 2: `member.joined` with `email_verified: true` must NOT bind Person B
    // because Person B has no `seat_pending` marker.
    assert_eq!(
        send_webhook(
            &app,
            now,
            &json!({
                "id": "evt-no-pending-b",
                "type": "member.joined",
                "organisation_id": dir_org_id,
                "sub": "sub-no-pending-b",
                "email_verified": true,
                "role": "member"
            })
        )
        .await,
        StatusCode::OK
    );
    {
        let mut tx = state.store.begin(org).await.unwrap();
        let sub_b =
            payvy_store::suite::subject_for_person(&mut tx, org, &suite_issuer, person_b_id)
                .await
                .unwrap();
        tx.rollback().await.unwrap();
        assert!(
            sub_b.is_none(),
            "member.joined must not bind an unbound person without a seat_pending marker"
        );
    }
    assert!(dir.seat_calls().is_empty());

    // Case 3: `member.joined` with `email_verified: true` binds Person A,
    // clears their suspension, adds their seat, and emits BOTH
    // `person.directory_bound` and `person.directory_restored`.
    assert_eq!(
        send_webhook(
            &app,
            now,
            &json!({
                "id": "evt-verified-a",
                "type": "member.joined",
                "organisation_id": dir_org_id,
                "sub": "sub-pending-a",
                "email_verified": true,
                "role": "member"
            })
        )
        .await,
        StatusCode::OK
    );
    {
        let mut tx = state.store.begin(org).await.unwrap();
        let sub_a =
            payvy_store::suite::subject_for_person(&mut tx, org, &suite_issuer, person_a_id)
                .await
                .unwrap();
        let suspended = payvy_store::suite::list_suspended_people(&mut tx, org)
            .await
            .unwrap();
        tx.rollback().await.unwrap();
        assert_eq!(sub_a.as_deref(), Some("sub-pending-a"));
        assert!(suspended.is_empty());
    }
    assert_eq!(dir.seat_calls().len(), 1);
    assert_eq!(dir.seat_calls()[0].sub, "sub-pending-a");

    let events = list_events(&state, org).await;
    assert!(
        events.iter().any(|e| {
            e["kind"] == "person.directory_bound"
                && e["payload"]["actor"] == "pendingjoin"
                && e["payload"]["via"] == "directory_webhook"
        }),
        "expected person.directory_bound event from member.joined"
    );
    assert!(
        events
            .iter()
            .any(|e| e["kind"] == "person.directory_restored"
                && e["payload"]["actor"] == "pendingjoin"),
        "expected person.directory_restored event when member.joined cleared suspension"
    );

    db.drop().await;
}

// ── Test 24: Break-glass suite.disable stops worker & member.joined ─────────

#[tokio::test]
async fn disabled_link_skipped_by_reconciliation_and_member_joined() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let (state, _idp, dir, _sent, org, dir_org_id, alice) = setup_linked_company(&db).await;
    let app = payvy_server::router(state.clone());
    let now = (state.clock)();
    let suite_issuer = state.suite.as_ref().unwrap().issuer.clone();

    // Create a pending grant and an unbound `seat_pending` person before disable.
    commit(
        &state,
        &alice,
        "person.add",
        json!({
            "email": "disabled-grant@northwind.example",
            "name": "Disabled Grant",
            "actor": "disabledgrant",
            "roles": ["approver"]
        }),
    )
    .await
    .unwrap();
    let added_vo = commit(
        &state,
        &alice,
        "person.add",
        json!({
            "email": "disabled-pending@northwind.example",
            "name": "Disabled Pending",
            "actor": "disabledpending",
            "roles": ["vendor_owner"]
        }),
    )
    .await
    .unwrap();
    let pending_id = Uuid::parse_str(added_vo["result"]["person"]["id"].as_str().unwrap()).unwrap();
    commit(
        &state,
        &alice,
        "person.set_roles",
        json!({ "actor": "disabledpending", "roles": ["approver"] }),
    )
    .await
    .unwrap();

    // Operator break-glass disables enforcement on the company link.
    {
        let mut tx = state.store.begin(org).await.unwrap();
        payvy_store::suite::lock_suite(&mut tx, org).await.unwrap();
        payvy_store::suite::set_disabled(&mut tx, org, Some("break-glass outage"), "operator", now)
            .await
            .unwrap();
        tx.commit().await.unwrap();
    }

    // Both people appear in the directory.
    dir.add_member(
        dir_org_id,
        "sub-dis-grant",
        "Disabled Grant",
        "disabled-grant@northwind.example",
        DirectoryRole::Member,
        now,
    );
    dir.add_member(
        dir_org_id,
        "sub-dis-pending",
        "Disabled Pending",
        "disabled-pending@northwind.example",
        DirectoryRole::Member,
        now,
    );

    // `member.joined` webhooks must skip both (no grant apply, no bind, no seat).
    for (id, sub) in [
        ("evt-dis-1", "sub-dis-grant"),
        ("evt-dis-2", "sub-dis-pending"),
    ] {
        assert_eq!(
            send_webhook(
                &app,
                now,
                &json!({
                    "id": id,
                    "type": "member.joined",
                    "organisation_id": dir_org_id,
                    "sub": sub,
                    "email_verified": true,
                    "role": "member"
                })
            )
            .await,
            StatusCode::OK
        );
    }

    // Hourly reconciliation must skip the disabled company completely.
    *db.clock.lock().unwrap() += chrono::Duration::hours(2);
    let rep = directory_worker::tick(&state).await.unwrap();
    assert_eq!(rep.companies_checked, 0);
    assert_eq!(rep.grants_applied, 0);
    assert_eq!(rep.seats_added, 0);
    assert!(dir.seat_calls().is_empty());

    let mut tx = state.store.begin(org).await.unwrap();
    let sub = payvy_store::suite::subject_for_person(&mut tx, org, &suite_issuer, pending_id)
        .await
        .unwrap();
    let open_grants = payvy_store::suite::list_open_role_grants(&mut tx, org)
        .await
        .unwrap();
    tx.rollback().await.unwrap();
    assert!(sub.is_none());
    assert_eq!(open_grants.len(), 1);

    db.drop().await;
}

// ── Test 25: person.remove clears seat_pending and seat_refused in same tx ──

#[tokio::test]
async fn person_remove_clears_seat_pending_and_seat_refused_in_same_tx() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let (state, _idp, dir, _sent, org, dir_org_id, alice) = setup_linked_company(&db).await;
    let now = (state.clock)();

    dir.add_member(
        dir_org_id,
        "sub-rem-pending",
        "Remove Pending",
        "rem-pending@northwind.example",
        DirectoryRole::Member,
        now,
    );
    dir.add_member(
        dir_org_id,
        "sub-rem-refused",
        "Remove Refused",
        "rem-refused@northwind.example",
        DirectoryRole::Member,
        now,
    );

    dir.set_seat_error(Some(DirectoryError::Unavailable));
    let p1 = commit(
        &state,
        &alice,
        "person.add",
        json!({
            "email": "rem-pending@northwind.example",
            "name": "Remove Pending",
            "actor": "rempending",
            "roles": ["approver"]
        }),
    )
    .await
    .unwrap();
    let p1_id = Uuid::parse_str(p1["result"]["person"]["id"].as_str().unwrap()).unwrap();

    dir.set_seat_error(Some(DirectoryError::SeatRefused(
        SeatRefusal::SeatLimitReached,
    )));
    let p2 = commit(
        &state,
        &alice,
        "person.add",
        json!({
            "email": "rem-refused@northwind.example",
            "name": "Remove Refused",
            "actor": "remrefused",
            "roles": ["approver"]
        }),
    )
    .await
    .unwrap();
    let p2_id = Uuid::parse_str(p2["result"]["person"]["id"].as_str().unwrap()).unwrap();
    dir.set_seat_error(None);

    // Confirm both notices exist before removal.
    {
        let mut tx = state.store.begin(org).await.unwrap();
        assert!(
            payvy_store::suite::get_directory_notice(
                &mut tx,
                org,
                "seat_pending",
                &p1_id.to_string()
            )
            .await
            .unwrap()
            .is_some()
        );
        assert!(
            payvy_store::suite::get_directory_notice(
                &mut tx,
                org,
                "seat_refused",
                &p2_id.to_string()
            )
            .await
            .unwrap()
            .is_some()
        );
        tx.rollback().await.unwrap();
    }

    commit(
        &state,
        &alice,
        "person.remove",
        json!({ "actor": "rempending" }),
    )
    .await
    .unwrap();
    commit(
        &state,
        &alice,
        "person.remove",
        json!({ "actor": "remrefused" }),
    )
    .await
    .unwrap();

    // Confirm both notices are immediately cleared after removal.
    {
        let mut tx = state.store.begin(org).await.unwrap();
        assert!(
            payvy_store::suite::get_directory_notice(
                &mut tx,
                org,
                "seat_pending",
                &p1_id.to_string()
            )
            .await
            .unwrap()
            .is_none()
        );
        assert!(
            payvy_store::suite::get_directory_notice(
                &mut tx,
                org,
                "seat_refused",
                &p2_id.to_string()
            )
            .await
            .unwrap()
            .is_none()
        );
        tx.rollback().await.unwrap();
    }

    db.drop().await;
}
