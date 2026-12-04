//! OpenID Connect single sign-on integration tests against a real Postgres
//! database and an in-process fake OIDC provider on `127.0.0.1`.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::process::Command;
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
use hmac::{Hmac, Mac};
use http_body_util::BodyExt;
use payvy_server::auth::{Auth, CLIENT_HEADER};
use payvy_server::commands::{self, CommandError, Mode};
use payvy_server::dns::TxtResolver;
use payvy_server::mailer::{Mail, Mailer};
use payvy_server::secrets::Sealer;
use payvy_server::{Actor, AppState, Bank};
use ring::rand::SystemRandom;
use ring::signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, KeyPair};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::{Connection, PgConnection, Row};
use tower::ServiceExt;
use uuid::Uuid;

mod common;
use common::{OPERATOR_KEY, TestDb, commit, confirm, hosted};

const APP_URL: &str = "https://app.payvy.test";
const SECRETS_KEY: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const CLIENT_ID: &str = "payvy-test-client";
const CLIENT_SECRET: &str = "SUPER_SECRET_SSO_VALUE_99999";
const LEAK_MARKER: &str = "PROVIDER_LEAK_MARKER_XYZ123";

// ── Injected DNS TXT resolver ───────────────────────────────────────────────

#[derive(Default)]
struct FakeTxtResolver {
    records: Mutex<HashMap<String, Vec<String>>>,
}

impl FakeTxtResolver {
    fn set(&self, domain: &str, values: Vec<String>) {
        self.records
            .lock()
            .unwrap()
            .insert(domain.to_lowercase(), values);
    }
}

impl TxtResolver for FakeTxtResolver {
    fn lookup_txt<'a>(
        &'a self,
        domain: &'a str,
    ) -> Pin<Box<dyn Future<Output = anyhow::Result<Vec<String>>> + Send + 'a>> {
        let vals = self
            .records
            .lock()
            .unwrap()
            .get(&domain.to_lowercase())
            .cloned()
            .unwrap_or_default();
        Box::pin(async move { Ok(vals) })
    }
}

// ── In-process fake OIDC provider ───────────────────────────────────────────

#[derive(Clone, Default)]
struct Misbehavior {
    discovery_issuer_override: Option<String>,
    discovery_redirect: bool,
    jwks_redirect: bool,
    token_redirect: bool,
    token_error_body: Option<String>,
    /// Override token signing mode.
    alg_override: Option<String>,
    kid_override: Option<String>,
    tamper_signature: bool,
    claim_iss: Option<String>,
    claim_aud: Option<Value>,
    claim_azp: Option<String>,
    claim_exp_offset_secs: Option<i64>,
    claim_iat_offset_secs: Option<i64>,
    claim_nonce_override: Option<Option<String>>,
    claim_email_override: Option<Option<String>>,
    claim_email_verified: Option<bool>,
    use_post_client_auth_only: bool,
}

struct IssuedCode {
    nonce: String,
    code_challenge: String,
    redirect_uri: String,
    sub: String,
    email: String,
}

struct FakeIdpState {
    issuer: String,
    clock: Arc<Mutex<DateTime<Utc>>>,
    kp: EcdsaKeyPair,
    jwk: Value,
    expected_client_id: String,
    expected_client_secret: String,
    next_sub: Mutex<String>,
    next_email: Mutex<String>,
    codes: Mutex<HashMap<String, IssuedCode>>,
    behavior: Mutex<Misbehavior>,
    discovery_hits: Mutex<usize>,
    jwks_hits: Mutex<usize>,
    token_hits: Mutex<usize>,
}

struct FakeIdp {
    issuer: String,
    state: Arc<FakeIdpState>,
    _handle: tokio::task::JoinHandle<()>,
}

impl FakeIdp {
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
            "kid": "k1",
            "x": URL_SAFE_NO_PAD.encode(&pub_bytes[1..33]),
            "y": URL_SAFE_NO_PAD.encode(&pub_bytes[33..65]),
        });

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let issuer = format!("http://{addr}");

        let state = Arc::new(FakeIdpState {
            issuer: issuer.clone(),
            clock,
            kp,
            jwk,
            expected_client_id: CLIENT_ID.to_owned(),
            expected_client_secret: CLIENT_SECRET.to_owned(),
            next_sub: Mutex::new("sub-alice-1".to_owned()),
            next_email: Mutex::new("alice@acme.test".to_owned()),
            codes: Mutex::new(HashMap::new()),
            behavior: Mutex::new(Misbehavior::default()),
            discovery_hits: Mutex::new(0),
            jwks_hits: Mutex::new(0),
            token_hits: Mutex::new(0),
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

    fn set_user(&self, sub: &str, email: &str) {
        *self.state.next_sub.lock().unwrap() = sub.to_owned();
        *self.state.next_email.lock().unwrap() = email.to_owned();
    }

    fn set_behavior(&self, b: Misbehavior) {
        *self.state.behavior.lock().unwrap() = b;
    }

    fn discovery_hits(&self) -> usize {
        *self.state.discovery_hits.lock().unwrap()
    }

    fn jwks_hits(&self) -> usize {
        *self.state.jwks_hits.lock().unwrap()
    }

    fn token_hits(&self) -> usize {
        *self.state.token_hits.lock().unwrap()
    }

    fn reset_hits(&self) {
        *self.state.discovery_hits.lock().unwrap() = 0;
        *self.state.jwks_hits.lock().unwrap() = 0;
        *self.state.token_hits.lock().unwrap() = 0;
    }
}

async fn fake_discovery(State(s): State<Arc<FakeIdpState>>) -> Response {
    *s.discovery_hits.lock().unwrap() += 1;
    let b = s.behavior.lock().unwrap().clone();
    if b.discovery_redirect {
        return (
            StatusCode::FOUND,
            [(header::LOCATION, format!("{}/jwks", s.issuer))],
        )
            .into_response();
    }
    let issuer = b
        .discovery_issuer_override
        .unwrap_or_else(|| s.issuer.clone());
    let methods = if b.use_post_client_auth_only {
        json!(["client_secret_post"])
    } else {
        json!(["client_secret_basic", "client_secret_post"])
    };
    Json(json!({
        "issuer": issuer,
        "authorization_endpoint": format!("{}/authorize", s.issuer),
        "token_endpoint": format!("{}/token", s.issuer),
        "jwks_uri": format!("{}/jwks", s.issuer),
        "token_endpoint_auth_methods_supported": methods,
    }))
    .into_response()
}

async fn fake_jwks(State(s): State<Arc<FakeIdpState>>) -> Response {
    *s.jwks_hits.lock().unwrap() += 1;
    let b = s.behavior.lock().unwrap().clone();
    if b.jwks_redirect {
        return (
            StatusCode::FOUND,
            [(header::LOCATION, format!("{}/token", s.issuer))],
        )
            .into_response();
    }
    Json(json!({ "keys": [s.jwk] })).into_response()
}

async fn fake_authorize(
    State(s): State<Arc<FakeIdpState>>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    assert_eq!(
        q.get("code_challenge_method").map(String::as_str),
        Some("S256"),
        "PKCE S256 required"
    );
    let challenge = q
        .get("code_challenge")
        .expect("PKCE code_challenge")
        .clone();
    let nonce = q.get("nonce").expect("nonce").clone();
    let state = q.get("state").expect("state").clone();
    let redirect_uri = q.get("redirect_uri").expect("redirect_uri").clone();

    let code = format!("code-{}", Uuid::new_v4().simple());
    let sub = s.next_sub.lock().unwrap().clone();
    let email = s.next_email.lock().unwrap().clone();
    s.codes.lock().unwrap().insert(
        code.clone(),
        IssuedCode {
            nonce,
            code_challenge: challenge,
            redirect_uri: redirect_uri.clone(),
            sub,
            email,
        },
    );

    let loc = format!("{redirect_uri}?code={code}&state={state}");
    (StatusCode::FOUND, [(header::LOCATION, loc)]).into_response()
}

async fn fake_token(
    State(s): State<Arc<FakeIdpState>>,
    headers: HeaderMap,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    *s.token_hits.lock().unwrap() += 1;
    let b = s.behavior.lock().unwrap().clone();
    if b.token_redirect {
        return (
            StatusCode::FOUND,
            [(header::LOCATION, format!("{}/jwks", s.issuer))],
        )
            .into_response();
    }
    if let Some(err_body) = b.token_error_body {
        return (StatusCode::BAD_REQUEST, err_body).into_response();
    }

    // Verify client credentials (Basic or Post).
    let (cid, csec) = if let Some(auth) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Basic "))
    {
        let decoded = String::from_utf8(STANDARD.decode(auth).unwrap()).unwrap();
        let (id, sec) = decoded.split_once(':').unwrap();
        (id.to_owned(), sec.to_owned())
    } else {
        (
            form.get("client_id").cloned().unwrap_or_default(),
            form.get("client_secret").cloned().unwrap_or_default(),
        )
    };
    if cid != s.expected_client_id || csec != s.expected_client_secret {
        return (StatusCode::UNAUTHORIZED, "bad client credentials").into_response();
    }

    let code = form.get("code").expect("code");
    let verifier = form.get("code_verifier").expect("PKCE code_verifier");
    let redirect_uri = form.get("redirect_uri").expect("redirect_uri");
    let issued = match s.codes.lock().unwrap().remove(code) {
        Some(c) => c,
        None => return (StatusCode::BAD_REQUEST, "unknown code").into_response(),
    };
    assert_eq!(&issued.redirect_uri, redirect_uri);

    // Verify PKCE S256 verifier against code_challenge!
    let digest = Sha256::digest(verifier.as_bytes());
    let computed_challenge = URL_SAFE_NO_PAD.encode(digest);
    assert_eq!(
        computed_challenge, issued.code_challenge,
        "PKCE code_verifier did not match code_challenge"
    );

    let now = s.clock.lock().unwrap().timestamp();
    let alg = b.alg_override.clone().unwrap_or_else(|| "ES256".to_owned());
    let kid = b.kid_override.clone().unwrap_or_else(|| "k1".to_owned());
    let header_json = json!({ "alg": alg, "kid": kid, "typ": "JWT" });

    let mut payload = json!({
        "iss": b.claim_iss.unwrap_or_else(|| s.issuer.clone()),
        "sub": issued.sub,
        "aud": b.claim_aud.unwrap_or_else(|| json!(s.expected_client_id)),
        "exp": now + b.claim_exp_offset_secs.unwrap_or(300),
        "iat": now + b.claim_iat_offset_secs.unwrap_or(-5),
        "nonce": issued.nonce,
        "email": issued.email,
        "email_verified": b.claim_email_verified.unwrap_or(true),
    });
    if let Some(azp) = b.claim_azp {
        payload["azp"] = json!(azp);
    }
    if let Some(nonce_ov) = b.claim_nonce_override {
        match nonce_ov {
            Some(v) => payload["nonce"] = json!(v),
            None => {
                payload.as_object_mut().unwrap().remove("nonce");
            }
        }
    }
    if let Some(email_ov) = b.claim_email_override {
        match email_ov {
            Some(v) => payload["email"] = json!(v),
            None => {
                payload.as_object_mut().unwrap().remove("email");
            }
        }
    }

    let h = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&header_json).unwrap());
    let p = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&payload).unwrap());
    let signing_input = format!("{h}.{p}");

    let id_token = match alg.as_str() {
        "none" => format!("{signing_input}."),
        "HS256" => {
            type HmacSha256 = Hmac<Sha256>;
            let mut mac = HmacSha256::new_from_slice(s.expected_client_secret.as_bytes()).unwrap();
            mac.update(signing_input.as_bytes());
            let sig = mac.finalize().into_bytes();
            format!("{signing_input}.{}", URL_SAFE_NO_PAD.encode(sig))
        }
        _ => {
            let rng = SystemRandom::new();
            let mut sig =
                s.kp.sign(&rng, signing_input.as_bytes())
                    .unwrap()
                    .as_ref()
                    .to_vec();
            if b.tamper_signature {
                sig[0] ^= 0xff;
            }
            format!("{signing_input}.{}", URL_SAFE_NO_PAD.encode(sig))
        }
    };

    Json(json!({ "id_token": id_token, "token_type": "Bearer" })).into_response()
}

// ── Test harness helpers ────────────────────────────────────────────────────

struct Harness {
    db: TestDb,
    state: AppState,
    mails: Arc<Mutex<Vec<Mail>>>,
    dns: Arc<FakeTxtResolver>,
    idp: FakeIdp,
}

impl Harness {
    async fn new() -> Option<Self> {
        let db = TestDb::new().await?;
        let mails = Arc::new(Mutex::new(Vec::new()));
        let mailer = Mailer::Memory(mails.clone());
        let sealer = Sealer::from_hex(SECRETS_KEY).unwrap();
        let dns = Arc::new(FakeTxtResolver::default());
        let idp = FakeIdp::start(db.clock.clone()).await;

        let state = db
            .state
            .clone()
            .with_auth(Auth::new(APP_URL, mailer))
            .with_bank(Bank::new(sealer))
            .with_operator_key(OPERATOR_KEY)
            .with_txt_resolver(dns.clone());

        Some(Self {
            db,
            state,
            mails,
            dns,
            idp,
        })
    }

    async fn add_person(&self, org: Uuid, email: &str, name: &str, actor: &str, roles: &[&str]) {
        commit(
            &self.state,
            &Actor::administrator(org, "admin"),
            "person.add",
            json!({ "email": email, "name": name, "actor": actor, "roles": roles }),
        )
        .await
        .unwrap();
    }

    async fn http(&self, req: Request<Body>) -> (StatusCode, HeaderMap, Vec<u8>) {
        let res = payvy_server::router(self.state.clone())
            .oneshot(req)
            .await
            .unwrap();
        let status = res.status();
        let headers = res.headers().clone();
        let bytes = res.into_body().collect().await.unwrap().to_bytes().to_vec();
        (status, headers, bytes)
    }

    /// Requests a link and signs in by email link, returning the session cookie `payvy_session=...`.
    /// If the address belongs to multiple companies, picks `org`.
    async fn link_sign_in(&self, email: &str, org: Uuid) -> String {
        let before = self.mails.lock().unwrap().len();
        let (status, _, _) = self
            .http(
                Request::post("/auth/link")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(json!({ "email": email }).to_string()))
                    .unwrap(),
            )
            .await;
        assert_eq!(status, StatusCode::ACCEPTED);
        let mail = loop {
            if self.mails.lock().unwrap().len() > before {
                break self.mails.lock().unwrap().last().unwrap().clone();
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        };
        let at = mail.text.find("#token=").unwrap() + "#token=".len();
        let tok = &mail.text[at..at + 64];
        let (status, headers, body) = self
            .http(
                Request::post("/auth/session")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(json!({ "token": tok }).to_string()))
                    .unwrap(),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
        if let Some(c) = extract_cookie(&headers, "payvy_session") {
            return c;
        }
        let parsed: Value = serde_json::from_slice(&body).unwrap();
        let ticket = parsed["ticket"].as_str().expect("choice ticket");
        let (st2, h2, b2) = self
            .http(
                Request::post("/auth/session/choose")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({ "ticket": ticket, "org_id": org }).to_string(),
                    ))
                    .unwrap(),
            )
            .await;
        assert_eq!(st2, StatusCode::OK, "{}", String::from_utf8_lossy(&b2));
        extract_cookie(&h2, "payvy_session").unwrap()
    }

    /// Runs the full browser OIDC flow from `/auth/sso/start` through the fake
    /// provider `/authorize` and back to `/auth/sso/callback`.
    /// Returns `(callback_status, location, set_session_cookie)`.
    async fn sso_flow(
        &self,
        start_path: &str,
        session_cookie: Option<&str>,
    ) -> (StatusCode, String, Option<String>) {
        *self.db.clock.lock().unwrap() += Duration::seconds(1);
        let mut start_req = Request::get(start_path);
        if let Some(c) = session_cookie {
            start_req = start_req.header(header::COOKIE, c);
        }
        let (status, headers, _) = self.http(start_req.body(Body::empty()).unwrap()).await;
        assert_eq!(status, StatusCode::FOUND);
        let auth_url = headers
            .get(header::LOCATION)
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned();
        if auth_url.starts_with("/sign-in") {
            return (status, auth_url, None);
        }
        let bind_cookie = extract_cookie(&headers, "payvy_sso_bind").expect("bind cookie");

        // Follow browser redirect to the fake OIDC provider's /authorize.
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let idp_res = client.get(&auth_url).send().await.unwrap();
        assert_eq!(idp_res.status(), StatusCode::FOUND);
        let cb_full = idp_res
            .headers()
            .get(header::LOCATION)
            .unwrap()
            .to_str()
            .unwrap();
        let cb_path = cb_full
            .strip_prefix(APP_URL)
            .expect("callback under APP_URL");

        let mut cookies = vec![bind_cookie];
        if let Some(c) = session_cookie {
            cookies.push(c.to_owned());
        }
        let (cb_status, cb_headers, _) = self
            .http(
                Request::get(cb_path)
                    .header(header::COOKIE, cookies.join("; "))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await;
        let loc = cb_headers
            .get(header::LOCATION)
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned();
        let new_session = extract_cookie(&cb_headers, "payvy_session");
        (cb_status, loc, new_session)
    }

    /// Configures, tests, and activates SSO for `org` as `admin_actor`.
    /// Returns `(connection_id, admin_sso_cookie)`.
    async fn setup_active_sso(
        &self,
        org: Uuid,
        admin_email: &str,
        admin_actor: &str,
    ) -> (Uuid, String) {
        let admin = Actor::administrator(org, admin_actor);
        let cfg = confirm(
            &self.state,
            &admin,
            "sso.configure",
            json!({
                "issuer": self.idp.issuer,
                "client_id": CLIENT_ID,
                "client_secret": CLIENT_SECRET,
            }),
        )
        .await
        .unwrap();
        let conn_id: Uuid = cfg["result"]["connection"]["id"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();

        // Activation before test sign-in is refused.
        let err = confirm(&self.state, &admin, "sso.activate", json!({}))
            .await
            .unwrap_err();
        assert!(matches!(err, CommandError::Conflict(_)), "{err}");

        // Sign in by link as admin so we can run the draft test sign-in.
        let link_cookie = self.link_sign_in(admin_email, org).await;
        self.idp
            .set_user(&format!("sub-{admin_actor}"), admin_email);
        let (st, loc, _) = self
            .sso_flow(
                &format!(
                    "/auth/sso/start?connection={conn_id}&return_to=%2Fsettings%2Fsso%3Ftested%3D1"
                ),
                Some(&link_cookie),
            )
            .await;
        assert_eq!(st, StatusCode::FOUND);
        assert_eq!(loc, "/settings/sso?tested=1");

        // Now activate succeeds.
        confirm(&self.state, &admin, "sso.activate", json!({}))
            .await
            .unwrap();

        // Perform a real SSO sign-in to get an SSO session cookie.
        let (st, loc, sso_cookie) = self
            .sso_flow(&format!("/auth/sso/start?connection={conn_id}"), None)
            .await;
        assert_eq!(st, StatusCode::FOUND);
        assert_eq!(loc, "/");
        (conn_id, sso_cookie.expect("sso session cookie"))
    }
}

fn extract_cookie(headers: &HeaderMap, name: &str) -> Option<String> {
    let prefix = format!("{name}=");
    for val in headers.get_all(header::SET_COOKIE) {
        let s = val.to_str().ok()?;
        if let Some(kv) = s.split(';').next()
            && kv.starts_with(&prefix)
            && !kv.ends_with('=')
        {
            return Some(kv.to_owned());
        }
    }
    None
}

async fn api_command(
    state: &AppState,
    cookie: &str,
    name: &str,
    input: Value,
    mode: &str,
    confirm_token: Option<&str>,
) -> (StatusCode, Value) {
    let mut body = json!({ "input": input, "mode": mode });
    if let Some(t) = confirm_token {
        body["confirm_token"] = json!(t);
    }
    let req = Request::post(format!("/api/commands/{name}"))
        .header(header::COOKIE, cookie)
        .header(CLIENT_HEADER, "web")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let res = payvy_server::router(state.clone())
        .oneshot(req)
        .await
        .unwrap();
    let status = res.status();
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

// ── Tests ───────────────────────────────────────────────────────────────────

#[tokio::test]
async fn full_flow_binds_subject_marks_sso_session_and_rejects_account_mismatches_uniformly() {
    let Some(h) = Harness::new().await else {
        return;
    };
    let org_a = payvy_store::DEFAULT_ORG;
    let org_b = h.db.add_org().await;
    h.add_person(org_a, "alice@acme.test", "Alice", "alice", &["admin"])
        .await;
    h.add_person(org_b, "bob@other.test", "Bob", "bob", &["admin"])
        .await;

    let (conn_id, sso_cookie) = h.setup_active_sso(org_a, "alice@acme.test", "alice").await;

    // Session is marked `sso` and bound to org_a.
    let (st, _, body) = h
        .http(
            Request::get("/auth/session")
                .header(header::COOKIE, &sso_cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let me: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(me["organization"]["id"], json!(org_a));
    assert_eq!(me["session"]["auth_method"], "sso");
    assert_eq!(me["session"]["sso_connection_id"], json!(conn_id));

    // Second sign-in with the same `sub` works.
    h.idp.set_user("sub-alice", "alice@acme.test");
    let (st, loc, cookie2) = h
        .sso_flow(&format!("/auth/sso/start?connection={conn_id}"), None)
        .await;
    assert_eq!(st, StatusCode::FOUND);
    assert_eq!(loc, "/");
    assert!(cookie2.is_some());

    // 1) Unknown email -> /sign-in?sso_error=account, history: not_a_person.
    h.idp.set_user("sub-stranger", "stranger@acme.test");
    let (st1, loc1, c1) = h
        .sso_flow(&format!("/auth/sso/start?connection={conn_id}"), None)
        .await;
    assert_eq!(st1, StatusCode::FOUND);
    assert_eq!(loc1, "/sign-in?sso_error=account");
    assert!(c1.is_none());

    // 2) Person in another company ONLY -> identical browser redirect, history: not_a_person.
    h.idp.set_user("sub-bob", "bob@other.test");
    let (st2, loc2, c2) = h
        .sso_flow(&format!("/auth/sso/start?connection={conn_id}"), None)
        .await;
    assert_eq!(st2, StatusCode::FOUND);
    assert_eq!(loc2, loc1);
    assert!(c2.is_none());

    // 3) Changed `sub` for Alice -> identical browser redirect, history: subject_changed.
    h.idp.set_user("sub-alice-NEW", "alice@acme.test");
    let (st3, loc3, c3) = h
        .sso_flow(&format!("/auth/sso/start?connection={conn_id}"), None)
        .await;
    assert_eq!(st3, StatusCode::FOUND);
    assert_eq!(loc3, loc1);
    assert!(c3.is_none());

    // Verify distinct history words for Admin.
    let hist = commit(
        &h.state,
        &Actor::administrator(org_a, "alice"),
        "sso.history",
        json!({ "limit": 10 }),
    )
    .await
    .unwrap();
    let attempts = hist["result"]["attempts"].as_array().unwrap();
    let outcomes: Vec<(&str, &str)> = attempts
        .iter()
        .take(3)
        .map(|a| {
            (
                a["email"].as_str().unwrap_or(""),
                a["outcome"].as_str().unwrap_or(""),
            )
        })
        .collect();
    assert_eq!(
        outcomes,
        vec![
            ("alice@acme.test", "subject_changed"),
            ("bob@other.test", "not_a_person"),
            ("stranger@acme.test", "not_a_person"),
        ]
    );

    // sso.reset_person lets Alice's new sub bind and sign in.
    commit(
        &h.state,
        &Actor::administrator(org_a, "alice"),
        "sso.reset_person",
        json!({ "actor": "alice" }),
    )
    .await
    .unwrap();
    h.idp.set_user("sub-alice-NEW", "alice@acme.test");
    let (st4, loc4, c4) = h
        .sso_flow(&format!("/auth/sso/start?connection={conn_id}"), None)
        .await;
    assert_eq!(st4, StatusCode::FOUND);
    assert_eq!(loc4, "/");
    assert!(c4.is_some());

    h.db.drop().await;
}

#[tokio::test]
async fn token_validation_rejects_every_misbehavior_and_refetches_jwks_once() {
    let Some(h) = Harness::new().await else {
        return;
    };
    let org = payvy_store::DEFAULT_ORG;
    h.add_person(org, "alice@acme.test", "Alice", "alice", &["admin"])
        .await;
    let (conn_id, _) = h.setup_active_sso(org, "alice@acme.test", "alice").await;
    let start_url = format!("/auth/sso/start?connection={conn_id}");

    let cases: Vec<(&str, Misbehavior)> = vec![
        (
            "bad_signature",
            Misbehavior {
                tamper_signature: true,
                ..Default::default()
            },
        ),
        (
            "alg_none",
            Misbehavior {
                alg_override: Some("none".into()),
                ..Default::default()
            },
        ),
        (
            "hs256_client_secret",
            Misbehavior {
                alg_override: Some("HS256".into()),
                ..Default::default()
            },
        ),
        (
            "wrong_iss",
            Misbehavior {
                claim_iss: Some("https://evil.example".into()),
                ..Default::default()
            },
        ),
        (
            "wrong_aud",
            Misbehavior {
                claim_aud: Some(json!("other-client")),
                ..Default::default()
            },
        ),
        (
            "wrong_azp",
            Misbehavior {
                claim_aud: Some(json!([CLIENT_ID, "second-aud"])),
                claim_azp: Some("other-client".into()),
                ..Default::default()
            },
        ),
        (
            "expired",
            Misbehavior {
                claim_exp_offset_secs: Some(-120),
                ..Default::default()
            },
        ),
        (
            "future_iat",
            Misbehavior {
                claim_iat_offset_secs: Some(120),
                ..Default::default()
            },
        ),
        (
            "wrong_nonce",
            Misbehavior {
                claim_nonce_override: Some(Some("wrong-nonce".into())),
                ..Default::default()
            },
        ),
        (
            "missing_nonce",
            Misbehavior {
                claim_nonce_override: Some(None),
                ..Default::default()
            },
        ),
        (
            "missing_email",
            Misbehavior {
                claim_email_override: Some(None),
                ..Default::default()
            },
        ),
        (
            "unverified_email",
            Misbehavior {
                claim_email_verified: Some(false),
                ..Default::default()
            },
        ),
    ];

    for (label, b) in cases {
        h.idp.set_behavior(b);
        let (st, loc, cookie) = h.sso_flow(&start_url, None).await;
        assert_eq!(st, StatusCode::FOUND, "case={label}");
        assert_eq!(loc, "/sign-in?sso_error=provider", "case={label}");
        assert!(cookie.is_none(), "case={label}");
    }

    // Unknown `kid`: refetches JWKS once (outside cooldown), then refuses;
    // an immediate second attempt with unknown `kid` does NOT refetch again.
    *h.db.clock.lock().unwrap() += Duration::seconds(60);
    h.idp.reset_hits();
    h.idp.set_behavior(Misbehavior {
        kid_override: Some("unknown-kid-99".into()),
        ..Default::default()
    });
    let (_, loc, c) = h.sso_flow(&start_url, None).await;
    assert_eq!(loc, "/sign-in?sso_error=provider");
    assert!(c.is_none());
    assert_eq!(h.idp.jwks_hits(), 1, "unknown kid should refetch JWKS once");

    let (_, loc2, c2) = h.sso_flow(&start_url, None).await;
    assert_eq!(loc2, "/sign-in?sso_error=provider");
    assert!(c2.is_none());
    assert_eq!(
        h.idp.jwks_hits(),
        1,
        "cooldown should prevent immediate refetch"
    );

    // client_secret_post fallback works when discovery lists only client_secret_post.
    h.idp.set_behavior(Misbehavior {
        use_post_client_auth_only: true,
        ..Default::default()
    });
    let (_, loc3, c3) = h.sso_flow(&start_url, None).await;
    assert_eq!(loc3, "/");
    assert!(c3.is_some());

    h.db.drop().await;
}

#[tokio::test]
async fn state_reuse_expiry_unknown_missing_cookie_and_redirects_refused() {
    let Some(h) = Harness::new().await else {
        return;
    };
    let org = payvy_store::DEFAULT_ORG;
    h.add_person(org, "alice@acme.test", "Alice", "alice", &["admin"])
        .await;
    let (conn_id, _) = h.setup_active_sso(org, "alice@acme.test", "alice").await;
    let start_url = format!("/auth/sso/start?connection={conn_id}");

    // Helper to begin an attempt and get (callback_path, bind_cookie).
    let begin = || async {
        let (st, headers, _) = h
            .http(Request::get(&start_url).body(Body::empty()).unwrap())
            .await;
        assert_eq!(st, StatusCode::FOUND);
        let auth_url = headers
            .get(header::LOCATION)
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned();
        let bind_cookie = extract_cookie(&headers, "payvy_sso_bind").unwrap();
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let idp_res = client.get(&auth_url).send().await.unwrap();
        let cb_full = idp_res
            .headers()
            .get(header::LOCATION)
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned();
        let cb_path = cb_full.strip_prefix(APP_URL).unwrap().to_owned();
        (cb_path, bind_cookie)
    };

    // 1) Unknown state -> expired.
    let (st, headers, _) = h
        .http(
            Request::get("/auth/sso/callback?code=abc&state=never-issued")
                .header(header::COOKIE, "payvy_sso_bind=bogus")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(st, StatusCode::FOUND);
    assert_eq!(
        headers.get(header::LOCATION).unwrap(),
        "/sign-in?sso_error=expired"
    );

    // 2) Missing browser cookie -> expired; wrong browser cookie -> expired.
    let (cb_path, bind_cookie) = begin().await;
    let (_, headers, _) = h
        .http(Request::get(&cb_path).body(Body::empty()).unwrap())
        .await;
    assert_eq!(
        headers.get(header::LOCATION).unwrap(),
        "/sign-in?sso_error=expired"
    );

    let (_, headers, _) = h
        .http(
            Request::get(&cb_path)
                .header(header::COOKIE, "payvy_sso_bind=wrong-cookie")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(
        headers.get(header::LOCATION).unwrap(),
        "/sign-in?sso_error=expired"
    );

    // 3) Valid completion, then REUSE of same state -> expired!
    let (_, headers, _) = h
        .http(
            Request::get(&cb_path)
                .header(header::COOKIE, &bind_cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(headers.get(header::LOCATION).unwrap(), "/");
    let (_, headers_reuse, _) = h
        .http(
            Request::get(&cb_path)
                .header(header::COOKIE, &bind_cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(
        headers_reuse.get(header::LOCATION).unwrap(),
        "/sign-in?sso_error=expired"
    );

    // 4) Expired state (clock advanced 11 minutes) -> expired.
    let (cb_exp, bind_exp) = begin().await;
    *h.db.clock.lock().unwrap() += Duration::minutes(11);
    let (_, headers_exp, _) = h
        .http(
            Request::get(&cb_exp)
                .header(header::COOKIE, &bind_exp)
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(
        headers_exp.get(header::LOCATION).unwrap(),
        "/sign-in?sso_error=expired"
    );

    // 5) Discovery issuer mismatch refused on configure AND callback.
    h.idp.set_behavior(Misbehavior {
        discovery_issuer_override: Some("https://wrong-issuer.example".into()),
        ..Default::default()
    });
    let err = confirm(
        &h.state,
        &Actor::administrator(org, "alice"),
        "sso.configure",
        json!({ "issuer": h.idp.issuer, "client_id": CLIENT_ID, "client_secret": CLIENT_SECRET }),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, CommandError::Invalid(_)), "{err}");

    let (_, loc, c) = h.sso_flow(&start_url, None).await;
    assert_eq!(loc, "/sign-in?sso_error=provider");
    assert!(c.is_none());

    // 6) Discovery, JWKS, and token redirects all refused.
    for b in [
        Misbehavior {
            discovery_redirect: true,
            ..Default::default()
        },
        Misbehavior {
            token_redirect: true,
            ..Default::default()
        },
    ] {
        h.idp.set_behavior(b);
        let (_, loc, c) = h.sso_flow(&start_url, None).await;
        assert_eq!(loc, "/sign-in?sso_error=provider");
        assert!(c.is_none());
    }
    // Force JWKS fetch on redirect by advancing past 1h cache TTL.
    *h.db.clock.lock().unwrap() += Duration::hours(2);
    h.idp.set_behavior(Misbehavior {
        jwks_redirect: true,
        ..Default::default()
    });
    let (_, loc, c) = h.sso_flow(&start_url, None).await;
    assert_eq!(loc, "/sign-in?sso_error=provider");
    assert!(c.is_none());

    h.db.drop().await;
}

#[tokio::test]
async fn company_scoping_require_sso_link_suppression_session_hours_and_break_glass() {
    let Some(h) = Harness::new().await else {
        return;
    };
    let org_a = payvy_store::DEFAULT_ORG;
    let org_b = h.db.add_org().await;
    // Alice belongs to BOTH org_a and org_b; Carol belongs ONLY to org_a.
    h.add_person(org_a, "alice@acme.test", "Alice", "alice", &["admin"])
        .await;
    h.add_person(org_b, "alice@acme.test", "Alice", "alice", &["admin"])
        .await;
    h.add_person(org_a, "carol@acme.test", "Carol", "carol", &["ap_clerk"])
        .await;

    let (_, sso_cookie) = h.setup_active_sso(org_a, "alice@acme.test", "alice").await;
    let carol_link_cookie = h.link_sign_in("carol@acme.test", org_a).await;

    // 1) SSO session CANNOT switch to org_b; its /auth/session companies list is empty.
    let (st, _, body) = h
        .http(
            Request::post("/auth/session/switch")
                .header(header::COOKIE, &sso_cookie)
                .header(CLIENT_HEADER, "web")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(json!({ "org_id": org_b }).to_string()))
                .unwrap(),
        )
        .await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    let err: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(err["error"]["code"], "sso_session");

    // 2) Link session CAN still switch between org_a and org_b before require=true.
    let before = h.mails.lock().unwrap().len();
    let (st, _, _) = h
        .http(
            Request::post("/auth/link")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "email": "alice@acme.test" }).to_string(),
                ))
                .unwrap(),
        )
        .await;
    assert_eq!(st, StatusCode::ACCEPTED);
    let mail = loop {
        if h.mails.lock().unwrap().len() > before {
            break h.mails.lock().unwrap().last().unwrap().clone();
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    };
    let at = mail.text.find("#token=").unwrap() + "#token=".len();
    let tok = &mail.text[at..at + 64];
    let (st, _, body) = h
        .http(
            Request::post("/auth/session")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(json!({ "token": tok }).to_string()))
                .unwrap(),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let choice: Value = serde_json::from_slice(&body).unwrap();
    let ticket = choice["ticket"].as_str().unwrap();
    let (st, headers, _) = h
        .http(
            Request::post("/auth/session/choose")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "ticket": ticket, "org_id": org_a }).to_string(),
                ))
                .unwrap(),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let alice_link_cookie = extract_cookie(&headers, "payvy_session").unwrap();

    // Link session can switch to org_b and back to org_a.
    let (st, headers, _) = h
        .http(
            Request::post("/auth/session/switch")
                .header(header::COOKIE, &alice_link_cookie)
                .header(CLIENT_HEADER, "web")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(json!({ "org_id": org_b }).to_string()))
                .unwrap(),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let alice_org_b_cookie = extract_cookie(&headers, "payvy_session").unwrap();
    let (st, headers, _) = h
        .http(
            Request::post("/auth/session/switch")
                .header(header::COOKIE, &alice_org_b_cookie)
                .header(CLIENT_HEADER, "web")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(json!({ "org_id": org_a }).to_string()))
                .unwrap(),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let alice_link_org_a = extract_cookie(&headers, "payvy_session").unwrap();

    // 3) sso.require { required: true } is REFUSED from a link-made session.
    let (st, p) = api_command(
        &h.state,
        &alice_link_org_a,
        "sso.require",
        json!({ "required": true }),
        "preview",
        None,
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN, "{p}");

    // 4) sso.require { required: true } is ACCEPTED from an SSO session.
    let (st, p) = api_command(
        &h.state,
        &sso_cookie,
        "sso.require",
        json!({ "required": true }),
        "preview",
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{p}");
    let ctok = p["confirm_token"].as_str().unwrap();
    let (st, res) = api_command(
        &h.state,
        &sso_cookie,
        "sso.require",
        json!({ "required": true }),
        "commit",
        Some(ctok),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{res}");
    assert!(res["result"]["ended_link_sessions"].as_u64().unwrap() >= 2);

    // 5) Existing link sessions in org_a (Carol + Alice's link session) are ENDED.
    let (st, _, _) = h
        .http(
            Request::get("/auth/session")
                .header(header::COOKIE, &carol_link_cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);

    // 6) Link request for Carol (only in org_a) sends NO mail and returns the
    //    exact same 202 body as for an unknown address.
    let mails_before = h.mails.lock().unwrap().len();
    let (st_known, _, body_known) = h
        .http(
            Request::post("/auth/link")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "email": "carol@acme.test" }).to_string(),
                ))
                .unwrap(),
        )
        .await;
    let (st_unknown, _, body_unknown) = h
        .http(
            Request::post("/auth/link")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "email": "nobody@acme.test" }).to_string(),
                ))
                .unwrap(),
        )
        .await;
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert_eq!(st_known, StatusCode::ACCEPTED);
    assert_eq!(st_unknown, StatusCode::ACCEPTED);
    assert_eq!(body_known, body_unknown);
    assert_eq!(h.mails.lock().unwrap().len(), mails_before);

    // 7) Alice's OTHER company (org_b, no SSO) still works by link, and signs
    //    her directly into org_b (excluding org_a). Switching to org_a is refused.
    let alice_b_cookie = h.link_sign_in("alice@acme.test", org_b).await;
    let (st, _, body) = h
        .http(
            Request::get("/auth/session")
                .header(header::COOKIE, &alice_b_cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let me_b: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(me_b["organization"]["id"], json!(org_b));
    let (st, _, body) = h
        .http(
            Request::post("/auth/session/switch")
                .header(header::COOKIE, &alice_b_cookie)
                .header(CLIENT_HEADER, "web")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(json!({ "org_id": org_a }).to_string()))
                .unwrap(),
        )
        .await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap()["error"]["code"],
        "sso_required"
    );

    // 8) Session hours: set to 2h; after 2h 1m SSO session is refused while
    //    link session (alice_b_cookie) is unaffected.
    commit(
        &h.state,
        &Actor::administrator(org_a, "alice"),
        "sso.set_session_hours",
        json!({ "hours": 2 }),
    )
    .await
    .unwrap();
    *h.db.clock.lock().unwrap() += Duration::hours(2) + Duration::minutes(1);
    let (st_sso, _, _) = h
        .http(
            Request::get("/auth/session")
                .header(header::COOKIE, &sso_cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(st_sso, StatusCode::UNAUTHORIZED);
    let (st_link, _, _) = h
        .http(
            Request::get("/auth/session")
                .header(header::COOKIE, &alice_b_cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(st_link, StatusCode::OK);

    // 9) Break-glass via operator API turns required off and emits sso.disabled.
    let (st, _, body) = h
        .http(
            Request::post("/operator/commands/sso.disable")
                .header(header::AUTHORIZATION, format!("Bearer {OPERATOR_KEY}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "input": { "org_id": org_a, "reason": "IdP outage" } }).to_string(),
                ))
                .unwrap(),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let op_res: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(op_res["result"]["was_required"], true);
    assert_eq!(op_res["events"], json!(["sso.disabled"]));
    // Carol can now sign in by link again!
    let _ = h.link_sign_in("carol@acme.test", org_a).await;

    // 10) Break-glass via CLI (`payvy sso disable --org <id>`): re-activate & require,
    //     then run the real binary against this test DB.
    let (_, sso_cookie2) = h.setup_active_sso(org_a, "alice@acme.test", "alice").await;
    let (_, p2) = api_command(
        &h.state,
        &sso_cookie2,
        "sso.require",
        json!({ "required": true }),
        "preview",
        None,
    )
    .await;
    let (st, _) = api_command(
        &h.state,
        &sso_cookie2,
        "sso.require",
        json!({ "required": true }),
        "commit",
        p2["confirm_token"].as_str(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    let bin = env!("CARGO_BIN_EXE_payvy");
    let out = Command::new(bin)
        .args([
            "sso",
            "disable",
            "--org",
            &org_a.to_string(),
            "--reason",
            "self-hosted recovery",
        ])
        .env("DATABASE_URL", &h.db.app_url)
        .output()
        .expect("run payvy sso disable");
    assert!(
        out.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let cli_json: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(cli_json["connection"]["status"], "disabled");
    assert_eq!(cli_json["connection"]["required"], false);
    assert_eq!(cli_json["was_required"], true);

    h.db.drop().await;
}

#[tokio::test]
async fn secrets_and_provider_errors_never_leak_and_issuer_change_clears_bindings() {
    let Some(h) = Harness::new().await else {
        return;
    };
    let org = payvy_store::DEFAULT_ORG;
    h.add_person(org, "alice@acme.test", "Alice", "alice", &["admin"])
        .await;
    let (conn_id, sso_cookie) = h.setup_active_sso(org, "alice@acme.test", "alice").await;

    // Require SSO so we can verify issuer/client_id change clears `required` AND bindings.
    let (_, p) = api_command(
        &h.state,
        &sso_cookie,
        "sso.require",
        json!({ "required": true }),
        "preview",
        None,
    )
    .await;
    let (st, _) = api_command(
        &h.state,
        &sso_cookie,
        "sso.require",
        json!({ "required": true }),
        "commit",
        p["confirm_token"].as_str(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    // Trigger a provider error whose body contains LEAK_MARKER.
    h.idp.set_behavior(Misbehavior {
        token_error_body: Some(format!("{{\"error\":\"{LEAK_MARKER}\"}}")),
        ..Default::default()
    });
    let (_, loc, _) = h
        .sso_flow(&format!("/auth/sso/start?connection={conn_id}"), None)
        .await;
    assert_eq!(loc, "/sign-in?sso_error=provider");

    // Check sso.get, sso.history, event.list, and raw DB tables for BOTH secret & marker.
    let admin = Actor::administrator(org, "alice");
    let get_res = commit(&h.state, &admin, "sso.get", json!({}))
        .await
        .unwrap();
    let hist_res = commit(&h.state, &admin, "sso.history", json!({}))
        .await
        .unwrap();
    let ev_res = commit(&h.state, &admin, "event.list", json!({}))
        .await
        .unwrap();
    for blob in [
        get_res.to_string(),
        hist_res.to_string(),
        ev_res.to_string(),
    ] {
        assert!(!blob.contains(CLIENT_SECRET), "client_secret leaked in API");
        assert!(!blob.contains(LEAK_MARKER), "provider body leaked in API");
    }

    // Raw DB check across sso_connections, sso_attempts, and events.
    let mut raw = PgConnection::connect(&h.db.app_url).await.unwrap();
    sqlx::query("SELECT set_config('payvy.org_id', $1, false)")
        .bind(org.to_string())
        .execute(&mut raw)
        .await
        .unwrap();
    let conn_row =
        sqlx::query("SELECT client_secret_sealed, last_failure_reason FROM sso_connections")
            .fetch_one(&mut raw)
            .await
            .unwrap();
    let sealed: Vec<u8> = conn_row.get("client_secret_sealed");
    assert!(
        !sealed
            .windows(CLIENT_SECRET.len())
            .any(|w| w == CLIENT_SECRET.as_bytes()),
        "client_secret stored in plaintext"
    );
    let reason: Option<String> = conn_row.get("last_failure_reason");
    assert_eq!(reason.as_deref(), Some("provider_error"));

    let bad_events: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM events WHERE payload::text LIKE $1 OR payload::text LIKE $2",
    )
    .bind(format!("%{CLIENT_SECRET}%"))
    .bind(format!("%{LEAK_MARKER}%"))
    .fetch_one(&mut raw)
    .await
    .unwrap();
    assert_eq!(bad_events, 0);

    let bad_attempts: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM sso_attempts WHERE coalesce(outcome, '') LIKE $1 OR coalesce(email, '') LIKE $1",
    )
    .bind(format!("%{LEAK_MARKER}%"))
    .fetch_one(&mut raw)
    .await
    .unwrap();
    assert_eq!(bad_attempts, 0);

    // Changing client_id clears `required`, puts connection in `draft`, and clears sso_subjects!
    h.idp.set_behavior(Misbehavior::default());
    let reconf = confirm(
        &h.state,
        &admin,
        "sso.configure",
        json!({
            "issuer": h.idp.issuer,
            "client_id": "new-client-id-2",
        }),
    )
    .await
    .unwrap();
    assert_eq!(reconf["result"]["bindings_cleared"], true);
    assert_eq!(reconf["result"]["connection"]["status"], "draft");
    assert_eq!(reconf["result"]["connection"]["required"], false);
    let after_get = commit(&h.state, &admin, "sso.get", json!({}))
        .await
        .unwrap();
    assert!(
        after_get["result"]["bound_people"]
            .as_array()
            .unwrap()
            .is_empty()
    );

    h.db.drop().await;
}

#[tokio::test]
async fn domain_verification_uniqueness_and_non_member_redirect() {
    let Some(h) = Harness::new().await else {
        return;
    };
    let org_a = payvy_store::DEFAULT_ORG;
    let org_b = h.db.add_org().await;
    h.add_person(org_a, "alice@acme.test", "Alice", "alice", &["admin"])
        .await;
    h.add_person(org_b, "bob@beta.test", "Bob", "bob", &["admin"])
        .await;

    let (conn_a, _) = h.setup_active_sso(org_a, "alice@acme.test", "alice").await;
    let admin_a = Actor::administrator(org_a, "alice");
    let admin_b = Actor::administrator(org_b, "bob");

    // Add domain on org_a.
    let added = commit(
        &h.state,
        &admin_a,
        "sso.domain_add",
        json!({ "domain": "acme.test" }),
    )
    .await
    .unwrap();
    let txt = added["result"]["domain"]["txt_record"]
        .as_str()
        .unwrap()
        .to_owned();

    // Unverified domain does NOT redirect on POST /auth/link (returns 202).
    let (st, _, _) = h
        .http(
            Request::post("/auth/link")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "email": "alice@acme.test" }).to_string(),
                ))
                .unwrap(),
        )
        .await;
    assert_eq!(st, StatusCode::ACCEPTED);

    // Verification without DNS record fails.
    let err = commit(
        &h.state,
        &admin_a,
        "sso.domain_verify",
        json!({ "domain": "acme.test" }),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, CommandError::Conflict(_)), "{err}");

    // Publish TXT record and verify!
    h.dns.set("acme.test", vec![txt]);
    let verified = commit(
        &h.state,
        &admin_a,
        "sso.domain_verify",
        json!({ "domain": "acme.test" }),
    )
    .await
    .unwrap();
    assert!(verified["result"]["domain"]["verified_at"].is_string());

    // Non-member email at verified domain STILL redirects to provider (no oracle).
    let (st, _, body) = h
        .http(
            Request::post("/auth/link")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "email": "stranger-not-a-member@acme.test" }).to_string(),
                ))
                .unwrap(),
        )
        .await;
    assert_eq!(st, StatusCode::OK);
    let r: Value = serde_json::from_slice(&body).unwrap();
    let redirect = r["sso_redirect"].as_str().unwrap();
    assert!(redirect.starts_with(&format!("/auth/sso/start?connection={conn_a}")));

    // Asking for an emailed link is still possible for an address at that
    // domain (it may belong to another company that has no SSO), and it
    // answers exactly as it does for any unknown address.
    let (st, _, body) = h
        .http(
            Request::post("/auth/link")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "email": "stranger-not-a-member@acme.test", "by_link": true })
                        .to_string(),
                ))
                .unwrap(),
        )
        .await;
    assert_eq!(st, StatusCode::ACCEPTED);
    let by_link: Value = serde_json::from_slice(&body).unwrap();
    assert!(by_link.get("sso_redirect").is_none());
    let (_, _, unknown) = h
        .http(
            Request::post("/auth/link")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "email": "nobody@elsewhere.test" }).to_string(),
                ))
                .unwrap(),
        )
        .await;
    assert_eq!(by_link, serde_json::from_slice::<Value>(&unknown).unwrap());

    // Second company CANNOT verify the same domain even if it also publishes its TXT record!
    confirm(
        &h.state,
        &admin_b,
        "sso.configure",
        json!({ "issuer": h.idp.issuer, "client_id": CLIENT_ID, "client_secret": CLIENT_SECRET }),
    )
    .await
    .unwrap();
    let added_b = commit(
        &h.state,
        &admin_b,
        "sso.domain_add",
        json!({ "domain": "acme.test" }),
    )
    .await
    .unwrap();
    let txt_b = added_b["result"]["domain"]["txt_record"]
        .as_str()
        .unwrap()
        .to_owned();
    h.dns.set("acme.test", vec![txt_b]);
    let err = commit(
        &h.state,
        &admin_b,
        "sso.domain_verify",
        json!({ "domain": "acme.test" }),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, CommandError::Conflict(_)), "{err}");

    h.db.drop().await;
}

#[tokio::test]
async fn permissions_rls_and_preview_guarantees() {
    let Some(h) = Harness::new().await else {
        return;
    };
    let org_a = payvy_store::DEFAULT_ORG;
    let org_b = h.db.add_org().await;
    h.add_person(org_a, "alice@acme.test", "Alice", "alice", &["admin"])
        .await;
    h.add_person(org_a, "clerk@acme.test", "Clerk", "clerk", &["ap_clerk"])
        .await;
    h.add_person(org_b, "bob@other.test", "Bob", "bob", &["admin"])
        .await;

    // Preview of sso.configure makes ZERO outbound HTTP calls and changes nothing.
    h.idp.reset_hits();
    let prev = commands::run(
        &h.state,
        &Actor::administrator(org_a, "alice"),
        "sso.configure",
        json!({
            "issuer": h.idp.issuer,
            "client_id": CLIENT_ID,
            "client_secret": CLIENT_SECRET,
        }),
        Mode::Preview,
    )
    .await
    .unwrap();
    assert!(prev["confirm_token"].is_string());
    assert_eq!(h.idp.discovery_hits(), 0, "preview must not call discovery");
    assert_eq!(h.idp.token_hits(), 0, "preview must not call token");
    let after_prev = commit(
        &h.state,
        &Actor::administrator(org_a, "alice"),
        "sso.get",
        json!({}),
    )
    .await
    .unwrap();
    assert_eq!(after_prev["result"]["configured"], false);

    // Configure & activate SSO for org_a.
    let (_, sso_cookie) = h.setup_active_sso(org_a, "alice@acme.test", "alice").await;

    // Preview of sso.require and sso.disable change nothing.
    let (st, _) = api_command(
        &h.state,
        &sso_cookie,
        "sso.require",
        json!({ "required": true }),
        "preview",
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let (st, _) = api_command(
        &h.state,
        &sso_cookie,
        "sso.disable",
        json!({}),
        "preview",
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let still_active = commit(
        &h.state,
        &Actor::administrator(org_a, "alice"),
        "sso.get",
        json!({}),
    )
    .await
    .unwrap();
    assert_eq!(still_active["result"]["connection"]["status"], "active");
    assert_eq!(still_active["result"]["connection"]["required"], false);

    // Agent API key refused on sso.get and sso.configure.
    let agent_actor = Actor::agent(org_a, "claude-ap");
    let err = commit(&h.state, &agent_actor, "sso.get", json!({}))
        .await
        .unwrap_err();
    assert!(matches!(err, CommandError::PersonOnly(_)), "{err}");

    // OAuth agent connection refused.
    let mut oauth_agent = Actor::agent(org_a, "oauth-bot");
    oauth_agent.connection_id = Some(Uuid::new_v4());
    let err = commit(&h.state, &oauth_agent, "sso.get", json!({}))
        .await
        .unwrap_err();
    assert!(matches!(err, CommandError::PersonOnly(_)), "{err}");

    // Non-Admin person (ap_clerk) refused.
    let clerk = Actor::person(org_a, "clerk");
    let err = commit(&h.state, &clerk, "sso.get", json!({}))
        .await
        .unwrap_err();
    assert!(matches!(err, CommandError::Forbidden(_)), "{err}");

    // RLS: org_b Admin sees configured=false and cannot touch org_a's connection.
    let org_b_get = commit(
        &h.state,
        &Actor::administrator(org_b, "bob"),
        "sso.get",
        json!({}),
    )
    .await
    .unwrap();
    assert_eq!(org_b_get["result"]["configured"], false);
    let err = confirm(
        &h.state,
        &Actor::administrator(org_b, "bob"),
        "sso.disable",
        json!({}),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, CommandError::NotFound(_)), "{err}");

    h.db.drop().await;
}

#[tokio::test]
async fn hosted_entitlement_gates_configure_and_activate_and_lapse_lifts_required_without_lockout()
{
    let Some(mut h) = Harness::new().await else {
        return;
    };
    h.state = hosted(&h.state);
    let org = payvy_store::DEFAULT_ORG;
    h.add_person(org, "alice@acme.test", "Alice", "alice", &["admin"])
        .await;
    let admin = Actor::administrator(org, "alice");

    // Without `sso` entitlement: sso.configure is refused with NotEntitled.
    let err = commands::run(
        &h.state,
        &admin,
        "sso.configure",
        json!({
            "issuer": h.idp.issuer,
            "client_id": CLIENT_ID,
            "client_secret": CLIENT_SECRET,
        }),
        Mode::Preview,
    )
    .await
    .unwrap_err();
    assert!(matches!(err, CommandError::NotEntitled(_)), "{err}");

    // Grant `sso: true` via operator command.
    payvy_server::operator::run(
        &h.state,
        "entitlement.set",
        json!({ "org_id": org, "reader": true, "payments": true, "sso": true, "version": 1 }),
        Mode::Commit {
            confirm_token: None,
        },
    )
    .await
    .unwrap();

    // Configure, test, activate, and require SSO.
    let (conn_id, sso_cookie) = h.setup_active_sso(org, "alice@acme.test", "alice").await;
    let (_, p) = api_command(
        &h.state,
        &sso_cookie,
        "sso.require",
        json!({ "required": true }),
        "preview",
        None,
    )
    .await;
    let (st, _) = api_command(
        &h.state,
        &sso_cookie,
        "sso.require",
        json!({ "required": true }),
        "commit",
        p["confirm_token"].as_str(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    // Billing lapse (`sso: false`): automatically turns `required` off and emits
    // `sso.required_changed`!
    let lapse = payvy_server::operator::run(
        &h.state,
        "entitlement.set",
        json!({ "org_id": org, "reader": true, "payments": true, "sso": false, "version": 2 }),
        Mode::Commit {
            confirm_token: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(lapse["result"]["sso_required_turned_off"], true);
    assert_eq!(
        lapse["events"],
        json!(["entitlement.set", "sso.required_changed"])
    );

    let after = commit(&h.state, &admin, "sso.get", json!({}))
        .await
        .unwrap();
    assert_eq!(after["result"]["connection"]["required"], false);
    assert_eq!(after["result"]["connection"]["status"], "active");

    // Lapse NEVER blocks existing SSO sign-in!
    h.idp.set_user("sub-alice", "alice@acme.test");
    let (st, loc, cookie) = h
        .sso_flow(&format!("/auth/sso/start?connection={conn_id}"), None)
        .await;
    assert_eq!(st, StatusCode::FOUND);
    assert_eq!(loc, "/");
    assert!(cookie.is_some());

    // Lapse NEVER blocks `sso.disable`!
    let dis = confirm(&h.state, &admin, "sso.disable", json!({}))
        .await
        .unwrap();
    assert_eq!(dis["result"]["connection"]["status"], "disabled");

    // Re-activating after lapse is refused until entitlement is restored.
    let err = commands::run(&h.state, &admin, "sso.activate", json!({}), Mode::Preview)
        .await
        .unwrap_err();
    assert!(matches!(err, CommandError::NotEntitled(_)), "{err}");

    h.db.drop().await;
}
