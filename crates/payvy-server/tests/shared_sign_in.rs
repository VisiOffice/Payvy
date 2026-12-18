//! Shared OIDC sign-in and organisation directory integration tests against a
//! real Postgres database and local in-process fakes (OIDC provider +
//! organisation directory). Never calls a real identity provider or directory.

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
use chrono::{DateTime, Duration, Utc};
use http_body_util::BodyExt;
use payvy_domain::directory::{DirectoryError, DirectoryRole};
use payvy_server::auth::{Auth, CLIENT_HEADER};
use payvy_server::commands::{CommandError, Mode};
use payvy_server::directory::{
    FakeOrganisationDirectory, HttpOrganisationDirectory, OrganisationDirectory,
};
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
use common::{TestDb, commit, confirm};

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
                apps: Some(vec!["mail".into(), "payvy".into()]),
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

    fn sign_logout_token(&self, jti: &str, sub: Option<&str>, sid: Option<&str>) -> String {
        let now = self.state.clock.lock().unwrap().timestamp();
        let header = json!({ "alg": "ES256", "kid": "suite-k1", "typ": "logout+jwt" });
        let mut payload = json!({
            "iss": self.issuer,
            "aud": CLIENT_ID,
            "iat": now,
            "exp": now + 120,
            "jti": jti,
            "events": {
                "http://schemas.openid.net/event/backchannel-logout": {}
            }
        });
        if let Some(s) = sub {
            payload["sub"] = json!(s);
        }
        if let Some(s) = sid {
            payload["sid"] = json!(s);
        }
        sign_es256(&self.state.kp, &header, &payload)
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
    assert_eq!(
        q.get("code_challenge_method").map(String::as_str),
        Some("S256")
    );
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
    // Shared sign-in must use HTTP Basic (`client_secret_basic`).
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
    let issued = match s.codes.lock().unwrap().remove(code) {
        Some(c) => c,
        None => return (StatusCode::BAD_REQUEST, "unknown code").into_response(),
    };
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
    let mailer = Mailer::Memory(sent.clone());
    (mailer, sent)
}

fn with_suite_stack(
    state: AppState,
    idp: &FakeSuiteIdp,
    dir: Arc<FakeOrganisationDirectory>,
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

async fn read_json(res: Response) -> Value {
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    serde_json::from_slice(&bytes).unwrap()
}

async fn drive_suite_browser_flow(
    app: &Router,
    start_path: &str,
    existing_session_cookie: Option<&str>,
) -> (StatusCode, String, Option<String>) {
    let mut start_req = Request::builder().uri(start_path);
    if let Some(sc) = existing_session_cookie {
        start_req = start_req.header(header::COOKIE, format!("payvy_session={sc}"));
    }
    let start_res = app
        .clone()
        .oneshot(start_req.body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(start_res.status(), StatusCode::FOUND);
    let bind_cookie =
        extract_cookie(&start_res, "payvy_suite_bind").expect("bind cookie must be set");
    let auth_url = start_res
        .headers()
        .get(header::LOCATION)
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();

    // Hit fake IdP /authorize (no redirects followed).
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

    let cookie_hdr = match existing_session_cookie {
        Some(sc) => format!("payvy_suite_bind={bind_cookie}; payvy_session={sc}"),
        None => format!("payvy_suite_bind={bind_cookie}"),
    };
    let cb_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(cb_path)
                .header(header::COOKIE, cookie_hdr)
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

async fn add_person(
    state: &AppState,
    org: Uuid,
    email: &str,
    name: &str,
    actor: &str,
    roles: &[&str],
) {
    commit(
        state,
        &Actor::administrator(org, "admin"),
        "person.add",
        json!({ "email": email, "name": name, "actor": actor, "roles": roles }),
    )
    .await
    .unwrap();
}

async fn link_existing_company(
    state: &AppState,
    org: Uuid,
    admin_actor: &str,
    owner_sub: &str,
    dir_org_id: Uuid,
) {
    let who = Actor::person(org, admin_actor).with_suite_sub(owner_sub);
    confirm(
        state,
        &who,
        "suite.link",
        json!({ "directory_organisation_id": dir_org_id }),
    )
    .await
    .unwrap();
}

async fn create_person_key_and_mcp_connection(
    state: &AppState,
    org: Uuid,
    actor: &str,
) -> (String, String) {
    let (raw_key, key_hash) = payvy_server::new_api_key().unwrap();
    state
        .store
        .insert_api_key(org, actor, payvy_store::ActorKind::Person, &key_hash)
        .await
        .unwrap();

    // Create an approved OAuth agent connection + live access token approved by `actor`.
    let now = (state.clock)();
    let client_id = Uuid::new_v4();
    let conn_id = Uuid::new_v4();
    let raw_tok = format!("mcp_tok_{}", Uuid::new_v4().simple());
    let tok_hash = payvy_server::hash_key(&raw_tok);
    let mut tx = state.store.begin(org).await.unwrap();
    sqlx::query(
        "INSERT INTO oauth_clients (id, client_name, redirect_uris, created_at)
         VALUES ($1, 'Test Agent', ARRAY['https://agent.example/cb'], $2)",
    )
    .bind(client_id)
    .bind(now)
    .execute(&mut *tx)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO agent_connections (
            id, org_id, client_id, client_name, redirect_host, actor, scopes,
            approved_by, approved_at, expires_at
         ) VALUES ($1, $2, $3, 'Test Agent', 'agent.example', 'agent-conn', ARRAY['read'], $4, $5, $6)",
    )
    .bind(conn_id)
    .bind(org)
    .bind(client_id)
    .bind(actor)
    .bind(now)
    .bind(now + Duration::days(30))
    .execute(&mut *tx)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO oauth_tokens (
            token_hash, kind, connection_id, org_id, scopes, created_at, expires_at
         ) VALUES ($1, 'access', $2, $3, ARRAY['read'], $4, $5)",
    )
    .bind(&tok_hash)
    .bind(conn_id)
    .bind(org)
    .bind(now)
    .bind(now + Duration::hours(1))
    .execute(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();
    (raw_key, raw_tok)
}

async fn send_webhook(app: &Router, secret: &[u8], ts: i64, payload: &Value) -> Response {
    let body = serde_json::to_vec(payload).unwrap();
    let sig = directory_webhook::sign(secret, ts, &body);
    app.clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/webhooks/directory")
                .header("content-type", "application/json")
                .header("x-webhook-timestamp", ts.to_string())
                .header("x-webhook-signature", sig)
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap()
}

// ── Tests ───────────────────────────────────────────────────────────────────

#[tokio::test]
async fn shared_sign_in_happy_path_app_not_enabled_unverified_and_sign_out_upstream() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let idp = FakeSuiteIdp::start(db.clock.clone()).await;
    let dir = Arc::new(FakeOrganisationDirectory::new());
    let (state, _) = with_suite_stack(db.state.clone(), &idp, dir.clone());
    let app = payvy_server::router(state.clone());

    let org = payvy_store::DEFAULT_ORG;
    let dir_org_id = Uuid::new_v4();
    let now = *db.clock.lock().unwrap();
    dir.add_org(dir_org_id, "Northwind", true);
    dir.add_member(
        dir_org_id,
        "sub-alice-1",
        "Alice North",
        "alice@northwind.example",
        DirectoryRole::Owner,
        now,
    );
    add_person(
        &state,
        org,
        "alice@northwind.example",
        "Alice North",
        "alice",
        &["admin"],
    )
    .await;
    link_existing_company(&state, org, "alice", "sub-alice-1", dir_org_id).await;

    // 1. Happy path: verified email + app enabled -> signed in with suite session.
    idp.set_user(NextUser {
        sub: "sub-alice-1".into(),
        email: "alice@northwind.example".into(),
        name: Some("Alice North".into()),
        email_verified: Some(true),
        sid: Some("sid-happy".into()),
        apps: Some(vec!["mail".into(), "payvy".into()]),
    });
    let (status, loc, session) = drive_suite_browser_flow(&app, "/auth/suite/start", None).await;
    assert_eq!(status, StatusCode::FOUND);
    assert_eq!(loc, "/");
    let session_tok = session.expect("happy path sets payvy_session cookie");

    // Verify /auth/session recognizes the suite session.
    let me_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/auth/session")
                .header(header::COOKIE, format!("payvy_session={session_tok}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(me_res.status(), StatusCode::OK);
    let me_json = read_json(me_res).await;
    assert_eq!(me_json["person"]["actor"], "alice");
    assert_eq!(me_json["session"]["auth_method"], "suite");
    assert_eq!(me_json["suite"]["linked"], true);

    // Sign-out ends local session and returns upstream sign-out URL.
    let out_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri("/auth/session")
                .header(header::COOKIE, format!("payvy_session={session_tok}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(out_res.status(), StatusCode::OK);
    let out_json = read_json(out_res).await;
    let sign_out_url = out_json["sign_out_url"].as_str().unwrap();
    assert!(sign_out_url.starts_with(&format!("{}/oidc/signout?", idp.issuer)));
    assert!(sign_out_url.contains(&format!("client_id={CLIENT_ID}")));

    // Session is now dead.
    let after = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/auth/session")
                .header(header::COOKIE, format!("payvy_session={session_tok}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(after.status(), StatusCode::UNAUTHORIZED);

    // 2. App not enabled in ID token -> plain app_not_enabled redirect and NO session.
    idp.set_user(NextUser {
        sub: "sub-alice-1".into(),
        email: "alice@northwind.example".into(),
        name: Some("Alice North".into()),
        email_verified: Some(true),
        sid: Some("sid-noapp".into()),
        apps: Some(vec!["mail".into(), "drive".into()]),
    });
    let (status, loc, session) = drive_suite_browser_flow(&app, "/auth/suite/start", None).await;
    assert_eq!(status, StatusCode::FOUND);
    assert_eq!(loc, "/sign-in?suite_error=app_not_enabled");
    assert!(session.is_none(), "no session when app is not enabled");

    // 3. Unverified email (email_verified: false AND absent) -> refused, NO session.
    for ev in [Some(false), None] {
        idp.set_user(NextUser {
            sub: "sub-alice-1".into(),
            email: "alice@northwind.example".into(),
            name: Some("Alice North".into()),
            email_verified: ev,
            sid: Some("sid-unverified".into()),
            apps: Some(vec!["payvy".into()]),
        });
        let (status, loc, session) =
            drive_suite_browser_flow(&app, "/auth/suite/start", None).await;
        assert_eq!(status, StatusCode::FOUND);
        assert_eq!(loc, "/sign-in?suite_error=provider");
        assert!(session.is_none(), "no session for unverified email");
    }

    db.drop().await;
}

#[tokio::test]
async fn same_person_two_companies_bind_separately_and_changed_sub_needs_admin_reset() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let idp = FakeSuiteIdp::start(db.clock.clone()).await;
    let dir = Arc::new(FakeOrganisationDirectory::new());
    let (state, _) = with_suite_stack(db.state.clone(), &idp, dir.clone());
    let app = payvy_server::router(state.clone());

    let org_a = payvy_store::DEFAULT_ORG;
    let org_b = db.add_org().await;
    let dir_org_a = Uuid::new_v4();
    let dir_org_b = Uuid::new_v4();
    let now = *db.clock.lock().unwrap();

    for (d_id, d_name) in [(dir_org_a, "Northwind"), (dir_org_b, "Contoso")] {
        dir.add_org(d_id, d_name, true);
        dir.add_member(
            d_id,
            "sub-owner",
            "Olivia Owner",
            "olivia@northwind.example",
            DirectoryRole::Owner,
            now,
        );
        dir.add_member(
            d_id,
            "sub-bob-1",
            "Bob Clerk",
            "bob@northwind.example",
            DirectoryRole::Member,
            now,
        );
    }

    add_person(
        &state,
        org_a,
        "olivia@northwind.example",
        "Olivia",
        "olivia",
        &["admin"],
    )
    .await;
    add_person(
        &state,
        org_a,
        "bob@northwind.example",
        "Bob",
        "bob",
        &["ap_clerk"],
    )
    .await;
    add_person(
        &state,
        org_b,
        "olivia@northwind.example",
        "Olivia",
        "olivia",
        &["admin"],
    )
    .await;
    add_person(
        &state,
        org_b,
        "bob@northwind.example",
        "Bob",
        "bob",
        &["approver"],
    )
    .await;

    link_existing_company(&state, org_a, "olivia", "sub-owner", dir_org_a).await;
    link_existing_company(&state, org_b, "olivia", "sub-owner", dir_org_b).await;

    // Bob belongs to TWO companies -> callback returns choice ticket.
    idp.set_user(NextUser {
        sub: "sub-bob-1".into(),
        email: "bob@northwind.example".into(),
        name: Some("Bob Clerk".into()),
        email_verified: Some(true),
        sid: Some("sid-bob-1".into()),
        apps: Some(vec!["payvy".into()]),
    });
    let (_, loc, session) = drive_suite_browser_flow(&app, "/auth/suite/start", None).await;
    assert!(session.is_none());
    let ticket = loc
        .split("#suite_ticket=")
        .nth(1)
        .expect("multi-company choice ticket")
        .to_owned();

    // Choose Company A -> binds Bob in Company A ONLY, NOT in Company B yet!
    let choose_a = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/auth/suite/choose")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({ "ticket": ticket, "org_id": org_a })).unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(choose_a.status(), StatusCode::OK);
    let sess_a = extract_cookie(&choose_a, "payvy_session").unwrap();

    // Check bindings: Bob is bound in A, unbound in B!
    let suite_a = commit(
        &state,
        &Actor::person(org_a, "olivia"),
        "suite.get",
        json!({}),
    )
    .await
    .unwrap();
    let suite_b = commit(
        &state,
        &Actor::person(org_b, "olivia"),
        "suite.get",
        json!({}),
    )
    .await
    .unwrap();
    assert!(
        suite_a["result"]["bound_people"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["actor"] == "bob")
    );
    assert!(
        !suite_b["result"]["bound_people"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["actor"] == "bob")
    );

    // Switch to Company B -> now binds Bob separately in Company B!
    let sw_b = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/auth/session/switch")
                .header("content-type", "application/json")
                .header(CLIENT_HEADER, "web")
                .header(header::COOKIE, format!("payvy_session={sess_a}"))
                .body(Body::from(
                    serde_json::to_vec(&json!({ "org_id": org_b })).unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(sw_b.status(), StatusCode::OK);
    let suite_b_after = commit(
        &state,
        &Actor::person(org_b, "olivia"),
        "suite.get",
        json!({}),
    )
    .await
    .unwrap();
    assert!(
        suite_b_after["result"]["bound_people"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["actor"] == "bob")
    );

    // Now Bob's upstream account is recreated with a NEW `sub` ("sub-bob-2") in Company A ONLY.
    dir.remove_member(dir_org_a, "sub-bob-1");
    dir.add_member(
        dir_org_a,
        "sub-bob-2",
        "Bob Clerk",
        "bob@northwind.example",
        DirectoryRole::Member,
        now,
    );
    // Remove Bob from dir_org_b for this test so only A is considered.
    dir.remove_member(dir_org_b, "sub-bob-2");
    idp.set_user(NextUser {
        sub: "sub-bob-2".into(),
        email: "bob@northwind.example".into(),
        name: Some("Bob Clerk".into()),
        email_verified: Some(true),
        sid: Some("sid-bob-2".into()),
        apps: Some(vec!["payvy".into()]),
    });
    let (_, loc, sess) = drive_suite_browser_flow(&app, "/auth/suite/start", None).await;
    assert_eq!(loc, "/sign-in?suite_error=account");
    assert!(sess.is_none(), "changed sub must be refused before reset");

    // Admin resets Bob's binding in Company A (Company B's binding stays intact!).
    commit(
        &state,
        &Actor::person(org_a, "olivia"),
        "suite.reset_person",
        json!({ "actor": "bob" }),
    )
    .await
    .unwrap();

    // Now Bob signs in with `sub-bob-2` into Company A and succeeds!
    let (_, loc, sess) = drive_suite_browser_flow(&app, "/auth/suite/start", None).await;
    assert_eq!(loc, "/");
    assert!(sess.is_some(), "changed sub accepted after Admin reset");

    // Company B STILL holds `sub-bob-1` (separate per-company binding!).
    let mut tx_b = state.store.begin(org_b).await.unwrap();
    let b_bound =
        payvy_store::suite::active_person_by_subject(&mut tx_b, org_b, &idp.issuer, "sub-bob-1")
            .await
            .unwrap();
    tx_b.rollback().await.unwrap();
    assert_eq!(b_bound.unwrap().actor, "bob");

    db.drop().await;
}

#[tokio::test]
async fn ambiguous_email_in_one_company_refused_and_linking_rules_enforced() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let idp = FakeSuiteIdp::start(db.clock.clone()).await;
    let dir = Arc::new(FakeOrganisationDirectory::new());
    let (state, _) = with_suite_stack(db.state.clone(), &idp, dir.clone());
    let app = payvy_server::router(state.clone());

    let org = payvy_store::DEFAULT_ORG;
    let dir_org_id = Uuid::new_v4();
    let now = *db.clock.lock().unwrap();
    dir.add_org(dir_org_id, "Northwind", true);
    dir.add_member(
        dir_org_id,
        "sub-owner-clerk",
        "Charlie Clerk",
        "charlie@northwind.example",
        DirectoryRole::Owner,
        now,
    );
    dir.add_member(
        dir_org_id,
        "sub-admin-member",
        "Dana Admin",
        "dana@northwind.example",
        DirectoryRole::Member,
        now,
    );
    dir.add_member(
        dir_org_id,
        "sub-real-owner",
        "Alice Admin",
        "alice@northwind.example",
        DirectoryRole::Owner,
        now,
    );

    add_person(
        &state,
        org,
        "charlie@northwind.example",
        "Charlie",
        "charlie",
        &["ap_clerk"],
    )
    .await;
    add_person(
        &state,
        org,
        "dana@northwind.example",
        "Dana",
        "dana",
        &["admin"],
    )
    .await;
    add_person(
        &state,
        org,
        "alice@northwind.example",
        "Alice",
        "alice",
        &["admin"],
    )
    .await;

    // 1. Non-Admin owner refused when linking an existing company.
    let err = confirm(
        &state,
        &Actor::person(org, "charlie").with_suite_sub("sub-owner-clerk"),
        "suite.link",
        json!({ "directory_organisation_id": dir_org_id }),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, CommandError::Forbidden(_)));

    // 2. Payvy Admin who does NOT own the organisation (only Member) refused.
    let err = confirm(
        &state,
        &Actor::person(org, "dana").with_suite_sub("sub-admin-member"),
        "suite.link",
        json!({ "directory_organisation_id": dir_org_id }),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, CommandError::Forbidden(_)));

    // 3. Linking refused while per-company SSO is active.
    let sso_conn_id = Uuid::new_v4();
    let sealed = state
        .bank
        .as_ref()
        .unwrap()
        .sealer
        .seal(
            org,
            &payvy_server::sso_auth::secret_purpose(sso_conn_id),
            "sec",
        )
        .unwrap();
    {
        let mut tx = state.store.begin(org).await.unwrap();
        payvy_store::sso::insert_connection(
            &mut tx,
            sso_conn_id,
            org,
            "https://legacy-idp.example",
            "legacy-client",
            &sealed,
            "alice",
            now,
        )
        .await
        .unwrap();
        payvy_store::sso::set_status(&mut tx, sso_conn_id, "active", false, "alice", now)
            .await
            .unwrap();
        tx.commit().await.unwrap();
    }
    let err = confirm(
        &state,
        &Actor::person(org, "alice").with_suite_sub("sub-real-owner"),
        "suite.link",
        json!({ "directory_organisation_id": dir_org_id }),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, CommandError::Conflict(_)));

    // Disable per-company SSO -> now linking succeeds!
    confirm(
        &state,
        &Actor::person(org, "alice"),
        "sso.disable",
        json!({}),
    )
    .await
    .unwrap();
    let linked = confirm(
        &state,
        &Actor::person(org, "alice").with_suite_sub("sub-real-owner"),
        "suite.link",
        json!({ "directory_organisation_id": dir_org_id }),
    )
    .await
    .unwrap();
    assert!(
        linked["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e == "company.suite_linked")
    );

    // 4. Linking granted NO roles (Charlie is still only ap_clerk, Dana still admin, no new people).
    let people_after = commit(
        &state,
        &Actor::person(org, "alice"),
        "person.list",
        json!({}),
    )
    .await
    .unwrap();
    let list = people_after["result"]["people"].as_array().unwrap();
    assert_eq!(list.len(), 3);
    let charlie = list.iter().find(|p| p["actor"] == "charlie").unwrap();
    assert_eq!(charlie["roles"], json!(["ap_clerk"]));

    // 5. New company creation from a directory organisation: owner becomes first Admin!
    let new_dir_org = Uuid::new_v4();
    dir.add_org(new_dir_org, "Fabrikam", true);
    dir.add_member(
        new_dir_org,
        "sub-owner-clerk",
        "Charlie Clerk",
        "charlie@northwind.example",
        DirectoryRole::Owner,
        now,
    );
    let created = confirm(
        &state,
        &Actor::person(org, "charlie").with_suite_sub("sub-owner-clerk"),
        "suite.create_company",
        json!({ "directory_organisation_id": new_dir_org }),
    )
    .await
    .unwrap();
    assert_eq!(created["result"]["organization"]["name"], "Fabrikam");
    assert_eq!(created["result"]["admin"]["roles"], json!(["admin"]));
    assert!(
        created["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e == "company.suite_linked")
    );

    // 6. Ambiguous email in one company refused:
    // Drop the unique email index on this test DB to simulate legacy/ambiguous rows
    // and prove shared sign-in explicitly refuses when >1 active person shares an email.
    let mut admin = PgConnection::connect(&db.app_url).await.unwrap();
    sqlx::query("DROP INDEX IF EXISTS people_email")
        .execute(&mut admin)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO people (id, org_id, actor, email, name, created_at, created_by)
         VALUES ($1, $2, 'dup1', 'dup@northwind.example', 'Dup One', $3, 'admin'),
                ($4, $2, 'dup2', 'dup@northwind.example', 'Dup Two', $3, 'admin')",
    )
    .bind(Uuid::new_v4())
    .bind(org)
    .bind(now)
    .bind(Uuid::new_v4())
    .execute(&mut admin)
    .await
    .unwrap();
    dir.add_member(
        dir_org_id,
        "sub-dup",
        "Dup User",
        "dup@northwind.example",
        DirectoryRole::Member,
        now,
    );
    idp.set_user(NextUser {
        sub: "sub-dup".into(),
        email: "dup@northwind.example".into(),
        name: Some("Dup User".into()),
        email_verified: Some(true),
        sid: Some("sid-dup".into()),
        apps: Some(vec!["payvy".into()]),
    });
    let (_, loc, sess) = drive_suite_browser_flow(&app, "/auth/suite/start", None).await;
    assert_eq!(loc, "/sign-in?suite_error=account");
    assert!(sess.is_none(), "ambiguous email must never sign in");

    db.drop().await;
}

#[tokio::test]
async fn emailed_links_refused_when_linked_allowed_after_break_glass_and_re_enabled() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let idp = FakeSuiteIdp::start(db.clock.clone()).await;
    let dir = Arc::new(FakeOrganisationDirectory::new());
    let (state, sent_mail) = with_suite_stack(db.state.clone(), &idp, dir.clone());
    let app = payvy_server::router(state.clone());

    let org = payvy_store::DEFAULT_ORG;
    let dir_org_id = Uuid::new_v4();
    let now = *db.clock.lock().unwrap();
    dir.add_org(dir_org_id, "Northwind", true);
    dir.add_member(
        dir_org_id,
        "sub-alice",
        "Alice",
        "alice@northwind.example",
        DirectoryRole::Owner,
        now,
    );
    add_person(
        &state,
        org,
        "alice@northwind.example",
        "Alice",
        "alice",
        &["admin"],
    )
    .await;
    link_existing_company(&state, org, "alice", "sub-alice", dir_org_id).await;

    // Asking for an emailed link returns generic 202, sends ZERO emails!
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/auth/link")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({ "email": "alice@northwind.example" })).unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::ACCEPTED);
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert!(
        sent_mail.lock().unwrap().is_empty(),
        "linked company must send no emailed sign-in link"
    );

    // Operator break-glass `suite.disable` turns emailed links back on!
    let disabled = payvy_server::operator::run(
        &state,
        "suite.disable",
        json!({ "org_id": org, "reason": "identity provider outage" }),
        Mode::Commit {
            confirm_token: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(disabled["result"]["link"]["enforced"], false);
    assert_eq!(disabled["events"], json!(["company.suite_disabled"]));

    // Asking for an emailed link now sends the link!
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/auth/link")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({ "email": "alice@northwind.example" })).unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::ACCEPTED);
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert_eq!(
        sent_mail.lock().unwrap().len(),
        1,
        "break-glass allows emailed links again"
    );

    // Confirmed Admin `suite.enable` turns shared sign-in back on and blocks emailed links again!
    sent_mail.lock().unwrap().clear();
    let enabled = confirm(
        &state,
        &Actor::person(org, "alice"),
        "suite.enable",
        json!({}),
    )
    .await
    .unwrap();
    assert_eq!(enabled["result"]["link"]["enforced"], true);
    assert_eq!(enabled["events"], json!(["company.suite_enabled"]));

    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/auth/link")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({ "email": "alice@northwind.example" })).unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::ACCEPTED);
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert!(
        sent_mail.lock().unwrap().is_empty(),
        "re-enabling shared sign-in blocks emailed links again"
    );

    db.drop().await;
}

#[tokio::test]
async fn webhook_security_and_member_left_revokes_sessions_keys_and_mcp_connections() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let idp = FakeSuiteIdp::start(db.clock.clone()).await;
    let dir = Arc::new(FakeOrganisationDirectory::new());
    let (state, _) = with_suite_stack(db.state.clone(), &idp, dir.clone());
    let app = payvy_server::router(state.clone());

    let org = payvy_store::DEFAULT_ORG;
    let dir_org_id = Uuid::new_v4();
    let now = *db.clock.lock().unwrap();
    dir.add_org(dir_org_id, "Northwind", true);
    dir.add_member(
        dir_org_id,
        "sub-alice",
        "Alice",
        "alice@northwind.example",
        DirectoryRole::Owner,
        now,
    );
    dir.add_member(
        dir_org_id,
        "sub-bob",
        "Bob",
        "bob@northwind.example",
        DirectoryRole::Member,
        now,
    );
    add_person(
        &state,
        org,
        "alice@northwind.example",
        "Alice",
        "alice",
        &["admin"],
    )
    .await;
    add_person(
        &state,
        org,
        "bob@northwind.example",
        "Bob",
        "bob",
        &["admin"],
    )
    .await;
    link_existing_company(&state, org, "alice", "sub-alice", dir_org_id).await;

    // Sign Bob in through shared sign-in so he has a live session & subject binding.
    idp.set_user(NextUser {
        sub: "sub-bob".into(),
        email: "bob@northwind.example".into(),
        name: Some("Bob".into()),
        email_verified: Some(true),
        sid: Some("sid-bob".into()),
        apps: Some(vec!["payvy".into()]),
    });
    let (_, loc, bob_sess) = drive_suite_browser_flow(&app, "/auth/suite/start", None).await;
    assert_eq!(loc, "/");
    let bob_sess = bob_sess.unwrap();

    // Give Bob a person API key and an approved MCP OAuth agent connection.
    let (bob_key, bob_mcp_token) = create_person_key_and_mcp_connection(&state, org, "bob").await;

    let leave_payload = json!({
        "id": "evt-leave-bob-1",
        "type": "member.left",
        "occurred_at": now,
        "organisation_id": dir_org_id,
        "sub": "sub-bob"
    });

    // 1. Bad signature -> 400 refused, changes nothing.
    let bad_sig = send_webhook(&app, b"wrong-secret", now.timestamp(), &leave_payload).await;
    assert_eq!(bad_sig.status(), StatusCode::BAD_REQUEST);
    let bad_sig_body = read_json(bad_sig).await;

    // 2. Old timestamp (>5 min) -> 400 refused, changes nothing.
    let old_ts = send_webhook(
        &app,
        WEBHOOK_SECRET.as_bytes(),
        now.timestamp() - 301,
        &leave_payload,
    )
    .await;
    assert_eq!(old_ts.status(), StatusCode::BAD_REQUEST);

    // 3. Unknown organisation -> identical 400 refusal to bad signature, changes nothing.
    let unknown_org_payload = json!({
        "id": "evt-unknown-org",
        "type": "member.left",
        "occurred_at": now,
        "organisation_id": Uuid::new_v4(),
        "sub": "sub-bob"
    });
    let unknown_org = send_webhook(
        &app,
        WEBHOOK_SECRET.as_bytes(),
        now.timestamp(),
        &unknown_org_payload,
    )
    .await;
    assert_eq!(unknown_org.status(), StatusCode::BAD_REQUEST);
    assert_eq!(read_json(unknown_org).await, bad_sig_body);

    // Bob's session, key, and MCP connection are ALL still live!
    assert!(
        state
            .store
            .session(&payvy_server::hash_key(&bob_sess), now)
            .await
            .unwrap()
            .is_some()
    );
    assert!(
        state
            .store
            .actor_for_key_hash(&payvy_server::hash_key(&bob_key))
            .await
            .unwrap()
            .is_some()
    );
    assert!(
        state
            .store
            .actor_for_access_token_hash(&payvy_server::hash_key(&bob_mcp_token), now)
            .await
            .unwrap()
            .is_some()
    );

    // 4. Valid `member.left` webhook -> 200 OK and revokes session, person API key, AND MCP connection in one tx!
    let ok = send_webhook(
        &app,
        WEBHOOK_SECRET.as_bytes(),
        now.timestamp(),
        &leave_payload,
    )
    .await;
    assert_eq!(ok.status(), StatusCode::OK);

    assert!(
        state
            .store
            .session(&payvy_server::hash_key(&bob_sess), now)
            .await
            .unwrap()
            .is_none(),
        "session must be revoked"
    );
    assert!(
        state
            .store
            .actor_for_key_hash(&payvy_server::hash_key(&bob_key))
            .await
            .unwrap()
            .is_none(),
        "person API key must be revoked"
    );
    assert!(
        state
            .store
            .actor_for_access_token_hash(&payvy_server::hash_key(&bob_mcp_token), now)
            .await
            .unwrap()
            .is_none(),
        "MCP OAuth connection must be revoked"
    );

    // Events `connection.revoked` and `person.removed` were appended in that company.
    let events = commit(
        &state,
        &Actor::person(org, "alice"),
        "event.list",
        json!({}),
    )
    .await
    .unwrap();
    let ev_arr = events["result"]["events"].as_array().unwrap();
    let count_removed_before = ev_arr
        .iter()
        .filter(|e| e["kind"] == "person.removed")
        .count();
    let count_conn_revoked = ev_arr
        .iter()
        .filter(|e| e["kind"] == "connection.revoked")
        .count();
    assert_eq!(count_removed_before, 1);
    assert_eq!(count_conn_revoked, 1);

    // 5. Re-add Bob (to prove a repeated webhook id changes NOTHING!), then replay the SAME event id.
    add_person(
        &state,
        org,
        "bob@northwind.example",
        "Bob",
        "bob",
        &["admin"],
    )
    .await;
    let replay = send_webhook(
        &app,
        WEBHOOK_SECRET.as_bytes(),
        now.timestamp(),
        &leave_payload,
    )
    .await;
    assert_eq!(replay.status(), StatusCode::OK);
    let people = commit(
        &state,
        &Actor::person(org, "alice"),
        "person.list",
        json!({}),
    )
    .await
    .unwrap();
    assert!(
        people["result"]["people"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["actor"] == "bob"),
        "repeated event id must change nothing"
    );

    db.drop().await;
}

#[tokio::test]
async fn reconciliation_removes_departed_members_and_outage_removes_no_one() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let idp = FakeSuiteIdp::start(db.clock.clone()).await;
    let dir = Arc::new(FakeOrganisationDirectory::new());
    dir.set_page_size(Some(1)); // Exercise cursor pagination!
    let (state, _) = with_suite_stack(db.state.clone(), &idp, dir.clone());
    let app = payvy_server::router(state.clone());

    let org = payvy_store::DEFAULT_ORG;
    let dir_org_id = Uuid::new_v4();
    let now = *db.clock.lock().unwrap();
    dir.add_org(dir_org_id, "Northwind", true);
    dir.add_member(
        dir_org_id,
        "sub-alice",
        "Alice",
        "alice@northwind.example",
        DirectoryRole::Owner,
        now,
    );
    dir.add_member(
        dir_org_id,
        "sub-bob",
        "Bob",
        "bob@northwind.example",
        DirectoryRole::Member,
        now,
    );
    add_person(
        &state,
        org,
        "alice@northwind.example",
        "Alice",
        "alice",
        &["admin"],
    )
    .await;
    add_person(
        &state,
        org,
        "bob@northwind.example",
        "Bob",
        "bob",
        &["admin"],
    )
    .await;
    link_existing_company(&state, org, "alice", "sub-alice", dir_org_id).await;

    // Bind Bob by signing him in + create key + MCP connection.
    idp.set_user(NextUser {
        sub: "sub-bob".into(),
        email: "bob@northwind.example".into(),
        name: Some("Bob".into()),
        email_verified: Some(true),
        sid: Some("sid-bob-rec".into()),
        apps: Some(vec!["payvy".into()]),
    });
    let (_, _, bob_sess) = drive_suite_browser_flow(&app, "/auth/suite/start", None).await;
    let bob_sess = bob_sess.unwrap();
    let (bob_key, bob_mcp) = create_person_key_and_mcp_connection(&state, org, "bob").await;

    // 1. Directory outage during reconciliation -> removes NO ONE!
    dir.set_outage(true);
    let r1 = directory_worker::tick(&state).await.unwrap();
    assert_eq!(r1.companies_skipped_on_error, 1);
    assert_eq!(r1.people_removed, 0);
    assert!(
        state
            .store
            .session(&payvy_server::hash_key(&bob_sess), now)
            .await
            .unwrap()
            .is_some()
    );

    // 2. Directory recovers, Bob has left -> reconciliation removes Bob + revokes session/key/MCP!
    dir.set_outage(false);
    dir.remove_member(dir_org_id, "sub-bob");
    let r2 = directory_worker::tick(&state).await.unwrap();
    assert_eq!(r2.companies_checked, 1);
    assert_eq!(r2.people_removed, 1);
    assert!(
        state
            .store
            .session(&payvy_server::hash_key(&bob_sess), now)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        state
            .store
            .actor_for_key_hash(&payvy_server::hash_key(&bob_key))
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        state
            .store
            .actor_for_access_token_hash(&payvy_server::hash_key(&bob_mcp), now)
            .await
            .unwrap()
            .is_none()
    );

    // 3. Running reconciliation again is idempotent (0 removed, Alice untouched).
    let r3 = directory_worker::tick(&state).await.unwrap();
    assert_eq!(r3.people_removed, 0);
    let people = commit(
        &state,
        &Actor::person(org, "alice"),
        "person.list",
        json!({}),
    )
    .await
    .unwrap();
    assert_eq!(people["result"]["people"].as_array().unwrap().len(), 1);

    db.drop().await;
}

#[tokio::test]
async fn backchannel_logout_ends_sessions_in_every_company_and_refuses_repeated_jti() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let idp = FakeSuiteIdp::start(db.clock.clone()).await;
    let dir = Arc::new(FakeOrganisationDirectory::new());
    let (state, _) = with_suite_stack(db.state.clone(), &idp, dir.clone());
    let app = payvy_server::router(state.clone());

    let org_a = payvy_store::DEFAULT_ORG;
    let org_b = db.add_org().await;
    let dir_a = Uuid::new_v4();
    let dir_b = Uuid::new_v4();
    let now = *db.clock.lock().unwrap();

    for (d_id, name, org_id) in [(dir_a, "Northwind", org_a), (dir_b, "Contoso", org_b)] {
        dir.add_org(d_id, name, true);
        dir.add_member(
            d_id,
            "sub-alice",
            "Alice",
            "alice@northwind.example",
            DirectoryRole::Owner,
            now,
        );
        add_person(
            &state,
            org_id,
            "alice@northwind.example",
            "Alice",
            "alice",
            &["admin"],
        )
        .await;
        link_existing_company(&state, org_id, "alice", "sub-alice", d_id).await;
    }

    // Start two separate sessions for Alice: one in Org A and one in Org B.
    idp.set_user(NextUser {
        sub: "sub-alice".into(),
        email: "alice@northwind.example".into(),
        name: Some("Alice".into()),
        email_verified: Some(true),
        sid: Some("sid-1".into()),
        apps: Some(vec!["payvy".into()]),
    });
    let (_, loc1, _) = drive_suite_browser_flow(&app, "/auth/suite/start", None).await;
    let t1 = loc1.split("#suite_ticket=").nth(1).unwrap().to_owned();
    let c1 = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/auth/suite/choose")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({ "ticket": t1, "org_id": org_a })).unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let sess_a = extract_cookie(&c1, "payvy_session").unwrap();

    idp.set_user(NextUser {
        sub: "sub-alice".into(),
        email: "alice@northwind.example".into(),
        name: Some("Alice".into()),
        email_verified: Some(true),
        sid: Some("sid-2".into()),
        apps: Some(vec!["payvy".into()]),
    });
    let (_, loc2, _) = drive_suite_browser_flow(&app, "/auth/suite/start", None).await;
    let t2 = loc2.split("#suite_ticket=").nth(1).unwrap().to_owned();
    let c2 = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/auth/suite/choose")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({ "ticket": t2, "org_id": org_b })).unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let sess_b = extract_cookie(&c2, "payvy_session").unwrap();

    // Give Alice a person API key in Org A: back-channel logout ends SESSIONS ONLY!
    let (key_a, _) = create_person_key_and_mcp_connection(&state, org_a, "alice").await;

    // Send Back-Channel Logout with `sub` only (no `sid`) -> ends sessions in BOTH Org A and Org B!
    let logout_jwt = idp.sign_logout_token("jti-bcl-1", Some("sub-alice"), None);
    let bcl = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/auth/suite/backchannel-logout")
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(format!("logout_token={logout_jwt}")))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bcl.status(), StatusCode::OK);
    assert_eq!(
        bcl.headers()
            .get(header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("no-store")
    );

    assert!(
        state
            .store
            .session(&payvy_server::hash_key(&sess_a), now)
            .await
            .unwrap()
            .is_none(),
        "session in Org A ended"
    );
    assert!(
        state
            .store
            .session(&payvy_server::hash_key(&sess_b), now)
            .await
            .unwrap()
            .is_none(),
        "session in Org B ended"
    );
    assert!(
        state
            .store
            .actor_for_key_hash(&payvy_server::hash_key(&key_a))
            .await
            .unwrap()
            .is_some(),
        "back-channel logout ends sessions only, not person API keys"
    );

    // Repeating the same `jti` is refused with 400!
    let replay = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/auth/suite/backchannel-logout")
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(format!("logout_token={logout_jwt}")))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(replay.status(), StatusCode::BAD_REQUEST);

    db.drop().await;
}

#[tokio::test]
async fn config_unset_preserves_self_hosted_behaviour() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let (mailer, sent_mail) = capturing_mailer();
    let state = db.state.clone().with_auth(Auth::new(APP_URL, mailer));
    let app = payvy_server::router(state.clone());

    let org = payvy_store::DEFAULT_ORG;
    add_person(
        &state,
        org,
        "alice@northwind.example",
        "Alice",
        "alice",
        &["admin"],
    )
    .await;

    // Shared sign-in config says disabled, start/callback/logout/webhook all return 404.
    let cfg = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/auth/suite/config")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(cfg.status(), StatusCode::OK);
    assert_eq!(read_json(cfg).await["enabled"], false);

    for (method, path) in [
        ("GET", "/auth/suite/start"),
        ("GET", "/auth/suite/callback"),
        ("POST", "/auth/suite/backchannel-logout"),
        ("POST", "/webhooks/directory"),
    ] {
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(path)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::NOT_FOUND, "{method} {path}");
    }

    // Emailed sign-in links work identically to today, and DELETE /auth/session returns 204!
    let link_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/auth/link")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({ "email": "alice@northwind.example" })).unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(link_res.status(), StatusCode::ACCEPTED);
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    let token = {
        let mails = sent_mail.lock().unwrap();
        assert_eq!(mails.len(), 1);
        mails[0]
            .text
            .split("#token=")
            .nth(1)
            .unwrap()
            .split_whitespace()
            .next()
            .unwrap()
            .to_owned()
    };
    let redeem = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/auth/session")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({ "token": token })).unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(redeem.status(), StatusCode::OK);
    let sess = extract_cookie(&redeem, "payvy_session").unwrap();
    let signout = app
        .clone()
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri("/auth/session")
                .header(header::COOKIE, format!("payvy_session={sess}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(signout.status(), StatusCode::NO_CONTENT);

    db.drop().await;
}

#[tokio::test]
async fn http_directory_client_and_rls_isolation() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let dir_org_id = Uuid::new_v4();
    let now = *db.clock.lock().unwrap();

    // Start a local fake HTTP directory server on 127.0.0.1 to exercise HttpOrganisationDirectory.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");
    let fake_app = Router::new()
        .route(
            "/api/apps/organisations",
            get(
                move |headers: HeaderMap, Query(q): Query<HashMap<String, String>>| async move {
                    let auth = headers
                        .get(header::AUTHORIZATION)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("");
                    let expected = format!(
                        "Basic {}",
                        STANDARD.encode(format!("{CLIENT_ID}:{CLIENT_SECRET}"))
                    );
                    if auth != expected {
                        return (
                            StatusCode::UNAUTHORIZED,
                            Json(json!({ "error": "unauthorized" })),
                        )
                            .into_response();
                    }
                    if q.get("sub").map(String::as_str) == Some("sub-gone") {
                        return (
                            StatusCode::FORBIDDEN,
                            Json(json!({ "error": "not_a_member" })),
                        )
                            .into_response();
                    }
                    Json(json!({
                        "organisations": [{
                            "organisation_id": dir_org_id,
                            "name": "Northwind",
                            "role": "owner",
                            "app_enabled": true
                        }]
                    }))
                    .into_response()
                },
            ),
        )
        .route(
            "/api/apps/organisations/{id}/members",
            get(move |Query(q): Query<HashMap<String, String>>| async move {
                if !q.contains_key("cursor") {
                    Json(json!({
                        "organisation_id": dir_org_id,
                        "members": [{
                            "sub": "sub-1",
                            "name": "Alice",
                            "email": "alice@northwind.example",
                            "role": "owner",
                            "joined_at": now
                        }],
                        "next_cursor": "p2"
                    }))
                    .into_response()
                } else {
                    Json(json!({
                        "organisation_id": dir_org_id,
                        "members": [{
                            "sub": "sub-2",
                            "name": "Bob",
                            "email": "bob@northwind.example",
                            "role": "member",
                            "joined_at": now
                        }],
                        "next_cursor": null
                    }))
                    .into_response()
                }
            }),
        );
    let _srv = tokio::spawn(async move {
        let _ = axum::serve(listener, fake_app).await;
    });

    let client = HttpOrganisationDirectory::new(&base_url, CLIENT_ID, CLIENT_SECRET).unwrap();
    let orgs = client.list_organisations("sub-1").await.unwrap();
    assert_eq!(orgs.len(), 1);
    assert_eq!(orgs[0].organisation_id, dir_org_id);
    assert_eq!(orgs[0].role, DirectoryRole::Owner);

    let err = client
        .check_membership("sub-gone", dir_org_id)
        .await
        .unwrap_err();
    assert_eq!(err, DirectoryError::NotMember);

    let p1 = client.list_members(dir_org_id, None, 1).await.unwrap();
    assert_eq!(p1.members.len(), 1);
    assert_eq!(p1.next_cursor.as_deref(), Some("p2"));
    let p2 = client
        .list_members(dir_org_id, p1.next_cursor.as_deref(), 1)
        .await
        .unwrap();
    assert_eq!(p2.members.len(), 1);
    assert_eq!(p2.next_cursor, None);

    // Verify RLS isolation on `suite_links`, `suite_subjects`, `directory_webhook_events`.
    let org_a = payvy_store::DEFAULT_ORG;
    let org_b = db.add_org().await;
    {
        let mut tx_a = db.state.store.begin(org_a).await.unwrap();
        payvy_store::suite::insert_link(
            &mut tx_a,
            org_a,
            dir_org_id,
            "https://id.northwind.example",
            "alice",
            now,
        )
        .await
        .unwrap();
        payvy_store::suite::record_webhook_event(&mut tx_a, org_a, "evt-rls", "member.left", now)
            .await
            .unwrap();
        tx_a.commit().await.unwrap();
    }
    {
        let mut tx_b = db.state.store.begin(org_b).await.unwrap();
        assert!(
            payvy_store::suite::get_link(&mut tx_b)
                .await
                .unwrap()
                .is_none()
        );
        let wh_count: i64 = sqlx::query("SELECT count(*) AS c FROM directory_webhook_events")
            .fetch_one(&mut *tx_b)
            .await
            .unwrap()
            .get("c");
        assert_eq!(wh_count, 0, "RLS must isolate directory_webhook_events");
        tx_b.rollback().await.unwrap();
    }

    db.drop().await;
}

#[tokio::test]
async fn membership_recheck_caches_five_minutes_and_revokes_on_not_a_member() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let idp = FakeSuiteIdp::start(db.clock.clone()).await;
    let dir = Arc::new(FakeOrganisationDirectory::new());
    let (state, _) = with_suite_stack(db.state.clone(), &idp, dir.clone());
    let app = payvy_server::router(state.clone());

    let org = payvy_store::DEFAULT_ORG;
    let dir_org_id = Uuid::new_v4();
    let now = *db.clock.lock().unwrap();
    dir.add_org(dir_org_id, "Northwind", true);
    dir.add_member(
        dir_org_id,
        "sub-alice",
        "Alice",
        "alice@northwind.example",
        DirectoryRole::Owner,
        now,
    );
    dir.add_member(
        dir_org_id,
        "sub-bob",
        "Bob",
        "bob@northwind.example",
        DirectoryRole::Member,
        now,
    );
    add_person(
        &state,
        org,
        "alice@northwind.example",
        "Alice",
        "alice",
        &["admin"],
    )
    .await;
    add_person(
        &state,
        org,
        "bob@northwind.example",
        "Bob",
        "bob",
        &["admin"],
    )
    .await;
    link_existing_company(&state, org, "alice", "sub-alice", dir_org_id).await;

    // Sign Bob in and create key + MCP connection.
    idp.set_user(NextUser {
        sub: "sub-bob".into(),
        email: "bob@northwind.example".into(),
        name: Some("Bob".into()),
        email_verified: Some(true),
        sid: Some("sid-bob-cache".into()),
        apps: Some(vec!["payvy".into()]),
    });
    let (_, loc, bob_sess) = drive_suite_browser_flow(&app, "/auth/suite/start", None).await;
    assert_eq!(loc, "/");
    let bob_sess = bob_sess.unwrap();
    let (bob_key, bob_mcp) = create_person_key_and_mcp_connection(&state, org, "bob").await;

    // 1. Within 5 minutes, check_and_enforce_membership hits cache (0 extra directory check calls).
    let calls_before = dir.check_calls();
    payvy_server::suite_auth::check_and_enforce_membership(&state, org, dir_org_id, "sub-bob")
        .await
        .unwrap();
    assert_eq!(dir.check_calls(), calls_before, "cached within 5 minutes");

    // 2. Advance clock past 5 minutes; Bob has left the organisation -> re-check hits directory
    //    and immediately revokes session, person API key, AND MCP connection in one transaction!
    *db.clock.lock().unwrap() += Duration::minutes(6);
    dir.remove_member(dir_org_id, "sub-bob");
    let res =
        payvy_server::suite_auth::check_and_enforce_membership(&state, org, dir_org_id, "sub-bob")
            .await;
    assert_eq!(
        res,
        Err(payvy_server::suite_auth::MembershipCheckError::NotMember)
    );
    assert_eq!(dir.check_calls(), calls_before + 1);

    let later = *db.clock.lock().unwrap();
    assert!(
        state
            .store
            .session(&payvy_server::hash_key(&bob_sess), later)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        state
            .store
            .actor_for_key_hash(&payvy_server::hash_key(&bob_key))
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        state
            .store
            .actor_for_access_token_hash(&payvy_server::hash_key(&bob_mcp), later)
            .await
            .unwrap()
            .is_none()
    );

    db.drop().await;
}

#[tokio::test]
async fn cli_suite_disable_turns_off_enforcement_and_records_event() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let idp = FakeSuiteIdp::start(db.clock.clone()).await;
    let dir = Arc::new(FakeOrganisationDirectory::new());
    let (state, _) = with_suite_stack(db.state.clone(), &idp, dir.clone());

    let org = payvy_store::DEFAULT_ORG;
    let dir_org_id = Uuid::new_v4();
    let now = *db.clock.lock().unwrap();
    dir.add_org(dir_org_id, "Northwind", true);
    dir.add_member(
        dir_org_id,
        "sub-alice",
        "Alice",
        "alice@northwind.example",
        DirectoryRole::Owner,
        now,
    );
    add_person(
        &state,
        org,
        "alice@northwind.example",
        "Alice",
        "alice",
        &["admin"],
    )
    .await;
    link_existing_company(&state, org, "alice", "sub-alice", dir_org_id).await;

    let out = std::process::Command::new(env!("CARGO_BIN_EXE_payvy"))
        .env("DATABASE_URL", &db.app_url)
        .args([
            "suite",
            "disable",
            "--org",
            &org.to_string(),
            "--reason",
            "upstream outage",
        ])
        .output()
        .expect("run payvy suite disable");
    assert!(
        out.status.success(),
        "payvy suite disable failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let parsed: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(parsed["link"]["enforced"], false);
    assert_eq!(parsed["link"]["disabled_reason"], "upstream outage");

    let route = state.store.suite_route_for_org(org).await.unwrap().unwrap();
    assert!(!route.enforced);

    db.drop().await;
}
