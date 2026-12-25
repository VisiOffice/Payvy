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
    DirectoryPaths, FakeOrganisationDirectory, HttpOrganisationDirectory, OrganisationDirectory,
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
    let p = payvy_server::commands::run(
        state,
        &who,
        "suite.link",
        json!({ "directory_organisation_id": dir_org_id }),
        Mode::Preview,
    )
    .await
    .unwrap();
    let losing: Vec<String> = p["result"]["people_losing_access"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|v| v["email"].as_str().map(str::to_owned))
        .collect();
    if losing.is_empty() {
        let token = p["confirm_token"].as_str().unwrap().to_owned();
        payvy_server::commands::run(
            state,
            &who,
            "suite.link",
            json!({ "directory_organisation_id": dir_org_id }),
            Mode::Commit {
                confirm_token: Some(token),
            },
        )
        .await
        .unwrap();
    } else {
        confirm(
            state,
            &who,
            "suite.link",
            json!({
                "directory_organisation_id": dir_org_id,
                "acknowledge_unmatched_emails": losing,
            }),
        )
        .await
        .unwrap();
    }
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
    let agent_actor = format!("agent-{actor}");
    sqlx::query(
        "INSERT INTO agent_connections (
            id, org_id, client_id, client_name, redirect_host, actor, scopes,
            approved_by, approved_at, expires_at
         ) VALUES ($1, $2, $3, 'Test Agent', 'agent.example', $4, ARRAY['read'], $5, $6, $7)",
    )
    .bind(conn_id)
    .bind(org)
    .bind(client_id)
    .bind(&agent_actor)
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
    assert!(sign_out_url.starts_with(&format!("{}/logout?", idp.issuer)));
    assert!(sign_out_url.contains(&format!("client_id={CLIENT_ID}")));
    assert!(sign_out_url.contains("post_logout_redirect_uri="));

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
    commit(
        &state,
        &Actor::person(org, "alice"),
        "person.add",
        json!({
            "email": "bob@northwind.example",
            "name": "Bob",
            "actor": "bob",
            "roles": ["admin"]
        }),
    )
    .await
    .unwrap();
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
            "/organisations",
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
            "/organisations/{id}/members",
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

// ── Review fixes (#292) tests ───────────────────────────────────────────────

/// Blocking #1: an existing person who never did a shared sign-in (no row in
/// `suite_subjects`) and holds an MCP agent connection and person API key is
/// matched by verified email during reconciliation and revoked once they leave
/// the directory organisation.
#[tokio::test]
async fn unbound_person_with_mcp_connection_revoked_by_reconciliation() {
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
        "Bob@Northwind.Example",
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
        &["approver"],
    )
    .await;

    // Bob already had a person API key and an approved MCP connection before linking,
    // and never signs in through shared sign-in (so he has no `suite_subjects` row).
    let (bob_key, bob_mcp) = create_person_key_and_mcp_connection(&state, org, "bob").await;
    link_existing_company(&state, org, "alice", "sub-alice", dir_org_id).await;

    // Confirm Bob is unbound in `suite_subjects`.
    {
        let mut tx = state.store.begin(org).await.unwrap();
        let bound = payvy_store::suite::list_bound_active_people(&mut tx, org, &idp.issuer)
            .await
            .unwrap();
        assert_eq!(bound.len(), 1);
        assert_eq!(bound[0].actor, "alice");
        tx.rollback().await.unwrap();
    }

    // While Bob is still in the directory member list (matched by verified email),
    // reconciliation keeps him and his MCP connection active.
    let rep1 = directory_worker::tick(&state).await.unwrap();
    assert_eq!(rep1.companies_checked, 1);
    assert_eq!(rep1.people_removed, 0);
    let mcp_ok = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/mcp")
                .header(header::AUTHORIZATION, format!("Bearer {bob_mcp}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    r#"{"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(mcp_ok.status(), StatusCode::OK);

    // Bob leaves the directory organisation; reconciliation matches unbound Bob by
    // verified email, sees he is absent, and suspends him (revoking his person API
    // key + MCP connection while keeping his Payvy roles intact).
    dir.remove_member(dir_org_id, "sub-bob");
    let rep2 = directory_worker::tick(&state).await.unwrap();
    assert_eq!(rep2.companies_checked, 1);
    assert_eq!(rep2.people_removed, 0);
    assert_eq!(rep2.people_suspended, 1);

    assert!(
        state
            .store
            .actor_for_key_hash(&payvy_server::hash_key(&bob_key))
            .await
            .unwrap()
            .is_none(),
        "unbound person's API key must be revoked"
    );
    let mcp_revoked = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/mcp")
                .header(header::AUTHORIZATION, format!("Bearer {bob_mcp}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    r#"{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        mcp_revoked.status(),
        StatusCode::UNAUTHORIZED,
        "unbound person's MCP connection must be revoked"
    );

    // Bob is suspended (not deleted): roles stay intact, `connection.revoked` and
    // `person.directory_suspended` were recorded (no `person.removed`), and
    // `person.list` shows him as `not_in_organisation`.
    let mut tx = state.store.begin(org).await.unwrap();
    let bob_still_there = payvy_store::person_by_actor_in_org(&mut tx, org, "bob")
        .await
        .unwrap();
    assert!(
        bob_still_there.is_some(),
        "unbound person must be suspended, not deleted"
    );
    let bob_roles = payvy_store::actor_roles(&mut tx, org, "bob").await.unwrap();
    assert_eq!(bob_roles, vec![payvy_domain::permissions::Role::Approver]);
    let kinds: Vec<String> = sqlx::query_scalar(
        "SELECT kind FROM events WHERE org_id = $1 AND kind IN ('connection.revoked', 'person.directory_suspended', 'person.removed')",
    )
    .bind(org)
    .fetch_all(&mut *tx)
    .await
    .unwrap();
    tx.rollback().await.unwrap();
    assert!(kinds.contains(&"connection.revoked".to_owned()));
    assert!(kinds.contains(&"person.directory_suspended".to_owned()));
    assert!(!kinds.contains(&"person.removed".to_owned()));

    let people_res = commit(
        &state,
        &Actor::person(org, "alice"),
        "person.list",
        json!({}),
    )
    .await
    .unwrap();
    let bob_row = people_res["result"]["people"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["actor"] == "bob")
        .unwrap();
    assert_eq!(bob_row["directory_status"], "not_in_organisation");

    db.drop().await;
}

/// Blocking #2: misshapen 200 (missing `members`), mismatched `organisation_id`,
/// and empty `members: []` for a company with people are skipped without removing
/// anyone; reconciliation also never removes the last Admin and records an event.
#[tokio::test]
async fn reconciliation_guards_misshapen_empty_mismatched_and_last_admin() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let idp = FakeSuiteIdp::start(db.clock.clone()).await;
    let org = payvy_store::DEFAULT_ORG;
    let dir_org_id = Uuid::new_v4();
    let other_org_id = Uuid::new_v4();
    let now = *db.clock.lock().unwrap();

    // Programmable fake HTTP directory server so we test through the real
    // `HttpOrganisationDirectory` deserialization and worker path.
    let members_payload: Arc<Mutex<Value>> = Arc::new(Mutex::new(json!({
        "organisation_id": dir_org_id,
        "members": [{
            "sub": "sub-alice",
            "name": "Alice",
            "email": "alice@northwind.example",
            "role": "owner",
            "joined_at": now
        }]
    })));
    let payload_ref = members_payload.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");
    let fake_http = Router::new()
        .route(
            "/organisations",
            get(move || async move {
                Json(json!({
                    "organisations": [{
                        "organisation_id": dir_org_id,
                        "name": "Northwind",
                        "role": "owner",
                        "app_enabled": true
                    }]
                }))
            }),
        )
        .route(
            "/organisations/{id}/members",
            get(move || {
                let p = payload_ref.lock().unwrap().clone();
                async move { Json(p) }
            }),
        );
    let _srv = tokio::spawn(async move {
        let _ = axum::serve(listener, fake_http).await;
    });

    let http_dir =
        Arc::new(HttpOrganisationDirectory::new(&base_url, CLIENT_ID, CLIENT_SECRET).unwrap());
    let (state, _) = with_suite_stack(db.state.clone(), &idp, http_dir);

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
    {
        let mut tx = state.store.begin(org).await.unwrap();
        let bob = payvy_store::person_by_actor_in_org(&mut tx, org, "bob")
            .await
            .unwrap()
            .unwrap();
        payvy_store::suite::check_or_bind_subject(
            &mut tx,
            org,
            &idp.issuer,
            bob.id,
            "sub-bob",
            now,
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
    }

    // 1. Misshapen 200 missing `members` field -> rejected as Unavailable, removes no one.
    *members_payload.lock().unwrap() = json!({ "organisation_id": dir_org_id });
    let r1 = directory_worker::tick(&state).await.unwrap();
    assert_eq!(r1.companies_skipped_on_error, 1);
    assert_eq!(r1.people_removed, 0);

    // 2. Mismatched `organisation_id` -> rejected as Unavailable, removes no one.
    *members_payload.lock().unwrap() = json!({
        "organisation_id": other_org_id,
        "members": [{
            "sub": "sub-other",
            "name": "Other",
            "email": "other@northwind.example",
            "role": "member",
            "joined_at": now
        }]
    });
    let r2 = directory_worker::tick(&state).await.unwrap();
    assert_eq!(r2.companies_skipped_on_error, 1);
    assert_eq!(r2.people_removed, 0);

    // 3. Empty `members: []` for a company with bound people -> suspicious, skips & removes no one.
    *members_payload.lock().unwrap() = json!({
        "organisation_id": dir_org_id,
        "members": []
    });
    let r3 = directory_worker::tick(&state).await.unwrap();
    assert_eq!(r3.companies_skipped_on_error, 1);
    assert_eq!(r3.people_removed, 0);

    {
        let mut tx = state.store.begin(org).await.unwrap();
        assert_eq!(payvy_store::people(&mut tx, org).await.unwrap().len(), 2);
        tx.rollback().await.unwrap();
    }

    // 4. Valid non-empty list containing neither Admin (only Charlie) -> removes
    //    the first Admin, protects the LAST remaining Admin, and records an event.
    *members_payload.lock().unwrap() = json!({
        "organisation_id": dir_org_id,
        "members": [{
            "sub": "sub-charlie",
            "name": "Charlie",
            "email": "charlie@northwind.example",
            "role": "member",
            "joined_at": now
        }]
    });
    let r4 = directory_worker::tick(&state).await.unwrap();
    assert_eq!(r4.companies_checked, 1);
    assert_eq!(r4.people_removed, 1);
    assert_eq!(r4.last_admins_skipped, 1);

    {
        let mut tx = state.store.begin(org).await.unwrap();
        let admins = payvy_store::sign_in_admins(&mut tx, org).await.unwrap();
        assert_eq!(
            admins.len(),
            1,
            "last admin must never be removed by reconciliation"
        );
        let skip_events: Vec<Value> = sqlx::query_scalar(
            "SELECT payload FROM events WHERE org_id = $1 AND kind = 'directory.reconcile_skipped_last_admin'",
        )
        .bind(org)
        .fetch_all(&mut *tx)
        .await
        .unwrap();
        assert_eq!(skip_events.len(), 1);
        assert_eq!(skip_events[0]["actor"], admins[0]);
        tx.rollback().await.unwrap();
    }

    db.drop().await;
}

/// Blocking #3: bare HTTP 404 (and unexpected 200 omitting the org) are treated
/// as `Unavailable` and remove NO ONE; only explicit `403 {"error":"not_a_member"}`
/// revokes access.
#[tokio::test]
async fn http_404_is_unavailable_and_only_explicit_not_a_member_revokes() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let idp = FakeSuiteIdp::start(db.clock.clone()).await;
    let org = payvy_store::DEFAULT_ORG;
    let dir_org_id = Uuid::new_v4();

    #[derive(Clone, Copy)]
    enum Mode404 {
        OkMember,
        Bare404,
        Json404,
        Empty200,
        ExplicitNotMember,
    }
    let mode = Arc::new(Mutex::new(Mode404::OkMember));
    let mode_ref = mode.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");
    let now = *db.clock.lock().unwrap();
    let fake_http = Router::new()
        .route(
            "/organisations/{id}/members",
            get(move || async move {
                Json(json!({
                    "organisation_id": dir_org_id,
                    "members": [
                        {
                            "sub": "sub-alice",
                            "name": "Alice",
                            "email": "alice@northwind.example",
                            "role": "owner",
                            "joined_at": now
                        },
                        {
                            "sub": "sub-bob",
                            "name": "Bob",
                            "email": "bob@northwind.example",
                            "role": "member",
                            "joined_at": now
                        }
                    ]
                }))
            }),
        )
        .route(
            "/organisations",
            get(move |Query(q): Query<HashMap<String, String>>| {
                let cur = *mode_ref.lock().unwrap();
                async move {
                    if q.get("sub").map(String::as_str) == Some("sub-alice") {
                        return Json(json!({
                            "organisations": [{
                                "organisation_id": dir_org_id,
                                "name": "Northwind",
                                "role": "owner",
                                "app_enabled": true
                            }]
                        }))
                        .into_response();
                    }
                    match cur {
                        Mode404::OkMember => Json(json!({
                            "organisations": [{
                                "organisation_id": dir_org_id,
                                "name": "Northwind",
                                "role": "member",
                                "app_enabled": true
                            }]
                        }))
                        .into_response(),
                        Mode404::Bare404 => (StatusCode::NOT_FOUND, "Not Found").into_response(),
                        Mode404::Json404 => {
                            (StatusCode::NOT_FOUND, Json(json!({ "error": "not_found" })))
                                .into_response()
                        }
                        Mode404::Empty200 => Json(json!({ "organisations": [] })).into_response(),
                        Mode404::ExplicitNotMember => (
                            StatusCode::FORBIDDEN,
                            Json(json!({ "error": "not_a_member" })),
                        )
                            .into_response(),
                    }
                }
            }),
        );
    let _srv = tokio::spawn(async move {
        let _ = axum::serve(listener, fake_http).await;
    });

    let http_dir =
        Arc::new(HttpOrganisationDirectory::new(&base_url, CLIENT_ID, CLIENT_SECRET).unwrap());
    let (state, _) = with_suite_stack(db.state.clone(), &idp, http_dir);
    let app = payvy_server::router(state.clone());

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
        &["approver"],
    )
    .await;
    link_existing_company(&state, org, "alice", "sub-alice", dir_org_id).await;

    // Sign Bob in via real OIDC callback and give him a person API key + MCP connection.
    idp.set_user(NextUser {
        sub: "sub-bob".into(),
        email: "bob@northwind.example".into(),
        name: Some("Bob".into()),
        email_verified: Some(true),
        sid: Some("sid-bob-404".into()),
        apps: Some(vec!["payvy".into()]),
    });
    let (_, loc, bob_sess) = drive_suite_browser_flow(&app, "/auth/suite/start", None).await;
    assert_eq!(loc, "/");
    let bob_sess = bob_sess.unwrap();
    let (bob_key, bob_mcp) = create_person_key_and_mcp_connection(&state, org, "bob").await;

    // Bare 404, JSON 404, and unexpected empty 200 -> all return Unavailable and remove NO ONE.
    for m in [Mode404::Bare404, Mode404::Json404, Mode404::Empty200] {
        *mode.lock().unwrap() = m;
        *db.clock.lock().unwrap() += Duration::minutes(6);
        let res = payvy_server::suite_auth::check_and_enforce_membership(
            &state, org, dir_org_id, "sub-bob",
        )
        .await;
        assert_eq!(
            res,
            Err(payvy_server::suite_auth::MembershipCheckError::Unavailable)
        );
        let t = *db.clock.lock().unwrap();
        assert!(
            state
                .store
                .session(&payvy_server::hash_key(&bob_sess), t)
                .await
                .unwrap()
                .is_some(),
            "session must survive 404/unexpected response"
        );
        assert!(
            state
                .store
                .actor_for_key_hash(&payvy_server::hash_key(&bob_key))
                .await
                .unwrap()
                .is_some(),
            "person API key must survive 404/unexpected response"
        );
        assert!(
            state
                .store
                .actor_for_access_token_hash(&payvy_server::hash_key(&bob_mcp), t)
                .await
                .unwrap()
                .is_some(),
            "MCP connection must survive 404/unexpected response"
        );
    }

    // Explicit 403 `not_a_member` -> revokes Bob's session, key, and MCP connection.
    *mode.lock().unwrap() = Mode404::ExplicitNotMember;
    *db.clock.lock().unwrap() += Duration::minutes(6);
    let res =
        payvy_server::suite_auth::check_and_enforce_membership(&state, org, dir_org_id, "sub-bob")
            .await;
    assert_eq!(
        res,
        Err(payvy_server::suite_auth::MembershipCheckError::NotMember)
    );
    let t = *db.clock.lock().unwrap();
    assert!(
        state
            .store
            .session(&payvy_server::hash_key(&bob_sess), t)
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
            .actor_for_access_token_hash(&payvy_server::hash_key(&bob_mcp), t)
            .await
            .unwrap()
            .is_none()
    );

    db.drop().await;
}

/// Blocking #4: a per-person `app_not_enabled` / `app_enabled: false` check
/// refuses ONLY that sign-in and never wipes company access; company-wide
/// revocation happens only on a signed `app.disabled` webhook or reconciliation's
/// organisation-level read.
#[tokio::test]
async fn per_person_app_not_enabled_only_refuses_that_signin() {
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
        &["approver"],
    )
    .await;
    link_existing_company(&state, org, "alice", "sub-alice", dir_org_id).await;

    // Sign Alice in and give her a person API key + MCP connection.
    idp.set_user(NextUser {
        sub: "sub-alice".into(),
        email: "alice@northwind.example".into(),
        name: Some("Alice".into()),
        email_verified: Some(true),
        sid: Some("sid-alice-keep".into()),
        apps: Some(vec!["payvy".into()]),
    });
    let (_, loc, alice_sess) = drive_suite_browser_flow(&app, "/auth/suite/start", None).await;
    assert_eq!(loc, "/");
    let alice_sess = alice_sess.unwrap();
    let (alice_key, alice_mcp) = create_person_key_and_mcp_connection(&state, org, "alice").await;

    // Per-person app_enabled: false for Bob only.
    dir.set_member_app_enabled(dir_org_id, "sub-bob", false);

    // 1. Bob tries real OIDC callback -> refused with `app_not_enabled`, no session.
    idp.set_user(NextUser {
        sub: "sub-bob".into(),
        email: "bob@northwind.example".into(),
        name: Some("Bob".into()),
        email_verified: Some(true),
        sid: Some("sid-bob-noapp".into()),
        apps: Some(vec!["payvy".into()]),
    });
    let (_, bob_loc, bob_sess) = drive_suite_browser_flow(&app, "/auth/suite/start", None).await;
    assert_eq!(bob_loc, "/sign-in?suite_error=app_not_enabled");
    assert!(bob_sess.is_none());

    // 2. Direct per-person `check_and_enforce_membership` for Bob returns AppNotEnabled.
    let chk =
        payvy_server::suite_auth::check_and_enforce_membership(&state, org, dir_org_id, "sub-bob")
            .await;
    assert_eq!(
        chk,
        Err(payvy_server::suite_auth::MembershipCheckError::AppNotEnabled)
    );

    // Alice's session, person API key, and MCP connection are completely UNTOUCHED!
    assert!(
        state
            .store
            .session(&payvy_server::hash_key(&alice_sess), now)
            .await
            .unwrap()
            .is_some(),
        "Alice's session must survive Bob's per-person app_not_enabled"
    );
    assert!(
        state
            .store
            .actor_for_key_hash(&payvy_server::hash_key(&alice_key))
            .await
            .unwrap()
            .is_some(),
        "Alice's person API key must survive Bob's per-person app_not_enabled"
    );
    assert!(
        state
            .store
            .actor_for_access_token_hash(&payvy_server::hash_key(&alice_mcp), now)
            .await
            .unwrap()
            .is_some(),
        "Alice's MCP connection must survive Bob's per-person app_not_enabled"
    );

    // 3. Signed `app.disabled` webhook for the organisation DOES revoke company access.
    let body = serde_json::to_vec(&json!({
        "id": "evt-app-disabled-1",
        "type": "app.disabled",
        "organisation_id": dir_org_id
    }))
    .unwrap();
    let ts = now.timestamp();
    let sig = directory_webhook::sign(WEBHOOK_SECRET.as_bytes(), ts, &body);
    let wh_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/webhooks/directory")
                .header("X-Webhook-Timestamp", ts.to_string())
                .header("X-Webhook-Signature", sig)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(wh_res.status(), StatusCode::OK);
    assert!(
        state
            .store
            .session(&payvy_server::hash_key(&alice_sess), now)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        state
            .store
            .actor_for_key_hash(&payvy_server::hash_key(&alice_key))
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        state
            .store
            .actor_for_access_token_hash(&payvy_server::hash_key(&alice_mcp), now)
            .await
            .unwrap()
            .is_none()
    );

    db.drop().await;
}

/// Minor #5: leaving (removing a person) clears their subject binding so
/// leave -> re-add -> sign in works instead of locking them out.
#[tokio::test]
async fn leave_readd_and_sign_in_succeeds() {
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
        &["approver"],
    )
    .await;
    link_existing_company(&state, org, "alice", "sub-alice", dir_org_id).await;

    // 1. Bob signs in (binds `sub-bob` to Bob's first person row).
    idp.set_user(NextUser {
        sub: "sub-bob".into(),
        email: "bob@northwind.example".into(),
        name: Some("Bob".into()),
        email_verified: Some(true),
        sid: Some("sid-bob-1".into()),
        apps: Some(vec!["payvy".into()]),
    });
    let (_, loc1, sess1) = drive_suite_browser_flow(&app, "/auth/suite/start", None).await;
    assert_eq!(loc1, "/");
    assert!(sess1.is_some());

    // 2. Bob leaves via signed `member.left` webhook.
    dir.remove_member(dir_org_id, "sub-bob");
    let body = serde_json::to_vec(&json!({
        "id": "evt-bob-left-rejoin",
        "type": "member.left",
        "organisation_id": dir_org_id,
        "sub": "sub-bob"
    }))
    .unwrap();
    let ts = now.timestamp();
    let sig = directory_webhook::sign(WEBHOOK_SECRET.as_bytes(), ts, &body);
    let wh_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/webhooks/directory")
                .header("X-Webhook-Timestamp", ts.to_string())
                .header("X-Webhook-Signature", sig)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(wh_res.status(), StatusCode::OK);

    // 3. Bob rejoins the directory and is re-added in Payvy (`person.add`).
    dir.add_member(
        dir_org_id,
        "sub-bob",
        "Bob",
        "bob@northwind.example",
        DirectoryRole::Member,
        now,
    );
    commit(
        &state,
        &Actor::person(org, "alice"),
        "person.add",
        json!({
            "email": "bob@northwind.example",
            "name": "Bob",
            "actor": "bob",
            "roles": ["approver"]
        }),
    )
    .await
    .unwrap();

    // 4. Bob signs in again through the real OIDC callback -> succeeds!
    idp.set_user(NextUser {
        sub: "sub-bob".into(),
        email: "bob@northwind.example".into(),
        name: Some("Bob".into()),
        email_verified: Some(true),
        sid: Some("sid-bob-2".into()),
        apps: Some(vec!["payvy".into()]),
    });
    let (_, loc2, sess2) = drive_suite_browser_flow(&app, "/auth/suite/start", None).await;
    assert_eq!(loc2, "/");
    assert!(sess2.is_some(), "rejoined person must be able to sign in");

    db.drop().await;
}

/// Minor #6: `intent=link` callback attaches `suite_sub` through the real HTTP
/// callback path (not `with_suite_sub`) and enforces the same changed-sub check.
#[tokio::test]
async fn intent_link_callback_enforces_binding_rules_without_with_suite_sub() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let idp = FakeSuiteIdp::start(db.clock.clone()).await;
    let dir = Arc::new(FakeOrganisationDirectory::new());
    let (state, mailer) = with_suite_stack(db.state.clone(), &idp, dir.clone());
    let app = payvy_server::router(state.clone());

    let org = payvy_store::DEFAULT_ORG;
    let dir_org_id = Uuid::new_v4();
    let now = *db.clock.lock().unwrap();
    dir.add_org(dir_org_id, "Northwind", true);
    dir.add_member(
        dir_org_id,
        "sub-alice-real",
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

    // Helper: sign Alice in via an emailed link to get a real session cookie.
    let sign_in_by_email_link = || {
        let app = app.clone();
        let mailer = mailer.clone();
        async move {
            let before = mailer.lock().unwrap().len();
            let ask = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/auth/link")
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(
                            serde_json::to_vec(&json!({
                                "email": "alice@northwind.example",
                                "by_link": true
                            }))
                            .unwrap(),
                        ))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(ask.status(), StatusCode::ACCEPTED);
            for _ in 0..20 {
                if mailer.lock().unwrap().len() > before {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            let body = {
                let sent = mailer.lock().unwrap();
                assert!(sent.len() > before);
                sent.last().unwrap().text.clone()
            };
            let token = body
                .split("#token=")
                .nth(1)
                .unwrap()
                .split_whitespace()
                .next()
                .unwrap()
                .to_owned();
            let open = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/auth/session")
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(
                            serde_json::to_vec(&json!({ "token": token })).unwrap(),
                        ))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(open.status(), StatusCode::OK);
            extract_cookie(&open, "payvy_session").unwrap()
        }
    };

    // 1. Alice starts from an emailed-link session, runs `/auth/suite/start?intent=link`
    //    through the real OIDC callback, and links the company via HTTP (no `with_suite_sub`).
    let alice_sess = sign_in_by_email_link().await;
    idp.set_user(NextUser {
        sub: "sub-alice-real".into(),
        email: "alice@northwind.example".into(),
        name: Some("Alice".into()),
        email_verified: Some(true),
        sid: Some("sid-link-1".into()),
        apps: Some(vec!["payvy".into()]),
    });
    let (status, loc, _) = drive_suite_browser_flow(
        &app,
        "/auth/suite/start?intent=link&return_to=%2Fsettings%2Fshared-sign-in",
        Some(&alice_sess),
    )
    .await;
    assert_eq!(status, StatusCode::FOUND);
    assert_eq!(loc, "/settings/shared-sign-in");

    // Preview + commit `suite.link` using ONLY the browser session cookie.
    let preview_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/commands/suite.link")
                .header(header::COOKIE, format!("payvy_session={alice_sess}"))
                .header(CLIENT_HEADER, "web")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "mode": "preview",
                        "input": { "directory_organisation_id": dir_org_id }
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(preview_res.status(), StatusCode::OK);
    let preview_json = read_json(preview_res).await;
    let confirm_token = preview_json["confirm_token"].as_str().unwrap().to_owned();

    let commit_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/commands/suite.link")
                .header(header::COOKIE, format!("payvy_session={alice_sess}"))
                .header(CLIENT_HEADER, "web")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "mode": "commit",
                        "confirm_token": confirm_token,
                        "input": { "directory_organisation_id": dir_org_id }
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(commit_res.status(), StatusCode::OK);

    // 2. Break-glass disable so Alice can open a fresh email-link session, then
    //    attempt `intent=link` with a CHANGED `sub` for the same email -> REFUSED!
    payvy_server::operator::run(
        &state,
        "suite.disable",
        json!({ "org_id": org, "reason": "test" }),
        Mode::Commit {
            confirm_token: None,
        },
    )
    .await
    .unwrap();
    let break_glass_sess = sign_in_by_email_link().await;
    idp.set_user(NextUser {
        sub: "sub-alice-CHANGED".into(),
        email: "alice@northwind.example".into(),
        name: Some("Alice".into()),
        email_verified: Some(true),
        sid: Some("sid-link-changed".into()),
        apps: Some(vec!["payvy".into()]),
    });
    let (status2, loc2, _) = drive_suite_browser_flow(
        &app,
        "/auth/suite/start?intent=link&return_to=%2Fsettings%2Fshared-sign-in",
        Some(&break_glass_sess),
    )
    .await;
    assert_eq!(status2, StatusCode::FOUND);
    assert_eq!(
        loc2, "/sign-in?suite_error=account",
        "intent=link must refuse a changed sub"
    );
    let sess_row = state
        .store
        .session(&payvy_server::hash_key(&break_glass_sess), now)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        sess_row.suite_sub, None,
        "changed sub must not be attached to the session"
    );

    db.drop().await;
}

/// Minor #7: `/auth/suite/create-company` runs through the person-only command
/// registry (`suite.create_company`) with events, and choice tickets are
/// consumed atomically BEFORE work so one ticket can never make two companies
/// or two sessions.
#[tokio::test]
async fn choice_ticket_atomic_and_create_company_goes_through_command() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let idp = FakeSuiteIdp::start(db.clock.clone()).await;
    let dir = Arc::new(FakeOrganisationDirectory::new());
    let (state, _) = with_suite_stack(db.state.clone(), &idp, dir.clone());
    let app = payvy_server::router(state.clone());

    let now = *db.clock.lock().unwrap();
    let dir_org_new = Uuid::new_v4();
    dir.add_org(dir_org_new, "Brand New Co", true);
    dir.add_member(
        dir_org_new,
        "sub-owner-new",
        "Dana Owner",
        "dana@brandnew.example",
        DirectoryRole::Owner,
        now,
    );

    // 1. Agent actor cannot invoke `run_suite_create_company` (`person_only`).
    let agent_actor = Actor::agent(Uuid::nil(), "agent-bot").with_suite_sub("sub-owner-new");
    let agent_err = payvy_server::commands::run_suite_create_company(
        &state,
        &agent_actor,
        "dana@brandnew.example",
        Some("Dana Owner"),
        json!({ "directory_organisation_id": dir_org_new }),
    )
    .await
    .unwrap_err();
    assert!(matches!(
        agent_err,
        CommandError::PersonOnly("suite.create_company")
    ));

    // 2. Owner signs in -> gets single-use choice ticket for creating the company.
    idp.set_user(NextUser {
        sub: "sub-owner-new".into(),
        email: "dana@brandnew.example".into(),
        name: Some("Dana Owner".into()),
        email_verified: Some(true),
        sid: Some("sid-dana-1".into()),
        apps: Some(vec!["payvy".into()]),
    });
    let (_, loc, _) = drive_suite_browser_flow(&app, "/auth/suite/start", None).await;
    let ticket = loc
        .split("#suite_ticket=")
        .nth(1)
        .expect("choice ticket in fragment")
        .to_owned();

    // Fire two concurrent `/auth/suite/create-company` requests with the SAME ticket.
    let make_req = || {
        app.clone().oneshot(
            Request::builder()
                .method("POST")
                .uri("/auth/suite/create-company")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "ticket": ticket,
                        "directory_organisation_id": dir_org_new
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
    };
    let (res_a, res_b) = tokio::join!(make_req(), make_req());
    let (res_a, res_b) = (res_a.unwrap(), res_b.unwrap());
    let mut statuses = [res_a.status(), res_b.status()];
    statuses.sort_by_key(|s| s.as_u16());
    assert_eq!(
        statuses,
        [StatusCode::OK, StatusCode::UNAUTHORIZED],
        "exactly one concurrent create-company request may succeed per ticket"
    );

    let ok_res = if res_a.status() == StatusCode::OK {
        res_a
    } else {
        res_b
    };
    let ok_json = read_json(ok_res).await;
    let created_org_id: Uuid = ok_json["organization"]["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();

    // Verify the registered command's events were recorded on the new company.
    let mut tx = state.store.begin(created_org_id).await.unwrap();
    let kinds: Vec<String> = sqlx::query_scalar("SELECT kind FROM events WHERE org_id = $1")
        .bind(created_org_id)
        .fetch_all(&mut *tx)
        .await
        .unwrap();
    tx.rollback().await.unwrap();
    assert!(kinds.contains(&"org.created".to_owned()));
    assert!(kinds.contains(&"person.added".to_owned()));
    assert!(kinds.contains(&"company.suite_linked".to_owned()));

    // 3. Same atomic single-use guarantee on `/auth/suite/choose`: add a second
    //    creatable org so Dana gets a choice ticket, then race two `/auth/suite/choose` calls.
    let dir_org_2 = Uuid::new_v4();
    dir.add_org(dir_org_2, "Second Co", true);
    dir.add_member(
        dir_org_2,
        "sub-owner-new",
        "Dana Owner",
        "dana@brandnew.example",
        DirectoryRole::Owner,
        now,
    );
    let (_, loc2, _) = drive_suite_browser_flow(&app, "/auth/suite/start", None).await;
    let ticket2 = loc2
        .split("#suite_ticket=")
        .nth(1)
        .expect("choice ticket 2")
        .to_owned();
    let make_choose = || {
        app.clone().oneshot(
            Request::builder()
                .method("POST")
                .uri("/auth/suite/choose")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "ticket": ticket2,
                        "org_id": created_org_id
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
    };
    let (c1, c2) = tokio::join!(make_choose(), make_choose());
    let mut choose_statuses = [c1.unwrap().status(), c2.unwrap().status()];
    choose_statuses.sort_by_key(|s| s.as_u16());
    assert_eq!(
        choose_statuses,
        [StatusCode::OK, StatusCode::UNAUTHORIZED],
        "exactly one concurrent choose request may succeed per ticket"
    );

    db.drop().await;
}

/// Minor #8 & #9: upstream directory error codes never leak into command results,
/// directory paths are configurable without private defaults, and upstream
/// sign-out / apps URLs return None when unconfigured.
#[tokio::test]
async fn upstream_error_codes_never_leak_and_custom_paths_work() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let idp = FakeSuiteIdp::start(db.clock.clone()).await;
    let org = payvy_store::DEFAULT_ORG;
    let dir_org_id = Uuid::new_v4();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");
    let fake_http = Router::new().route(
        "/custom-dir/orgs",
        get(|| async {
            (
                StatusCode::FORBIDDEN,
                Json(json!({ "error": "secret_upstream_provider_code_xyz" })),
            )
        }),
    );
    let _srv = tokio::spawn(async move {
        let _ = axum::serve(listener, fake_http).await;
    });

    let custom_paths = DirectoryPaths {
        organisations: "/custom-dir/orgs".into(),
        members: "/custom-dir/orgs/{organisation_id}/people".into(),
        invitations: "/custom-dir/invites".into(),
        seats: "/custom-dir/seats".into(),
    };
    let http_dir = Arc::new(
        HttpOrganisationDirectory::with_paths(&base_url, CLIENT_ID, CLIENT_SECRET, custom_paths)
            .unwrap(),
    );
    let (state, _) = with_suite_stack(db.state.clone(), &idp, http_dir);

    add_person(
        &state,
        org,
        "alice@northwind.example",
        "Alice",
        "alice",
        &["admin"],
    )
    .await;

    let who = Actor::person(org, "alice").with_suite_sub("sub-alice");
    let err = payvy_server::commands::run(
        &state,
        &who,
        "suite.link",
        json!({ "directory_organisation_id": dir_org_id }),
        Mode::Preview,
    )
    .await
    .unwrap_err();
    let msg = err.to_string();
    assert!(
        !msg.contains("secret_upstream_provider_code_xyz"),
        "upstream error code must never leak into command result: {msg}"
    );
    assert_eq!(msg, "the organisation directory refused this request");

    // Verify SuiteConfig has no private fallback defaults for sign-out or apps URL.
    let cfg_default = SuiteConfig::new(&idp.issuer, CLIENT_ID, CLIENT_SECRET, None, None).unwrap();
    assert_eq!(cfg_default.apps_admin_url(), None);
    assert_eq!(cfg_default.upstream_signout_url(APP_URL, None), None);
    let discovered = cfg_default
        .upstream_signout_url(APP_URL, Some(&format!("{}/logout", idp.issuer)))
        .unwrap();
    assert!(discovered.contains("client_id="));
    assert!(discovered.contains("post_logout_redirect_uri="));

    let cfg_custom = SuiteConfig::with_urls(
        &idp.issuer,
        CLIENT_ID,
        CLIENT_SECRET,
        None,
        None,
        Some(&format!("{}/custom-signout", idp.issuer)),
        Some("return_to"),
        Some(&format!("{}/manage-apps", idp.issuer)),
    )
    .unwrap();
    assert_eq!(
        cfg_custom.apps_admin_url(),
        Some(format!("{}/manage-apps", idp.issuer).as_str())
    );
    let custom_out = cfg_custom.upstream_signout_url(APP_URL, None).unwrap();
    assert!(custom_out.starts_with(&format!("{}/custom-signout?", idp.issuer)));
    assert!(custom_out.contains("return_to="));

    db.drop().await;
}

/// Minor #10: directory removal runs the same approver-strand check as
/// `person.remove`: `person.remove` refuses, while a system directory removal
/// completes the revocation and records a `person.removal_stranded_approvals`
/// event naming the stranded bill in the same transaction.
#[tokio::test]
async fn directory_removal_records_stranded_approvals_warning_event() {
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
        &["approver"],
    )
    .await;
    link_existing_company(&state, org, "alice", "sub-alice", dir_org_id).await;

    // Sign Bob in so he is bound.
    idp.set_user(NextUser {
        sub: "sub-bob".into(),
        email: "bob@northwind.example".into(),
        name: Some("Bob".into()),
        email_verified: Some(true),
        sid: Some("sid-bob-strand".into()),
        apps: Some(vec!["payvy".into()]),
    });
    let (_, loc, _) = drive_suite_browser_flow(&app, "/auth/suite/start", None).await;
    assert_eq!(loc, "/");

    // Create a vendor with a workflow that waits specifically on Bob's approval.
    let alice = Actor::person(org, "alice");
    let vendor_id = common::vendor(&state, &alice, "Acme Supplies").await;
    let wf = commit(
        &state,
        &alice,
        "workflow.propose",
        json!({
            "vendor_id": vendor_id,
            "workflow": {
                "steps": [
                    { "id": "bob_signoff", "type": "approve", "approvers": ["bob"], "require": "all" },
                    { "id": "pay", "type": "pay", "release": "manual" }
                ]
            }
        }),
    )
    .await
    .unwrap();
    let proposal_id = wf["result"]["proposal_id"].as_str().unwrap();
    commit(
        &state,
        &alice,
        "workflow.accept",
        json!({ "proposal_id": proposal_id }),
    )
    .await
    .unwrap();
    let bill_id = common::bill(&state, &alice, &vendor_id, "INV-STRAND-99", 25_000).await;

    // 1. Human `person.remove` refuses because Bob is the last eligible approver.
    let err = commit(&state, &alice, "person.remove", json!({ "actor": "bob" }))
        .await
        .unwrap_err();
    assert!(matches!(err, CommandError::Conflict(_)));
    assert!(err.to_string().contains("INV-STRAND-99"));

    // 2. Signed `member.left` webhook completes the revocation AND records
    //    `person.removal_stranded_approvals` naming INV-STRAND-99.
    dir.remove_member(dir_org_id, "sub-bob");
    let body = serde_json::to_vec(&json!({
        "id": "evt-bob-stranded-1",
        "type": "member.left",
        "organisation_id": dir_org_id,
        "sub": "sub-bob"
    }))
    .unwrap();
    let ts = now.timestamp();
    let sig = directory_webhook::sign(WEBHOOK_SECRET.as_bytes(), ts, &body);
    let wh_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/webhooks/directory")
                .header("X-Webhook-Timestamp", ts.to_string())
                .header("X-Webhook-Signature", sig)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(wh_res.status(), StatusCode::OK);

    let mut tx = state.store.begin(org).await.unwrap();
    assert!(
        payvy_store::person_by_actor_in_org(&mut tx, org, "bob")
            .await
            .unwrap()
            .is_none(),
        "Bob must be removed"
    );
    let stranded_events: Vec<Value> = sqlx::query_scalar(
        "SELECT payload FROM events WHERE org_id = $1 AND kind = 'person.removal_stranded_approvals'",
    )
    .bind(org)
    .fetch_all(&mut *tx)
    .await
    .unwrap();
    tx.rollback().await.unwrap();
    assert_eq!(stranded_events.len(), 1);
    assert_eq!(stranded_events[0]["actor"], "bob");
    assert_eq!(stranded_events[0]["bills"][0]["bill_id"], bill_id);
    assert_eq!(
        stranded_events[0]["bills"][0]["invoice_number"],
        "INV-STRAND-99"
    );
    assert_eq!(stranded_events[0]["bills"][0]["step_id"], "bob_signoff");

    db.drop().await;
}

/// Review #1: `suite.link` preview lists every unbound non-matching company
/// person by name and email (excluding Vendor owner-only outside parties),
/// commit requires explicit acknowledgement bound into the confirm token,
/// Vendor owner-only people are untouched by linking & reconciliation, and
/// unbound alias people are suspended (credentials & agent connections revoked)
/// rather than deleted (keeping their roles and shown as "Not in the
/// organisation" until they bind or an Admin removes them).
#[tokio::test]
async fn link_preview_ack_vendor_owner_untouched_and_alias_suspended() {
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
        &["approver"],
    )
    .await;
    // Carol's Payvy email is an alias that does not match any directory member.
    add_person(
        &state,
        org,
        "carol+ap@northwind.example",
        "Carol Alias",
        "carol",
        &["ap_clerk", "approver"],
    )
    .await;
    // Dan is Vendor owner-only (an outside party, see #289).
    add_person(
        &state,
        org,
        "dan@outside-vendor.example",
        "Dan Vendor",
        "dan",
        &["vendor_owner"],
    )
    .await;

    let (carol_key, carol_mcp) = create_person_key_and_mcp_connection(&state, org, "carol").await;
    let (dan_key, _) = create_person_key_and_mcp_connection(&state, org, "dan").await;

    // Create active emailed-link sessions for both Carol and Dan before linking.
    let carol_sess_tok = "carol-link-sess-token";
    let dan_sess_tok = "dan-link-sess-token";
    {
        let mut tx = state.store.begin(org).await.unwrap();
        let carol_p = payvy_store::person_by_actor_in_org(&mut tx, org, "carol")
            .await
            .unwrap()
            .unwrap();
        let dan_p = payvy_store::person_by_actor_in_org(&mut tx, org, "dan")
            .await
            .unwrap()
            .unwrap();
        for (tok, pid) in [(carol_sess_tok, carol_p.id), (dan_sess_tok, dan_p.id)] {
            sqlx::query(
                "INSERT INTO sessions (token_hash, person_id, created_at, expires_at, auth_method)
                 VALUES ($1, $2, $3, $4, 'link')",
            )
            .bind(payvy_server::hash_key(tok))
            .bind(pid)
            .bind(now)
            .bind(now + Duration::days(7))
            .execute(&mut *tx)
            .await
            .unwrap();
        }
        tx.commit().await.unwrap();
    }

    let alice = Actor::person(org, "alice").with_suite_sub("sub-alice");

    // 1. Preview `suite.link`: lists ONLY Carol by name and email (not Alice,
    //    not matched Bob, and NOT Vendor owner-only Dan).
    let prev1 = payvy_server::commands::run(
        &state,
        &alice,
        "suite.link",
        json!({ "directory_organisation_id": dir_org_id }),
        Mode::Preview,
    )
    .await
    .unwrap();
    let losing = prev1["result"]["people_losing_access"].as_array().unwrap();
    assert_eq!(losing.len(), 1, "only Carol should be listed: {losing:?}");
    assert_eq!(losing[0]["name"], "Carol Alias");
    assert_eq!(losing[0]["email"], "carol+ap@northwind.example");
    assert_eq!(prev1["result"]["requires_acknowledgement"], true);
    let unacked_token = prev1["confirm_token"].as_str().unwrap().to_owned();

    // 2. Committing without acknowledgement is refused.
    let err_no_ack = payvy_server::commands::run(
        &state,
        &alice,
        "suite.link",
        json!({ "directory_organisation_id": dir_org_id }),
        Mode::Commit {
            confirm_token: Some(unacked_token.clone()),
        },
    )
    .await
    .unwrap_err();
    assert!(matches!(err_no_ack, CommandError::Conflict(_)));

    // 3. Reusing the unacknowledged preview's confirm token with acknowledgement
    //    added is refused (`BadToken` — acknowledgement is bound into the token).
    let err_mismatched_tok = payvy_server::commands::run(
        &state,
        &alice,
        "suite.link",
        json!({
            "directory_organisation_id": dir_org_id,
            "acknowledge_unmatched_emails": ["carol+ap@northwind.example"],
        }),
        Mode::Commit {
            confirm_token: Some(unacked_token),
        },
    )
    .await
    .unwrap_err();
    assert!(matches!(err_mismatched_tok, CommandError::BadToken(_)));

    // 4. Preview + commit with explicit acknowledgement bound into the token
    //    (case-insensitive canonicalization) succeeds.
    let prev2 = payvy_server::commands::run(
        &state,
        &alice,
        "suite.link",
        json!({
            "directory_organisation_id": dir_org_id,
            "acknowledge_unmatched_emails": ["CAROL+AP@Northwind.Example"],
        }),
        Mode::Preview,
    )
    .await
    .unwrap();
    assert_eq!(prev2["result"]["requires_acknowledgement"], false);
    let acked_token = prev2["confirm_token"].as_str().unwrap().to_owned();
    let linked = payvy_server::commands::run(
        &state,
        &alice,
        "suite.link",
        json!({
            "directory_organisation_id": dir_org_id,
            "acknowledge_unmatched_emails": ["carol+ap@northwind.example"],
        }),
        Mode::Commit {
            confirm_token: Some(acked_token),
        },
    )
    .await
    .unwrap();
    assert_eq!(linked["result"]["suspended_count"], 1);

    // 5. IMMEDIATELY after `suite.link` commits (before any hourly reconciliation
    //    pass), acknowledged Carol is suspended: her session, person API key,
    //    and approved MCP agent connection fail at once, her roles are kept,
    //    and she shows as `not_in_organisation`. Vendor owner-only Dan stays
    //    completely untouched.
    assert!(
        state
            .store
            .session(&payvy_server::hash_key(carol_sess_tok), now)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        state
            .store
            .actor_for_key_hash(&payvy_server::hash_key(&carol_key))
            .await
            .unwrap()
            .is_none(),
        "acknowledged person's API key must fail immediately on suite.link commit"
    );
    let carol_mcp_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/mcp")
                .header(header::AUTHORIZATION, format!("Bearer {carol_mcp}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    r#"{"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        carol_mcp_res.status(),
        StatusCode::UNAUTHORIZED,
        "acknowledged person's MCP connection must fail immediately on suite.link commit"
    );

    // Dan's person API key and session are STILL active.
    assert!(
        state
            .store
            .actor_for_key_hash(&payvy_server::hash_key(&dan_key))
            .await
            .unwrap()
            .is_some(),
        "Vendor owner-only person API key must stay untouched"
    );
    assert!(
        state
            .store
            .session(&payvy_server::hash_key(dan_sess_tok), now)
            .await
            .unwrap()
            .is_some(),
        "Vendor owner-only session must stay untouched on link"
    );

    // Carol keeps her roles and shows as `not_in_organisation`; Dan is untouched.
    let listed = commit(&state, &alice, "person.list", json!({}))
        .await
        .unwrap();
    let people = listed["result"]["people"].as_array().unwrap();
    let carol_row = people.iter().find(|p| p["actor"] == "carol").unwrap();
    assert_eq!(carol_row["directory_status"], "not_in_organisation");
    assert_eq!(carol_row["roles"], json!(["ap_clerk", "approver"]));
    let dan_row = people.iter().find(|p| p["actor"] == "dan").unwrap();
    assert!(dan_row.get("directory_status").is_none());
    assert_eq!(dan_row["roles"], json!(["vendor_owner"]));

    // Hourly reconciliation after linking sees Carol is already suspended and
    // does NOT duplicate `person.directory_suspended` or touch Dan.
    let rep1 = directory_worker::tick(&state).await.unwrap();
    assert_eq!(rep1.companies_checked, 1);
    assert_eq!(rep1.people_removed, 0);
    assert_eq!(rep1.people_suspended, 0);
    {
        let mut tx = state.store.begin(org).await.unwrap();
        let susp_count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM events WHERE org_id = $1 AND kind = 'person.directory_suspended'",
        )
        .bind(org)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
        let removed_count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM events WHERE org_id = $1 AND kind = 'person.removed'",
        )
        .bind(org)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
        tx.rollback().await.unwrap();
        assert_eq!(susp_count, 1);
        assert_eq!(removed_count, 0);
    }

    // 6. Once Carol is added to the directory with matching email and binds via
    //    shared sign-in, her suspension clears and her roles are still intact.
    dir.add_member(
        dir_org_id,
        "sub-carol",
        "Carol Alias",
        "carol+ap@northwind.example",
        DirectoryRole::Member,
        now,
    );
    idp.set_user(NextUser {
        sub: "sub-carol".to_owned(),
        email: "carol+ap@northwind.example".to_owned(),
        email_verified: Some(true),
        name: Some("Carol Alias".to_owned()),
        sid: Some("sid-carol".to_owned()),
        apps: Some(vec!["payvy".to_owned()]),
    });
    let (_, _, carol_cookie) = drive_suite_browser_flow(&app, "/auth/suite/start", None).await;
    assert!(carol_cookie.is_some());
    let listed_after = commit(&state, &alice, "person.list", json!({}))
        .await
        .unwrap();
    let carol_after = listed_after["result"]["people"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["actor"] == "carol")
        .unwrap();
    assert!(carol_after.get("directory_status").is_none());
    assert_eq!(carol_after["roles"], json!(["ap_clerk", "approver"]));

    db.drop().await;
}

/// Review #2 & #5: last-Admin protection lives in `remove_person_in_cx` for
/// every directory-driven removal (webhook, sign-in re-check, reconciliation),
/// records `directory.reconcile_skipped_last_admin` once per state change (not
/// every hour), and surfaces it to Admins in Waiting on you (`inbox.get`).
#[tokio::test]
async fn webhook_and_recheck_protect_last_admin_once_per_state_change_and_surface_in_inbox() {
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
        "Alice Admin",
        "alice@northwind.example",
        DirectoryRole::Owner,
        now,
    );
    dir.add_member(
        dir_org_id,
        "sub-bob",
        "Bob Clerk",
        "bob@northwind.example",
        DirectoryRole::Member,
        now,
    );

    add_person(
        &state,
        org,
        "alice@northwind.example",
        "Alice Admin",
        "alice",
        &["admin"],
    )
    .await;
    add_person(
        &state,
        org,
        "bob@northwind.example",
        "Bob Clerk",
        "bob",
        &["ap_clerk"],
    )
    .await;
    link_existing_company(&state, org, "alice", "sub-alice", dir_org_id).await;

    // 1. Signed `member.left` webhook for the LAST Admin (Alice): skipped,
    //    one event recorded, surfaced in Waiting on you for Admins only.
    dir.remove_member(dir_org_id, "sub-alice");
    let wh = send_webhook(
        &app,
        WEBHOOK_SECRET.as_bytes(),
        now.timestamp(),
        &json!({
            "id": "evt-last-admin-left-1",
            "type": "member.left",
            "organisation_id": dir_org_id,
            "sub": "sub-alice",
        }),
    )
    .await;
    assert_eq!(wh.status(), StatusCode::OK);

    {
        let mut tx = state.store.begin(org).await.unwrap();
        let admins = payvy_store::sign_in_admins(&mut tx, org).await.unwrap();
        assert_eq!(admins, vec!["alice"]);
        let count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM events WHERE org_id = $1 AND kind = 'directory.reconcile_skipped_last_admin'",
        )
        .bind(org)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
        tx.rollback().await.unwrap();
        assert_eq!(count, 1);
    }

    // Surfaced in `inbox.get` ("Waiting on you") for Admin Alice, hidden from AP clerk Bob.
    let alice_inbox = commit(&state, &Actor::person(org, "alice"), "inbox.get", json!({}))
        .await
        .unwrap();
    let notices = alice_inbox["result"]["directory_notices"]
        .as_array()
        .unwrap();
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0]["kind"], "last_admin_removal_blocked");
    assert_eq!(notices[0]["subject_key"], "alice");
    assert!(alice_inbox["result"]["count"].as_u64().unwrap() >= 1);

    let bob_inbox = commit(&state, &Actor::person(org, "bob"), "inbox.get", json!({}))
        .await
        .unwrap();
    assert!(
        bob_inbox["result"]["directory_notices"]
            .as_array()
            .unwrap()
            .is_empty()
    );

    // 2. Sign-in membership re-check also protects the last Admin and does NOT
    //    duplicate the event.
    let recheck = payvy_server::suite_auth::check_and_enforce_membership(
        &state,
        org,
        dir_org_id,
        "sub-alice",
    )
    .await;
    assert_eq!(
        recheck,
        Err(payvy_server::suite_auth::MembershipCheckError::NotMember)
    );

    // 3. Two consecutive hourly reconciliation passes also skip Alice and do
    //    NOT emit additional `directory.reconcile_skipped_last_admin` events.
    let r1 = directory_worker::tick(&state).await.unwrap();
    let r2 = directory_worker::tick(&state).await.unwrap();
    assert_eq!(r1.last_admins_skipped, 1);
    assert_eq!(r2.last_admins_skipped, 1);
    {
        let mut tx = state.store.begin(org).await.unwrap();
        assert_eq!(
            payvy_store::sign_in_admins(&mut tx, org).await.unwrap(),
            vec!["alice"]
        );
        let count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM events WHERE org_id = $1 AND kind = 'directory.reconcile_skipped_last_admin'",
        )
        .bind(org)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
        tx.rollback().await.unwrap();
        assert_eq!(count, 1, "event must be recorded once per state change");
    }

    // 4. Alice returns to the directory -> reconciliation clears the notice;
    //    if Alice leaves again later, a NEW state-change event is recorded (count == 2).
    dir.add_member(
        dir_org_id,
        "sub-alice",
        "Alice Admin",
        "alice@northwind.example",
        DirectoryRole::Owner,
        now,
    );
    directory_worker::tick(&state).await.unwrap();
    let inbox_cleared = commit(&state, &Actor::person(org, "alice"), "inbox.get", json!({}))
        .await
        .unwrap();
    assert!(
        inbox_cleared["result"]["directory_notices"]
            .as_array()
            .unwrap()
            .is_empty()
    );

    dir.remove_member(dir_org_id, "sub-alice");
    directory_worker::tick(&state).await.unwrap();
    {
        let mut tx = state.store.begin(org).await.unwrap();
        let count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM events WHERE org_id = $1 AND kind = 'directory.reconcile_skipped_last_admin'",
        )
        .bind(org)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
        tx.rollback().await.unwrap();
        assert_eq!(count, 2, "new state change must record a new event");
    }

    // 5. Promote Bob to Admin -> notice clears, and next reconciliation removes Alice.
    commit(
        &state,
        &Actor::person(org, "alice"),
        "person.set_roles",
        json!({ "actor": "bob", "roles": ["admin"] }),
    )
    .await
    .unwrap();
    let r3 = directory_worker::tick(&state).await.unwrap();
    assert_eq!(r3.people_removed, 1);
    {
        let mut tx = state.store.begin(org).await.unwrap();
        assert_eq!(
            payvy_store::sign_in_admins(&mut tx, org).await.unwrap(),
            vec!["bob"]
        );
        tx.rollback().await.unwrap();
    }

    db.drop().await;
}

/// Review #3 & #5: proportional guard (`max(2, 20% of bound people)`) stops a
/// truncated member list from removing anyone, records
/// `directory.reconcile_guard_triggered` once per state change, surfaces it to
/// Admins in Waiting on you, and clears once healthy; paging failures (missing
/// `next_cursor` mid-list, page-2 error, cursor loop) abort the whole pass for
/// that company without removing anyone.
#[tokio::test]
async fn reconciliation_proportional_guard_and_paging_failures_remove_no_one() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let idp = FakeSuiteIdp::start(db.clock.clone()).await;
    let org = payvy_store::DEFAULT_ORG;
    let dir_org_id = Uuid::new_v4();
    let now = *db.clock.lock().unwrap();

    #[derive(Clone)]
    enum PageMode {
        Full,
        TruncatedTwoOfFive,
        MissingNextCursorMidList,
        SecondPageError,
        CursorLoop,
        ThreeOfFive,
    }

    let mode: Arc<Mutex<PageMode>> = Arc::new(Mutex::new(PageMode::Full));
    let mode_ref = mode.clone();
    let all_members = vec![
        json!({ "sub": "sub-alice", "name": "Alice", "email": "alice@northwind.example", "role": "owner", "joined_at": now }),
        json!({ "sub": "sub-bob", "name": "Bob", "email": "bob@northwind.example", "role": "member", "joined_at": now }),
        json!({ "sub": "sub-carol", "name": "Carol", "email": "carol@northwind.example", "role": "member", "joined_at": now }),
        json!({ "sub": "sub-dan", "name": "Dan", "email": "dan@northwind.example", "role": "member", "joined_at": now }),
        json!({ "sub": "sub-eve", "name": "Eve", "email": "eve@northwind.example", "role": "member", "joined_at": now }),
    ];
    let members_ref = all_members.clone();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}");
    let fake_http = Router::new()
        .route(
            "/organisations",
            get(move || async move {
                Json(json!({
                    "organisations": [{
                        "organisation_id": dir_org_id,
                        "name": "Northwind",
                        "role": "owner",
                        "app_enabled": true
                    }]
                }))
            }),
        )
        .route(
            "/organisations/{id}/members",
            get(
                move |axum::extract::Query(q): axum::extract::Query<
                    std::collections::HashMap<String, String>,
                >| {
                    let m = mode_ref.lock().unwrap().clone();
                    let list = members_ref.clone();
                    async move {
                        let cursor = q.get("cursor").map(String::as_str);
                        match m {
                            PageMode::Full => match cursor {
                                None => (
                                    StatusCode::OK,
                                    Json(json!({
                                        "organisation_id": dir_org_id,
                                        "members": &list[0..3],
                                        "next_cursor": "p2"
                                    })),
                                ),
                                Some("p2") => (
                                    StatusCode::OK,
                                    Json(json!({
                                        "organisation_id": dir_org_id,
                                        "members": &list[3..5],
                                        "next_cursor": null
                                    })),
                                ),
                                _ => (
                                    StatusCode::BAD_REQUEST,
                                    Json(json!({ "error": "bad_cursor" })),
                                ),
                            },
                            PageMode::TruncatedTwoOfFive => (
                                StatusCode::OK,
                                Json(json!({
                                    "organisation_id": dir_org_id,
                                    "members": &list[0..2],
                                    "next_cursor": null
                                })),
                            ),
                            PageMode::MissingNextCursorMidList => (
                                StatusCode::OK,
                                Json(json!({
                                    "organisation_id": dir_org_id,
                                    "members": &list[0..3],
                                    "has_more": true,
                                    "next_cursor": null
                                })),
                            ),
                            PageMode::SecondPageError => match cursor {
                                None => (
                                    StatusCode::OK,
                                    Json(json!({
                                        "organisation_id": dir_org_id,
                                        "members": &list[0..3],
                                        "next_cursor": "p2"
                                    })),
                                ),
                                Some(_) => (
                                    StatusCode::INTERNAL_SERVER_ERROR,
                                    Json(json!({ "error": "boom" })),
                                ),
                            },
                            PageMode::CursorLoop => (
                                StatusCode::OK,
                                Json(json!({
                                    "organisation_id": dir_org_id,
                                    "members": &list[0..3],
                                    "next_cursor": "same-cursor"
                                })),
                            ),
                            PageMode::ThreeOfFive => (
                                StatusCode::OK,
                                Json(json!({
                                    "organisation_id": dir_org_id,
                                    "members": &list[0..3],
                                    "next_cursor": null
                                })),
                            ),
                        }
                    }
                },
            ),
        );
    let _srv = tokio::spawn(async move {
        let _ = axum::serve(listener, fake_http).await;
    });

    let http_dir =
        Arc::new(HttpOrganisationDirectory::new(&base_url, CLIENT_ID, CLIENT_SECRET).unwrap());
    let (state, _) = with_suite_stack(db.state.clone(), &idp, http_dir);

    for (actor, email, name, role) in [
        ("alice", "alice@northwind.example", "Alice", "admin"),
        ("bob", "bob@northwind.example", "Bob", "approver"),
        ("carol", "carol@northwind.example", "Carol", "approver"),
        ("dan", "dan@northwind.example", "Dan", "approver"),
        ("eve", "eve@northwind.example", "Eve", "approver"),
    ] {
        add_person(&state, org, email, name, actor, &[role]).await;
    }
    link_existing_company(&state, org, "alice", "sub-alice", dir_org_id).await;
    // Bind all 5 people.
    {
        let mut tx = state.store.begin(org).await.unwrap();
        for (actor, sub) in [
            ("bob", "sub-bob"),
            ("carol", "sub-carol"),
            ("dan", "sub-dan"),
            ("eve", "sub-eve"),
        ] {
            let p = payvy_store::person_by_actor_in_org(&mut tx, org, actor)
                .await
                .unwrap()
                .unwrap();
            payvy_store::suite::check_or_bind_subject(&mut tx, org, &idp.issuer, p.id, sub, now)
                .await
                .unwrap();
        }
        tx.commit().await.unwrap();
    }

    // 1. Truncated list (2 of 5 returned -> would remove 3 > max(2, 20% of 5 = 1)):
    //    removes NO ONE, records one event, surfaces in Waiting on you for Admins.
    *mode.lock().unwrap() = PageMode::TruncatedTwoOfFive;
    let r1 = directory_worker::tick(&state).await.unwrap();
    assert_eq!(r1.companies_skipped_on_guard, 1);
    assert_eq!(r1.people_removed, 0);

    // Second pass in the same state does NOT emit a second guard event.
    let r2 = directory_worker::tick(&state).await.unwrap();
    assert_eq!(r2.companies_skipped_on_guard, 1);
    assert_eq!(r2.people_removed, 0);

    {
        let mut tx = state.store.begin(org).await.unwrap();
        assert_eq!(payvy_store::people(&mut tx, org).await.unwrap().len(), 5);
        let guard_events: Vec<Value> = sqlx::query_scalar(
            "SELECT payload FROM events WHERE org_id = $1 AND kind = 'directory.reconcile_guard_triggered'",
        )
        .bind(org)
        .fetch_all(&mut *tx)
        .await
        .unwrap();
        tx.rollback().await.unwrap();
        assert_eq!(guard_events.len(), 1);
        assert_eq!(guard_events[0]["reason"], "removal_threshold_exceeded");
        assert_eq!(guard_events[0]["would_remove"], 3);
        assert_eq!(guard_events[0]["bound_people"], 5);
        assert_eq!(guard_events[0]["threshold"], 2);
    }

    let inbox = commit(&state, &Actor::person(org, "alice"), "inbox.get", json!({}))
        .await
        .unwrap();
    let notices = inbox["result"]["directory_notices"].as_array().unwrap();
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0]["kind"], "reconcile_guard_triggered");

    // 2. Paging failures: missing `next_cursor` when `has_more: true`, page-2 HTTP
    //    error, and cursor loop ALL abort the whole pass without removing anyone.
    for bad_mode in [
        PageMode::MissingNextCursorMidList,
        PageMode::SecondPageError,
        PageMode::CursorLoop,
    ] {
        *mode.lock().unwrap() = bad_mode;
        let rep = directory_worker::tick(&state).await.unwrap();
        assert_eq!(rep.companies_skipped_on_error, 1);
        assert_eq!(rep.people_removed, 0);
        let mut tx = state.store.begin(org).await.unwrap();
        assert_eq!(payvy_store::people(&mut tx, org).await.unwrap().len(), 5);
        tx.rollback().await.unwrap();
    }

    // 3. Full member list returns across 2 pages -> clears the guard notice.
    *mode.lock().unwrap() = PageMode::Full;
    let r_ok = directory_worker::tick(&state).await.unwrap();
    assert_eq!(r_ok.companies_checked, 1);
    assert_eq!(r_ok.people_removed, 0);
    let inbox_ok = commit(&state, &Actor::person(org, "alice"), "inbox.get", json!({}))
        .await
        .unwrap();
    assert!(
        inbox_ok["result"]["directory_notices"]
            .as_array()
            .unwrap()
            .is_empty()
    );

    // 4. Within threshold (2 of 5 left -> 2 <= max(2, 1)): removes those 2 cleanly.
    *mode.lock().unwrap() = PageMode::ThreeOfFive;
    let r_two = directory_worker::tick(&state).await.unwrap();
    assert_eq!(r_two.companies_checked, 1);
    assert_eq!(r_two.people_removed, 2);
    {
        let mut tx = state.store.begin(org).await.unwrap();
        assert_eq!(payvy_store::people(&mut tx, org).await.unwrap().len(), 3);
        tx.rollback().await.unwrap();
    }

    db.drop().await;
}

/// Review #4: `member.left` webhook matches unbound people by verified email
/// with the same rules as (1): revokes their person API keys, sessions, and
/// approved MCP agent connections while keeping their roles and marking them
/// suspended ("Not in the organisation"); ignores `email_verified: false` and
/// leaves Vendor owner-only people untouched.
#[tokio::test]
async fn webhook_member_left_revokes_unbound_person_and_skips_vendor_owner() {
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
        &["approver"],
    )
    .await;
    add_person(
        &state,
        org,
        "dan@outside.example",
        "Dan Vendor",
        "dan",
        &["vendor_owner"],
    )
    .await;

    let (bob_key, bob_mcp) = create_person_key_and_mcp_connection(&state, org, "bob").await;
    let (dan_key, _) = create_person_key_and_mcp_connection(&state, org, "dan").await;
    link_existing_company(&state, org, "alice", "sub-alice", dir_org_id).await;

    // 1. Unverified (`email_verified: false`) OR absent `email_verified` in
    //    `member.left` webhook is ignored (as at sign-in).
    for (evt_id, extra) in [
        (
            "evt-bob-unverified-false",
            json!({ "email_verified": false }),
        ),
        ("evt-bob-unverified-absent", json!({})),
    ] {
        let mut payload = json!({
            "id": evt_id,
            "type": "member.left",
            "organisation_id": dir_org_id,
            "sub": "sub-bob",
            "email": "bob@northwind.example",
        });
        if let Some(obj) = extra.as_object() {
            for (k, v) in obj {
                payload[k] = v.clone();
            }
        }
        let wh_unverified =
            send_webhook(&app, WEBHOOK_SECRET.as_bytes(), now.timestamp(), &payload).await;
        assert_eq!(wh_unverified.status(), StatusCode::OK);
        assert!(
            state
                .store
                .actor_for_key_hash(&payvy_server::hash_key(&bob_key))
                .await
                .unwrap()
                .is_some(),
            "unverified/absent email_verified ({evt_id}) must not revoke unbound person"
        );
    }

    // 2. `member.left` webhook matching a Vendor owner-only email leaves them untouched.
    let wh_vendor = send_webhook(
        &app,
        WEBHOOK_SECRET.as_bytes(),
        now.timestamp(),
        &json!({
            "id": "evt-dan-vendor-left",
            "type": "member.left",
            "organisation_id": dir_org_id,
            "sub": "sub-dan",
            "email": "dan@outside.example",
            "email_verified": true,
        }),
    )
    .await;
    assert_eq!(wh_vendor.status(), StatusCode::OK);
    assert!(
        state
            .store
            .actor_for_key_hash(&payvy_server::hash_key(&dan_key))
            .await
            .unwrap()
            .is_some(),
        "Vendor owner-only person must never be revoked by webhook"
    );

    // 3. Verified `member.left` webhook (`email_verified: true`) for unbound Bob
    //    revokes his person API key and approved MCP agent connection while
    //    suspending (not deleting) him.
    let wh_bob = send_webhook(
        &app,
        WEBHOOK_SECRET.as_bytes(),
        now.timestamp(),
        &json!({
            "id": "evt-bob-unbound-left",
            "type": "member.left",
            "organisation_id": dir_org_id,
            "sub": "sub-bob",
            "email": "Bob@Northwind.Example",
            "email_verified": true,
        }),
    )
    .await;
    assert_eq!(wh_bob.status(), StatusCode::OK);

    assert!(
        state
            .store
            .actor_for_key_hash(&payvy_server::hash_key(&bob_key))
            .await
            .unwrap()
            .is_none(),
        "unbound Bob's person API key must be revoked by webhook"
    );
    let mcp_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/mcp")
                .header(header::AUTHORIZATION, format!("Bearer {bob_mcp}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    r#"{"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        mcp_res.status(),
        StatusCode::UNAUTHORIZED,
        "unbound Bob's MCP connection must be revoked by webhook"
    );

    // Bob keeps his roles and shows as `not_in_organisation` in `person.list`.
    let listed = commit(
        &state,
        &Actor::person(org, "alice"),
        "person.list",
        json!({}),
    )
    .await
    .unwrap();
    let bob_row = listed["result"]["people"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["actor"] == "bob")
        .unwrap();
    assert_eq!(bob_row["directory_status"], "not_in_organisation");
    assert_eq!(bob_row["roles"], json!(["approver"]));

    {
        let mut tx = state.store.begin(org).await.unwrap();
        let kinds: Vec<String> = sqlx::query_scalar(
            "SELECT kind FROM events WHERE org_id = $1 AND kind IN ('connection.revoked', 'person.directory_suspended', 'person.removed')",
        )
        .bind(org)
        .fetch_all(&mut *tx)
        .await
        .unwrap();
        tx.rollback().await.unwrap();
        assert!(kinds.contains(&"connection.revoked".to_owned()));
        assert!(kinds.contains(&"person.directory_suspended".to_owned()));
        assert!(!kinds.contains(&"person.removed".to_owned()));
    }

    db.drop().await;
}

fn extract_email_link_token(mail: &Mail) -> String {
    let at = mail
        .text
        .find("#token=")
        .expect("sign-in mail must contain #token=")
        + "#token=".len();
    mail.text[at..at + 64].to_owned()
}

async fn wait_for_mails(sent: &Arc<Mutex<Vec<Mail>>>, expected: usize) -> Vec<Mail> {
    for _ in 0..100 {
        if sent.lock().unwrap().len() >= expected {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    sent.lock().unwrap().clone()
}

/// Round 3 #1: A live `directory_suspensions` row refuses emailed-link sign-in
/// (even after break-glass `suite.disable`), link open, company choice, company
/// switch, existing sessions, person API keys, and OAuth agent connections —
/// using the exact same neutral refusals as a non-member.
#[tokio::test]
async fn suspended_person_refused_on_link_after_suite_disable_session_choice_switch_key_and_mcp() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let idp = FakeSuiteIdp::start(db.clock.clone()).await;
    let dir = Arc::new(FakeOrganisationDirectory::new());
    let (state, sent_mail) = with_suite_stack(db.state.clone(), &idp, dir.clone());
    let app = payvy_server::router(state.clone());

    let org_a = payvy_store::DEFAULT_ORG;
    let org_b = db.add_org().await;
    let org_c = db.add_org().await;
    let dir_org_id = Uuid::new_v4();
    let now = *db.clock.lock().unwrap();
    dir.add_org(dir_org_id, "Northwind", true);
    dir.add_member(
        dir_org_id,
        "sub-alice",
        "Alice Admin",
        "alice@northwind.example",
        DirectoryRole::Owner,
        now,
    );

    add_person(
        &state,
        org_a,
        "alice@northwind.example",
        "Alice Admin",
        "alice",
        &["admin"],
    )
    .await;
    // Eve belongs only to org_a and is NOT in the directory.
    add_person(
        &state,
        org_a,
        "eve@northwind.example",
        "Eve Suspended",
        "eve",
        &["approver", "admin"],
    )
    .await;
    // Carol belongs to org_a (will be suspended), plus unlinked org_b & org_c (active).
    add_person(
        &state,
        org_a,
        "carol@northwind.example",
        "Carol Multi",
        "carol",
        &["approver"],
    )
    .await;
    add_person(
        &state,
        org_b,
        "carol@northwind.example",
        "Carol Multi",
        "carol",
        &["approver"],
    )
    .await;
    add_person(
        &state,
        org_c,
        "carol@northwind.example",
        "Carol Multi",
        "carol",
        &["approver"],
    )
    .await;

    // Link org_a acknowledging both Eve and Carol -> both are suspended immediately.
    let alice = Actor::person(org_a, "alice").with_suite_sub("sub-alice");
    let link_input = json!({
        "directory_organisation_id": dir_org_id,
        "acknowledge_unmatched_emails": ["carol@northwind.example", "eve@northwind.example"],
    });
    let prev = payvy_server::commands::run(
        &state,
        &alice,
        "suite.link",
        link_input.clone(),
        Mode::Preview,
    )
    .await
    .unwrap();
    assert_eq!(prev["result"]["requires_acknowledgement"], false);
    let token = prev["confirm_token"].as_str().unwrap().to_owned();
    let linked = payvy_server::commands::run(
        &state,
        &alice,
        "suite.link",
        link_input,
        Mode::Commit {
            confirm_token: Some(token),
        },
    )
    .await
    .unwrap();
    assert_eq!(linked["result"]["suspended_count"], 2);

    // Operator runs break-glass `suite.disable` on org_a (IdP outage).
    let disabled = payvy_server::operator::run(
        &state,
        "suite.disable",
        json!({ "org_id": org_a, "reason": "identity provider outage" }),
        Mode::Commit {
            confirm_token: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(disabled["result"]["link"]["enforced"], false);

    // 1. Suspended Eve asks for an emailed sign-in link after `suite.disable`:
    //    neutral 202 Accepted, NO email sent (same as a non-member).
    sent_mail.lock().unwrap().clear();
    let link_req = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/auth/link")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({ "email": "eve@northwind.example" })).unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(link_req.status(), StatusCode::ACCEPTED);
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert!(
        sent_mail.lock().unwrap().is_empty(),
        "suspended person must not receive an emailed sign-in link after suite.disable"
    );

    // 2. Even if an in-flight emailed link or legacy sign_in_link existed for Eve,
    //    opening it via `POST /auth/session` is refused neutrally (401 link_expired).
    let raw_inflight = "a".repeat(64);
    state
        .store
        .insert_email_link(
            &payvy_server::hash_key(&raw_inflight),
            "eve@northwind.example",
            Some(org_a),
            now,
            now + Duration::minutes(15),
        )
        .await
        .unwrap();
    let open_inflight = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/auth/session")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({ "token": raw_inflight })).unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(open_inflight.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(
        read_json(open_inflight).await["error"]["code"],
        "link_expired"
    );

    let eve_person = {
        let mut tx = state.store.begin(org_a).await.unwrap();
        let p = payvy_store::person_by_actor_in_org(&mut tx, org_a, "eve")
            .await
            .unwrap()
            .unwrap();
        tx.rollback().await.unwrap();
        p
    };
    let raw_legacy = "b".repeat(64);
    state
        .store
        .insert_sign_in_link(
            &payvy_server::hash_key(&raw_legacy),
            eve_person.id,
            now,
            now + Duration::minutes(15),
        )
        .await
        .unwrap();
    let open_legacy = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/auth/session")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({ "token": raw_legacy })).unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(open_legacy.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(
        read_json(open_legacy).await["error"]["code"],
        "link_expired"
    );

    // 3. Real link sign-in for Carol (suspended in org_a, active in org_b & org_c):
    //    - `POST /auth/session` lists ONLY org_b and org_c (never suspended org_a).
    //    - `POST /auth/session/choose` for org_a returns 403 `not_member` (neutral).
    //    - Choosing org_b succeeds; `POST /auth/session/switch` to org_a returns 403 `not_member`.
    sent_mail.lock().unwrap().clear();
    let carol_link_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/auth/link")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({ "email": "carol@northwind.example" })).unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(carol_link_res.status(), StatusCode::ACCEPTED);
    let carol_mails = wait_for_mails(&sent_mail, 1).await;
    assert_eq!(carol_mails.len(), 1);
    let carol_tok = extract_email_link_token(&carol_mails[0]);

    let open_carol = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/auth/session")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({ "token": carol_tok })).unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(open_carol.status(), StatusCode::OK);
    let open_body = read_json(open_carol).await;
    let choose_ids: Vec<String> = open_body["choose"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["id"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(choose_ids.len(), 2);
    assert!(!choose_ids.contains(&org_a.to_string()));
    assert!(choose_ids.contains(&org_b.to_string()));
    assert!(choose_ids.contains(&org_c.to_string()));
    let ticket = open_body["ticket"].as_str().unwrap().to_owned();

    let choose_suspended = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/auth/session/choose")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({ "ticket": ticket, "org_id": org_a })).unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(choose_suspended.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        read_json(choose_suspended).await["error"]["code"],
        "not_member"
    );

    let choose_b = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/auth/session/choose")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({ "ticket": ticket, "org_id": org_b })).unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(choose_b.status(), StatusCode::OK);
    let carol_b_cookie = extract_cookie(&choose_b, "payvy_session").unwrap();
    let choose_b_body = read_json(choose_b).await;
    let listed_companies: Vec<String> = choose_b_body["companies"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["id"].as_str().unwrap().to_owned())
        .collect();
    assert!(!listed_companies.contains(&org_a.to_string()));

    let switch_suspended = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/auth/session/switch")
                .header(header::CONTENT_TYPE, "application/json")
                .header(CLIENT_HEADER, "1")
                .header(header::COOKIE, format!("payvy_session={carol_b_cookie}"))
                .body(Body::from(
                    serde_json::to_vec(&json!({ "org_id": org_a })).unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(switch_suspended.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        read_json(switch_suspended).await["error"]["code"],
        "not_member"
    );

    // Non-suspended Admin Alice CAN still sign in to org_a by real emailed link after `suite.disable`.
    sent_mail.lock().unwrap().clear();
    let alice_link_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/auth/link")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({ "email": "alice@northwind.example" })).unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(alice_link_res.status(), StatusCode::ACCEPTED);
    let alice_mails = wait_for_mails(&sent_mail, 1).await;
    assert_eq!(alice_mails.len(), 1);
    let alice_tok = extract_email_link_token(&alice_mails[0]);
    let open_alice = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/auth/session")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({ "token": alice_tok })).unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(open_alice.status(), StatusCode::OK);
    assert!(extract_cookie(&open_alice, "payvy_session").is_some());

    // 4. Existing unrevoked session, person API key, and OAuth agent connection
    //    are ALL refused by the live `directory_suspensions` row.
    let eve_existing_sess = "eve-existing-unrevoked-session-token";
    {
        let mut tx = state.store.begin(org_a).await.unwrap();
        sqlx::query(
            "INSERT INTO sessions (token_hash, person_id, created_at, expires_at, auth_method)
             VALUES ($1, $2, $3, $4, 'link')",
        )
        .bind(payvy_server::hash_key(eve_existing_sess))
        .bind(eve_person.id)
        .bind(now)
        .bind(now + Duration::days(7))
        .execute(&mut *tx)
        .await
        .unwrap();
        tx.commit().await.unwrap();
    }
    let (eve_existing_key, eve_existing_mcp) =
        create_person_key_and_mcp_connection(&state, org_a, "eve").await;

    // Session lookup + GET /auth/session + cookie API call + switch all refused.
    assert!(
        state
            .store
            .session(&payvy_server::hash_key(eve_existing_sess), now)
            .await
            .unwrap()
            .is_none()
    );
    let get_sess = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/auth/session")
                .header(header::COOKIE, format!("payvy_session={eve_existing_sess}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(get_sess.status(), StatusCode::UNAUTHORIZED);

    let api_with_sess = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/commands/person.list")
                .header(header::CONTENT_TYPE, "application/json")
                .header(CLIENT_HEADER, "1")
                .header(header::COOKIE, format!("payvy_session={eve_existing_sess}"))
                .body(Body::from(r#"{"input":{}}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(api_with_sess.status(), StatusCode::UNAUTHORIZED);

    let switch_from_suspended = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/auth/session/switch")
                .header(header::CONTENT_TYPE, "application/json")
                .header(CLIENT_HEADER, "1")
                .header(header::COOKIE, format!("payvy_session={eve_existing_sess}"))
                .body(Body::from(
                    serde_json::to_vec(&json!({ "org_id": org_b })).unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(switch_from_suspended.status(), StatusCode::UNAUTHORIZED);

    // Person API key refused on store lookup, /api/commands, and /mcp.
    assert!(
        state
            .store
            .actor_for_key_hash(&payvy_server::hash_key(&eve_existing_key))
            .await
            .unwrap()
            .is_none()
    );
    let api_with_key = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/commands/person.list")
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::AUTHORIZATION, format!("Bearer {eve_existing_key}"))
                .body(Body::from(r#"{"input":{}}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(api_with_key.status(), StatusCode::UNAUTHORIZED);

    let mcp_with_key = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/mcp")
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::AUTHORIZATION, format!("Bearer {eve_existing_key}"))
                .body(Body::from(
                    r#"{"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(mcp_with_key.status(), StatusCode::UNAUTHORIZED);

    // OAuth agent connection approved by suspended Eve is refused on store lookup and /mcp.
    assert!(
        state
            .store
            .actor_for_access_token_hash(&payvy_server::hash_key(&eve_existing_mcp), now)
            .await
            .unwrap()
            .is_none()
    );
    let mcp_with_oauth = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/mcp")
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::AUTHORIZATION, format!("Bearer {eve_existing_mcp}"))
                .body(Body::from(
                    r#"{"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(mcp_with_oauth.status(), StatusCode::UNAUTHORIZED);

    db.drop().await;
}

/// Round 3 #3: Suspensions count toward the proportional guard (`would_remove +
/// would_suspend > max(2, 20% of covered people)`), and over the threshold
/// nothing is removed or suspended. Already-suspended people from `suite.link`
/// do not falsely trip the guard on subsequent healthy passes.
#[tokio::test]
async fn reconciliation_proportional_guard_counts_suspensions_and_blocks_all() {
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
    for (sub, name, email, role) in [
        (
            "sub-alice",
            "Alice",
            "alice@northwind.example",
            DirectoryRole::Owner,
        ),
        (
            "sub-bob",
            "Bob",
            "bob@northwind.example",
            DirectoryRole::Member,
        ),
        (
            "sub-carol",
            "Carol",
            "carol@northwind.example",
            DirectoryRole::Member,
        ),
        (
            "sub-dan",
            "Dan",
            "dan@northwind.example",
            DirectoryRole::Member,
        ),
        (
            "sub-eve",
            "Eve",
            "eve@northwind.example",
            DirectoryRole::Member,
        ),
    ] {
        dir.add_member(dir_org_id, sub, name, email, role, now);
    }

    for (actor, email, name, role) in [
        ("alice", "alice@northwind.example", "Alice", "admin"),
        ("bob", "bob@northwind.example", "Bob", "approver"),
        ("carol", "carol@northwind.example", "Carol", "approver"),
        ("dan", "dan@northwind.example", "Dan", "approver"),
        ("eve", "eve@northwind.example", "Eve", "approver"),
    ] {
        add_person(&state, org, email, name, actor, &[role]).await;
    }
    link_existing_company(&state, org, "alice", "sub-alice", dir_org_id).await;
    // Bind ONLY Bob (Alice is already bound by link); Carol, Dan, Eve stay unbound.
    {
        let mut tx = state.store.begin(org).await.unwrap();
        let bob = payvy_store::person_by_actor_in_org(&mut tx, org, "bob")
            .await
            .unwrap()
            .unwrap();
        payvy_store::suite::check_or_bind_subject(
            &mut tx,
            org,
            &idp.issuer,
            bob.id,
            "sub-bob",
            now,
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
    }

    // 1. Mixed removals + suspensions over threshold:
    //    Remove Bob (bound -> would_remove = 1) and Carol + Dan (unbound -> would_suspend = 2).
    //    Total = 3 > max(2, 20% of 5) = 2 -> GUARD TRIPS; NEITHER Bob is removed NOR Carol/Dan suspended.
    dir.remove_member(dir_org_id, "sub-bob");
    dir.remove_member(dir_org_id, "sub-carol");
    dir.remove_member(dir_org_id, "sub-dan");

    let r_mixed = directory_worker::tick(&state).await.unwrap();
    assert_eq!(r_mixed.companies_skipped_on_guard, 1);
    assert_eq!(r_mixed.people_removed, 0);
    assert_eq!(r_mixed.people_suspended, 0);
    {
        let mut tx = state.store.begin(org).await.unwrap();
        assert_eq!(payvy_store::people(&mut tx, org).await.unwrap().len(), 5);
        assert!(
            payvy_store::suite::list_suspended_people(&mut tx, org)
                .await
                .unwrap()
                .is_empty(),
            "over threshold nothing may be suspended"
        );
        let guard_payload: Value = sqlx::query_scalar(
            "SELECT payload FROM events WHERE org_id = $1 AND kind = 'directory.reconcile_guard_triggered' ORDER BY id DESC LIMIT 1",
        )
        .bind(org)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
        tx.rollback().await.unwrap();
        assert_eq!(guard_payload["would_remove"], 1);
        assert_eq!(guard_payload["would_suspend"], 2);
        assert_eq!(guard_payload["would_affect"], 3);
        assert_eq!(guard_payload["covered_people"], 5);
        assert_eq!(guard_payload["threshold"], 2);
    }

    // 2. Suspensions-only over threshold:
    //    Restore Bob, remove Eve -> would_remove = 0, would_suspend = 3 (Carol, Dan, Eve) > 2 ->
    //    GUARD TRIPS; nothing suspended.
    dir.add_member(
        dir_org_id,
        "sub-bob",
        "Bob",
        "bob@northwind.example",
        DirectoryRole::Member,
        now,
    );
    dir.remove_member(dir_org_id, "sub-eve");
    let r_susp_only = directory_worker::tick(&state).await.unwrap();
    assert_eq!(r_susp_only.companies_skipped_on_guard, 1);
    assert_eq!(r_susp_only.people_removed, 0);
    assert_eq!(r_susp_only.people_suspended, 0);
    {
        let mut tx = state.store.begin(org).await.unwrap();
        assert!(
            payvy_store::suite::list_suspended_people(&mut tx, org)
                .await
                .unwrap()
                .is_empty()
        );
        tx.rollback().await.unwrap();
    }

    // 3. Within threshold (1 bound removal + 1 unbound suspension = 2 <= 2):
    //    Restore Carol & Dan, drop Bob & Eve -> Bob is removed and Eve is suspended cleanly.
    dir.add_member(
        dir_org_id,
        "sub-carol",
        "Carol",
        "carol@northwind.example",
        DirectoryRole::Member,
        now,
    );
    dir.add_member(
        dir_org_id,
        "sub-dan",
        "Dan",
        "dan@northwind.example",
        DirectoryRole::Member,
        now,
    );
    dir.remove_member(dir_org_id, "sub-bob");
    let r_ok = directory_worker::tick(&state).await.unwrap();
    assert_eq!(r_ok.companies_skipped_on_guard, 0);
    assert_eq!(r_ok.companies_checked, 1);
    assert_eq!(r_ok.people_removed, 1);
    assert_eq!(r_ok.people_suspended, 1);
    {
        let mut tx = state.store.begin(org).await.unwrap();
        assert_eq!(payvy_store::people(&mut tx, org).await.unwrap().len(), 4);
        assert_eq!(
            payvy_store::suite::list_suspended_people(&mut tx, org)
                .await
                .unwrap()
                .len(),
            1
        );
        tx.rollback().await.unwrap();
    }

    // 4. Already-suspended people (e.g. 3 acknowledged at `suite.link` time) do
    //    NOT falsely trip the guard on subsequent healthy reconciliation passes.
    let org2 = db.add_org().await;
    let dir_org2 = Uuid::new_v4();
    dir.add_org(dir_org2, "Timber Co", true);
    dir.add_member(
        dir_org2,
        "sub-owner2",
        "Owner Two",
        "owner2@timber.example",
        DirectoryRole::Owner,
        now,
    );
    add_person(
        &state,
        org2,
        "owner2@timber.example",
        "Owner Two",
        "owner2",
        &["admin"],
    )
    .await;
    add_person(
        &state,
        org2,
        "u1@timber.example",
        "Unmatched One",
        "u1",
        &["approver"],
    )
    .await;
    add_person(
        &state,
        org2,
        "u2@timber.example",
        "Unmatched Two",
        "u2",
        &["approver"],
    )
    .await;
    add_person(
        &state,
        org2,
        "u3@timber.example",
        "Unmatched Three",
        "u3",
        &["approver"],
    )
    .await;

    let owner2 = Actor::person(org2, "owner2").with_suite_sub("sub-owner2");
    let link2_in = json!({
        "directory_organisation_id": dir_org2,
        "acknowledge_unmatched_emails": ["u1@timber.example", "u2@timber.example", "u3@timber.example"],
    });
    let p2 = payvy_server::commands::run(
        &state,
        &owner2,
        "suite.link",
        link2_in.clone(),
        Mode::Preview,
    )
    .await
    .unwrap();
    let tok2 = p2["confirm_token"].as_str().unwrap().to_owned();
    let l2 = payvy_server::commands::run(
        &state,
        &owner2,
        "suite.link",
        link2_in,
        Mode::Commit {
            confirm_token: Some(tok2),
        },
    )
    .await
    .unwrap();
    assert_eq!(l2["result"]["suspended_count"], 3);

    let r_healthy = directory_worker::tick(&state).await.unwrap();
    assert_eq!(
        r_healthy.companies_skipped_on_guard, 0,
        "already-suspended people must not trip the proportional guard on healthy passes"
    );
    assert_eq!(r_healthy.companies_checked, 2);
    assert_eq!(r_healthy.people_suspended, 0);

    db.drop().await;
}
