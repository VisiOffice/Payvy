//! Payment details from the vendor portal (#184): a vendor contact only
//! starts a payee proposal; a person at the company accepts it. Against a
//! real database and a local fake bank (Mercury's invitations, Airwallex's
//! beneficiary form) that never reaches a real one.

use std::sync::{Arc, Mutex};

use axum::Json;
use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, Request, StatusCode, header};
use axum::routing::{get, post};
use http_body_util::BodyExt;
use payvy_server::auth::{Auth, CLIENT_HEADER};
use payvy_server::commands::CommandError;
use payvy_server::mailer::{Mail, Mailer};
use payvy_server::portal::Portal;
use payvy_server::secrets::Sealer;
use payvy_server::{Actor, AirwallexConfig, Bank, payment_worker};
use payvy_store::DEFAULT_ORG;
use serde_json::{Value, json};
use sqlx::Connection;
use tower::ServiceExt;
use uuid::Uuid;

mod common;
use common::{TestDb, agent, commit, confirm, person, vendor};

const MERCURY_TOKEN: &str = "secret-token:mercury_sandbox_good";
const CHECKING: &str = "acc-checking";
const KING: &str = "rcp-king";
const KING_ACCOUNT: &str = "000123456789";
const CLIENT_ID: &str = "fake-client-id-0001";
const API_KEY: &str = "fake-airwallex-api-key-do-not-log";
const TYPED_ACCOUNT: &str = "000987654321";
const TYPED_ROUTING: &str = "121000248";
const SECRETS_KEY: &str = "5a";

// ── A fake bank: Mercury's invitations and Airwallex's beneficiaries ───────

#[derive(Default)]
struct Bank0 {
    invite_posts: Vec<Value>,
    invites: std::collections::HashMap<String, Value>,
    ben_validates: usize,
    ben_creates: Vec<Value>,
    forbid_beneficiaries: bool,
    /// Every create POST, answered or not.
    create_posts: usize,
    /// Create answers 503: unclear.
    unclear_creates: bool,
}

#[derive(Clone, Default)]
struct Fake(Arc<Mutex<Bank0>>);

type Reply = (StatusCode, Json<Value>);

fn mercury_ok(h: &HeaderMap) -> bool {
    h.get("authorization").and_then(|v| v.to_str().ok()) == Some(&format!("Bearer {MERCURY_TOKEN}"))
}

fn airwallex_ok(h: &HeaderMap) -> bool {
    h.get("authorization").and_then(|v| v.to_str().ok()) == Some("Bearer tok-ok")
}

fn no() -> Reply {
    (
        StatusCode::UNAUTHORIZED,
        Json(json!({ "code": "unauthorized", "message": "bad token" })),
    )
}

async fn accounts(h: HeaderMap) -> Reply {
    if !mercury_ok(&h) {
        return no();
    }
    (
        StatusCode::OK,
        Json(json!({ "accounts": [
            { "id": CHECKING, "name": "Ops Checking ••1234", "status": "active", "type": "mercury",
              "kind": "checking", "availableBalance": 52000.5, "canSendRealTimePayments": true }
        ] })),
    )
}

async fn invite_recipient(State(f): State<Fake>, h: HeaderMap, Json(body): Json<Value>) -> Reply {
    if !mercury_ok(&h) {
        return no();
    }
    let mut b = f.0.lock().unwrap();
    b.invite_posts.push(body.clone());
    let id = format!("invite-{}", b.invite_posts.len());
    let invite = json!({ "id": id, "status": "created", "contactEmail": body["contactEmail"],
        "paymentMethods": body["paymentMethods"], "recipientId": null,
        "onboardingUrl": "https://mercury.example/secret-capability" });
    b.invites.insert(id, invite.clone());
    (StatusCode::CREATED, Json(invite))
}

async fn get_invite(State(f): State<Fake>, h: HeaderMap, Path(id): Path<String>) -> Reply {
    if !mercury_ok(&h) {
        return no();
    }
    match f.0.lock().unwrap().invites.get(&id) {
        Some(i) => (StatusCode::OK, Json(i.clone())),
        None => (StatusCode::NOT_FOUND, Json(json!({ "message": "no" }))),
    }
}

async fn recipient(h: HeaderMap, Path(id): Path<String>) -> Reply {
    if !mercury_ok(&h) {
        return no();
    }
    if id != KING {
        return (StatusCode::NOT_FOUND, Json(json!({ "message": "no" })));
    }
    (
        StatusCode::OK,
        Json(
            json!({ "id": KING, "name": "King Environmental", "status": "active",
            "emails": ["ar@kingenv.example"],
            "electronicRoutingInfo": { "accountNumber": KING_ACCOUNT, "routingNumber": "121000248",
                                       "electronicAccountType": "businessChecking" } }),
        ),
    )
}

async fn login(h: HeaderMap) -> Reply {
    let key = h.get("x-api-key").and_then(|v| v.to_str().ok());
    let id = h.get("x-client-id").and_then(|v| v.to_str().ok());
    if key != Some(API_KEY) || id != Some(CLIENT_ID) {
        return no();
    }
    (
        StatusCode::CREATED,
        Json(json!({ "token": "tok-ok", "expires_at": "2099-01-01T00:00:00+0000" })),
    )
}

async fn balances(h: HeaderMap) -> Reply {
    if !airwallex_ok(&h) {
        return no();
    }
    (
        StatusCode::OK,
        Json(json!([{ "currency": "USD", "available_amount": 100.0,
                      "pending_amount": 0, "reserved_amount": 0 }])),
    )
}

async fn financial_transactions(h: HeaderMap) -> Reply {
    if !airwallex_ok(&h) {
        return no();
    }
    (
        StatusCode::OK,
        Json(json!({ "items": [], "has_more": false })),
    )
}

async fn beneficiaries(State(f): State<Fake>, h: HeaderMap) -> Reply {
    if !airwallex_ok(&h) {
        return no();
    }
    let b = f.0.lock().unwrap();
    let items: Vec<Value> = b
        .ben_creates
        .iter()
        .enumerate()
        .map(|(i, body)| made(i + 1, body))
        .collect();
    (
        StatusCode::OK,
        Json(json!({ "items": items, "has_more": false })),
    )
}

fn made(n: usize, body: &Value) -> Value {
    json!({ "id": format!("ben-new-{n}"), "beneficiary": body["beneficiary"],
            "nickname": body["nickname"], "transfer_methods": body["transfer_methods"] })
}

async fn one_beneficiary(State(f): State<Fake>, h: HeaderMap, Path(id): Path<String>) -> Reply {
    if !airwallex_ok(&h) {
        return no();
    }
    let b = f.0.lock().unwrap();
    for (i, body) in b.ben_creates.iter().enumerate() {
        if id == format!("ben-new-{}", i + 1) {
            return (StatusCode::OK, Json(made(i + 1, body)));
        }
    }
    (
        StatusCode::NOT_FOUND,
        Json(json!({ "code": "not_found", "message": "no" })),
    )
}

fn field(path: &str, label: &str, required: bool, pattern: &str) -> Value {
    json!({ "enabled": true, "path": path, "required": required,
            "rule": { "type": "string", "pattern": pattern },
            "field": { "key": path.rsplit('.').next().unwrap(), "label": label, "type": "INPUT",
                       "default": "", "example": "", "description": label } })
}

fn forbidden(f: &Fake) -> Option<Reply> {
    f.0.lock().unwrap().forbid_beneficiaries.then(|| {
        (
            StatusCode::FORBIDDEN,
            Json(json!({ "code": "forbidden", "message": "the key lacks this scope" })),
        )
    })
}

async fn beneficiary_form(State(f): State<Fake>, h: HeaderMap) -> Reply {
    if !airwallex_ok(&h) {
        return no();
    }
    if let Some(r) = forbidden(&f) {
        return r;
    }
    (
        StatusCode::OK,
        Json(
            json!({ "condition": { "local_clearing_system": "ACH" }, "fields": [
            field("beneficiary.bank_details.bank_country_code", "Bank country", true, "US"),
            field("beneficiary.bank_details.account_name", "Account name", true, "^[\\s\\S]{2,200}$"),
            field("beneficiary.address.street_address", "Address", true, "^[\\s\\S]{5,200}$"),
            field("beneficiary.address.city", "City", true, "^[\\s\\S]{1,50}$"),
            field("beneficiary.address.state", "State", true, "US-AZ|US-WA"),
            field("beneficiary.address.postcode", "ZIP code", true, "^[0-9]{5}$"),
            field("nickname", "Nickname", false, ""),
            { "enabled": false, "path": "beneficiary.bank_details.account_routing_type1",
              "required": true, "rule": { "pattern": "^aba$" },
              "field": { "key": "account_routing_type1", "label": "Routing code type",
                         "type": "INPUT", "default": "aba" } },
            field("beneficiary.bank_details.account_routing_value1", "Routing code value", true, "^[0-9]{9}$"),
            field("beneficiary.bank_details.account_number", "Account number", true, "^[0-9]{1,17}$"),
        ] }),
        ),
    )
}

fn ben_errors(body: &Value) -> Vec<Value> {
    let d = &body["beneficiary"]["bank_details"];
    let digits = |v: &Value, n: std::ops::RangeInclusive<usize>| {
        v.as_str()
            .is_some_and(|s| n.contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit()))
    };
    let mut errors = Vec::new();
    if !digits(&d["account_routing_value1"], 9..=9) {
        errors.push(
            json!({ "source": "beneficiary.bank_details.account_routing_value1", "code": "030" }),
        );
    }
    if !digits(&d["account_number"], 1..=17) {
        errors.push(json!({ "source": "beneficiary.bank_details.account_number", "code": "030" }));
    }
    errors
}

async fn validate_beneficiary(
    State(f): State<Fake>,
    h: HeaderMap,
    Json(body): Json<Value>,
) -> Reply {
    if !airwallex_ok(&h) {
        return no();
    }
    if let Some(r) = forbidden(&f) {
        return r;
    }
    f.0.lock().unwrap().ben_validates += 1;
    let errors = ben_errors(&body);
    if !errors.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(
                json!({ "code": "validation_failed", "message": "This is not valid.",
                         "details": { "errors": errors } }),
            ),
        );
    }
    (StatusCode::OK, Json(json!({})))
}

async fn create_beneficiary(State(f): State<Fake>, h: HeaderMap, Json(body): Json<Value>) -> Reply {
    if !airwallex_ok(&h) {
        return no();
    }
    let mut b = f.0.lock().unwrap();
    b.create_posts += 1;
    if b.unclear_creates {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "code": "unavailable", "message": "try later" })),
        );
    }
    b.ben_creates.push(body.clone());
    (StatusCode::CREATED, Json(made(b.ben_creates.len(), &body)))
}

async fn fake_bank() -> (Fake, String) {
    let fake = Fake::default();
    let app = axum::Router::new()
        .route("/accounts", get(accounts))
        .route("/recipients/invites", post(invite_recipient))
        .route("/recipients/invites/{id}", get(get_invite))
        .route("/recipient/{id}", get(recipient))
        .route("/authentication/login", post(login))
        .route("/balances/current", get(balances))
        .route("/financial_transactions", get(financial_transactions))
        .route("/beneficiaries", get(beneficiaries))
        .route("/beneficiaries/{id}", get(one_beneficiary))
        .route("/beneficiary_form_schemas/generate", post(beneficiary_form))
        .route("/beneficiaries/validate", post(validate_beneficiary))
        .route("/beneficiaries/create", post(create_beneficiary))
        .with_state(fake.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (fake, format!("http://{addr}"))
}

// ── Harness ─────────────────────────────────────────────────────────────────

struct World {
    db: TestDb,
    fake: Fake,
    sent: Arc<Mutex<Vec<Mail>>>,
}

/// A company that requires a person to accept bank details vendors enter
/// (today's flow before #234).
async fn world() -> Option<World> {
    world_with(true).await
}

/// A company with the default: vendors' details take effect at once.
async fn world_auto() -> Option<World> {
    world_with(false).await
}

async fn world_with(require_payee_approval: bool) -> Option<World> {
    let mut db = TestDb::new().await?;
    let (fake, base) = fake_bank().await;
    let sent = Arc::new(Mutex::new(Vec::new()));
    db.state = db
        .state
        .clone()
        .with_auth(Auth::new(
            "https://app.example.com",
            Mailer::Memory(sent.clone()),
        ))
        .with_portal(Portal::new("https://vendors.example.com").unwrap())
        .with_bank(Bank {
            ramp: None,
            sealer: Sealer::from_hex(&SECRETS_KEY.repeat(32)).unwrap(),
            mercury_production: base.clone(),
            mercury_sandbox: base.clone(),
            rho_production: base.clone(),
            rho_sandbox: base.clone(),
            airwallex: AirwallexConfig::at(&base),
            webhook_base: None,
            outbound_ips: vec![],
        });
    commit(
        &db.state,
        &person("robert"),
        "vendor_portal.configure",
        json!({ "enabled": true }),
    )
    .await
    .unwrap();
    if require_payee_approval {
        commit(
            &db.state,
            &person("robert"),
            "vendor_portal.configure",
            json!({ "enabled": true, "require_payee_approval": true }),
        )
        .await
        .unwrap();
    }
    Some(World { db, fake, sent })
}

async fn connect_mercury(w: &World) {
    commit(
        &w.db.state,
        &person("robert"),
        "bank.connect",
        json!({ "provider": "mercury", "token": MERCURY_TOKEN, "mode": "request",
                "account_id": CHECKING }),
    )
    .await
    .unwrap();
}

async fn connect_airwallex(w: &World) {
    commit(
        &w.db.state,
        &person("robert"),
        "bank.connect",
        json!({ "provider": "airwallex", "client_id": CLIENT_ID, "api_key": API_KEY,
                "environment": "sandbox" }),
    )
    .await
    .unwrap();
}

async fn add_contact(w: &World, vendor_id: &str, email: &str) -> String {
    commit(
        &w.db.state,
        &person("robert"),
        "vendor.contact_add",
        json!({ "vendor_id": vendor_id, "email": email, "name": "Pat Vendor" }),
    )
    .await
    .unwrap()["result"]["contact"]["id"]
        .as_str()
        .unwrap()
        .to_owned()
}

fn uuid(s: &str) -> Uuid {
    s.parse().unwrap()
}

fn contact(vendor_id: &str, contact_id: &str) -> Actor {
    Actor::vendor_contact(DEFAULT_ORG, uuid(vendor_id), uuid(contact_id))
}

async fn run(w: &World, who: &Actor, name: &str, input: Value) -> Result<Value, CommandError> {
    commit(&w.db.state, who, name, input)
        .await
        .map(|out| out["result"].clone())
}

/// Waits for mail sent after a commit.
async fn mails(sent: &Arc<Mutex<Vec<Mail>>>, n: usize) -> Vec<Mail> {
    for _ in 0..100 {
        if sent.lock().unwrap().len() >= n {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    sent.lock().unwrap().clone()
}

/// A connection that reads the default company's rows.
async fn conn(w: &World) -> sqlx::PgConnection {
    let mut conn = sqlx::PgConnection::connect(&w.db.app_url).await.unwrap();
    sqlx::query("SELECT set_config('payvy.org_id', $1, false)")
        .bind(DEFAULT_ORG.to_string())
        .execute(&mut conn)
        .await
        .unwrap();
    conn
}

async fn events(w: &World, kind: &str) -> Vec<Value> {
    let mut conn = conn(w).await;
    sqlx::query_scalar::<_, Value>(
        "SELECT jsonb_build_object('actor', actor, 'payload', payload) FROM events
          WHERE kind = $1 ORDER BY id",
    )
    .bind(kind)
    .fetch_all(&mut conn)
    .await
    .unwrap()
}

async fn all_events_text(w: &World) -> String {
    let mut conn = conn(w).await;
    let rows: Vec<Value> = sqlx::query_scalar("SELECT payload FROM events ORDER BY id")
        .fetch_all(&mut conn)
        .await
        .unwrap();
    serde_json::to_string(&rows).unwrap()
}

fn typed_fields() -> Value {
    json!({
        "beneficiary.bank_details.account_name": "Acme Supply LLC",
        "beneficiary.bank_details.account_routing_value1": TYPED_ROUTING,
        "beneficiary.bank_details.account_number": TYPED_ACCOUNT,
        "beneficiary.address.street_address": "1 Main Street",
        "beneficiary.address.city": "Mesa",
        "beneficiary.address.state": "US-AZ",
        "beneficiary.address.postcode": "85201",
    })
}

fn clean(text: &str) {
    for secret in [
        TYPED_ACCOUNT,
        TYPED_ROUTING,
        KING_ACCOUNT,
        API_KEY,
        "secret-capability",
    ] {
        assert!(!text.contains(secret), "{secret} leaked: {text}");
    }
}

// ── Mercury: the bank's own page ────────────────────────────────────────────

#[tokio::test]
async fn on_mercury_the_bank_asks_and_a_person_accepts() {
    let Some(w) = world().await else { return };
    connect_mercury(&w).await;
    let v = vendor(&w.db.state, &person("robert"), "King Environmental").await;
    let pat = add_contact(&w, &v, "pat@king.example").await;
    let sam = add_contact(&w, &v, "sam@king.example").await;
    commit(
        &w.db.state,
        &person("robert"),
        "vendor.set_remittance_email",
        json!({ "vendor_id": v, "email": "AR@king.example" }),
    )
    .await
    .unwrap();
    let as_pat = contact(&v, &pat);

    let start = run(&w, &as_pat, "portal.payment_details", json!({}))
        .await
        .unwrap();
    assert_eq!(start["way"], "bank_invite");
    assert_eq!(start["details"], json!([]));
    assert_eq!(start["remaining_today"], 3);

    // Mercury emails the signed-in contact its own page.
    let out = run(&w, &as_pat, "portal.payment_details_invite", json!({}))
        .await
        .unwrap();
    assert_eq!(out["details"]["status"], "at_bank");
    assert_eq!(out["details"]["method"], "ACH");
    assert!(out["details"].get("account").is_none());
    let posts = w.fake.0.lock().unwrap().invite_posts.clone();
    assert_eq!(posts.len(), 1);
    assert_eq!(posts[0]["contactEmail"], "pat@king.example");
    assert_eq!(posts[0]["paymentMethods"], json!(["ach"]));
    clean(&out.to_string());

    // One open at a time; nothing more goes to Mercury.
    assert!(matches!(
        run(&w, &as_pat, "portal.payment_details_invite", json!({})).await,
        Err(CommandError::Conflict(_))
    ));
    assert_eq!(w.fake.0.lock().unwrap().invite_posts.len(), 1);

    // The vendor finishes on Mercury's page; the checker proposes the payee
    // as coming from the vendor contact.
    {
        let mut b = w.fake.0.lock().unwrap();
        let i = b.invites.get_mut("invite-1").unwrap();
        i["status"] = json!("completed");
        i["recipientId"] = json!(KING);
    }
    assert_eq!(payment_worker::check_invites(&w.db.state).await.unwrap(), 1);
    let inbox = run(&w, &person("robert"), "inbox.get", json!({}))
        .await
        .unwrap();
    let change = &inbox["payee_changes"][0]["proposal"];
    assert_eq!(change["originated_by"], format!("vendor_contact:{pat}"));
    assert_eq!(change["origin"], format!("vendor_contact:{pat}"));
    assert_eq!(change["from_vendor_portal"], true);
    assert!(
        change["confirm_by_phone"]
            .as_str()
            .unwrap()
            .contains("already had on file")
    );
    let proposal = change["id"].as_str().unwrap().to_owned();
    // The person accepting sees who the change email would go to.
    let mut notice_to: Vec<&str> = change["change_notice_to"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    notice_to.sort();
    assert_eq!(notice_to, ["ar@king.example", "sam@king.example"]);

    let pending = run(&w, &as_pat, "portal.payment_details", json!({}))
        .await
        .unwrap();
    assert_eq!(pending["details"][0]["status"], "pending");
    assert_eq!(pending["details"][0]["label"], "Pending review by Default");
    assert!(pending["details"][0].get("account").is_none());
    assert_eq!(pending["open"], out["details"]["id"]);

    // A vendor contact never accepts, and an agent can't either.
    assert!(
        run(
            &w,
            &as_pat,
            "vendor.accept_payee",
            json!({ "proposal_id": proposal })
        )
        .await
        .is_err()
    );
    assert!(matches!(
        run(
            &w,
            &agent("bot"),
            "vendor.accept_payee",
            json!({ "proposal_id": proposal })
        )
        .await,
        Err(CommandError::PersonOnly(_))
    ));

    // A person accepts: the other contact and the remittance address hear,
    // with no link; the contact who sent it doesn't need telling.
    let before = w.sent.lock().unwrap().len();
    run(
        &w,
        &person("robert"),
        "vendor.accept_payee",
        json!({ "proposal_id": proposal }),
    )
    .await
    .unwrap();
    let got = mails(&w.sent, before + 2).await;
    let notices: Vec<&Mail> = got[before..].iter().collect();
    let mut to: Vec<&str> = notices.iter().map(|m| m.to.as_str()).collect();
    to.sort();
    assert_eq!(to, ["ar@king.example", "sam@king.example"]);
    for m in &notices {
        assert!(
            m.subject
                .contains("payment details at Default were changed")
        );
        assert!(m.text.contains("call Default"), "{}", m.text);
        assert!(!m.text.contains("http"), "no link: {}", m.text);
        assert!(!m.html.as_deref().unwrap().contains("href"), "no link");
        assert!(!m.text.contains("6789"), "no account: {}", m.text);
    }
    let _ = sam;
    let notice = events(&w, "vendor.payment_change_notice").await;
    assert_eq!(notice.len(), 1);
    assert_eq!(notice[0]["payload"]["recipients"], 2);

    let done = run(&w, &as_pat, "portal.payment_details", json!({}))
        .await
        .unwrap();
    assert_eq!(done["details"][0]["status"], "accepted");
    assert_eq!(done["details"][0]["account"], "••6789");
    assert!(done["open"].is_null());
    clean(&done.to_string());
    clean(&all_events_text(&w).await);

    let submitted = events(&w, "vendor.portal_payment_details_submitted").await;
    assert_eq!(submitted.len(), 1);
    assert_eq!(submitted[0]["actor"], format!("vendor_contact:{pat}"));
    w.db.drop().await;
}

#[tokio::test]
async fn a_person_can_accept_without_emailing_the_vendor() {
    let Some(w) = world().await else { return };
    connect_mercury(&w).await;
    let v = vendor(&w.db.state, &person("robert"), "King Environmental").await;
    let pat = add_contact(&w, &v, "pat@king.example").await;
    add_contact(&w, &v, "sam@king.example").await;
    let as_pat = contact(&v, &pat);
    run(&w, &as_pat, "portal.payment_details_invite", json!({}))
        .await
        .unwrap();
    {
        let mut b = w.fake.0.lock().unwrap();
        let i = b.invites.get_mut("invite-1").unwrap();
        i["status"] = json!("completed");
        i["recipientId"] = json!(KING);
    }
    payment_worker::check_invites(&w.db.state).await.unwrap();
    let inbox = run(&w, &person("robert"), "inbox.get", json!({}))
        .await
        .unwrap();
    let change = &inbox["payee_changes"][0]["proposal"];
    assert_eq!(change["change_notice_to"], json!(["sam@king.example"]));
    let proposal = change["id"].as_str().unwrap().to_owned();

    let before = w.sent.lock().unwrap().len();
    run(
        &w,
        &person("robert"),
        "vendor.accept_payee",
        json!({ "proposal_id": proposal, "notify_vendor": false }),
    )
    .await
    .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert_eq!(w.sent.lock().unwrap().len(), before, "no email went out");
    assert!(events(&w, "vendor.payment_change_notice").await.is_empty());
    let accepted = events(&w, "vendor.payee_accepted").await;
    assert_eq!(accepted[0]["payload"]["notify_vendor"], false);
    w.db.drop().await;
}

#[tokio::test]
async fn a_declined_invitation_proposal_reads_declined_and_a_new_one_can_start() {
    let Some(w) = world().await else { return };
    connect_mercury(&w).await;
    let v = vendor(&w.db.state, &person("robert"), "King Environmental").await;
    let pat = add_contact(&w, &v, "pat@king.example").await;
    let as_pat = contact(&v, &pat);
    run(&w, &as_pat, "portal.payment_details_invite", json!({}))
        .await
        .unwrap();
    {
        let mut b = w.fake.0.lock().unwrap();
        let i = b.invites.get_mut("invite-1").unwrap();
        i["status"] = json!("completed");
        i["recipientId"] = json!(KING);
    }
    payment_worker::check_invites(&w.db.state).await.unwrap();
    let detail = run(
        &w,
        &person("robert"),
        "vendor.get",
        json!({ "vendor_id": v }),
    )
    .await
    .unwrap();
    let row = &detail["portal_payment_details"][0];
    assert_eq!(row["route"], "bank_invite");
    assert_eq!(row["status"], "pending");
    assert_eq!(
        row["can_decline"], false,
        "a proposal is declined as a payee"
    );
    let proposal = row["proposal_id"].as_str().unwrap().to_owned();
    // The held-details decline doesn't apply to a bank invitation.
    assert!(matches!(
        run(
            &w,
            &person("robert"),
            "vendor.decline_portal_details",
            json!({ "details_id": row["id"] })
        )
        .await,
        Err(CommandError::Invalid(_))
    ));
    run(
        &w,
        &person("robert"),
        "vendor.decline_payee",
        json!({ "proposal_id": proposal, "reason": "called them: not theirs" }),
    )
    .await
    .unwrap();
    let seen = run(&w, &as_pat, "portal.payment_details", json!({}))
        .await
        .unwrap();
    assert_eq!(seen["details"][0]["status"], "declined");
    assert_eq!(seen["details"][0]["label"], "Declined");
    assert!(!seen.to_string().contains("not theirs"), "no reason shown");
    assert!(seen["details"][0].get("account").is_none());
    // Declined is closed: the vendor may start again.
    run(&w, &as_pat, "portal.payment_details_invite", json!({}))
        .await
        .unwrap();
    assert_eq!(w.fake.0.lock().unwrap().invite_posts.len(), 2);
    w.db.drop().await;
}

// ── Airwallex: Airwallex's form, sealed and held for a person ──────────────

async fn sealed_of(w: &World, id: &str) -> Option<Vec<u8>> {
    let mut conn = conn(w).await;
    sqlx::query_scalar("SELECT details_sealed FROM portal_payment_details WHERE id = $1")
        .bind(uuid(id))
        .fetch_one(&mut conn)
        .await
        .unwrap()
}

#[tokio::test]
async fn on_airwallex_details_are_checked_sealed_and_held_for_a_person() {
    let Some(w) = world().await else { return };
    connect_airwallex(&w).await;
    let v = vendor(&w.db.state, &person("robert"), "Acme Supply").await;
    let pat = add_contact(&w, &v, "pat@acme.example").await;
    let as_pat = contact(&v, &pat);

    let start = run(&w, &as_pat, "portal.payment_details", json!({}))
        .await
        .unwrap();
    assert_eq!(start["way"], "form");
    let form = run(&w, &as_pat, "portal.payment_details_form", json!({}))
        .await
        .unwrap();
    let paths: Vec<&str> = form["fields"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["path"].as_str().unwrap())
        .collect();
    assert!(paths.contains(&"beneficiary.bank_details.account_number"));
    assert!(
        !paths.contains(&"beneficiary.bank_details.bank_country_code"),
        "Payvy sets it"
    );
    assert!(
        !paths.contains(&"beneficiary.bank_details.account_routing_type1"),
        "disabled"
    );
    // The Mercury way isn't this company's.
    assert!(matches!(
        run(&w, &as_pat, "portal.payment_details_invite", json!({})).await,
        Err(CommandError::Conflict(_))
    ));

    // Wrong details: every problem at once, nothing kept.
    let mut bad = typed_fields();
    bad["beneficiary.bank_details.account_routing_value1"] = json!("12345");
    let err = run(
        &w,
        &as_pat,
        "portal.payment_details_submit",
        json!({ "fields": bad }),
    )
    .await
    .unwrap_err();
    let CommandError::Invalid(m) = &err else {
        panic!("{err:?}")
    };
    assert!(m.contains("Routing code value"), "{m}");
    clean(m);
    let missing = run(
        &w,
        &as_pat,
        "portal.payment_details_submit",
        json!({ "fields": { "beneficiary.bank_details.account_number": TYPED_ACCOUNT } }),
    )
    .await
    .unwrap_err();
    assert!(matches!(missing, CommandError::Invalid(_)));
    clean(&missing.to_string());

    // Good details: checked with Airwallex, which creates nothing; sealed.
    let out = run(
        &w,
        &as_pat,
        "portal.payment_details_submit",
        json!({ "fields": typed_fields() }),
    )
    .await
    .unwrap();
    clean(&out.to_string());
    assert_eq!(out["details"]["status"], "pending");
    assert_eq!(out["details"]["label"], "Pending review by Default");
    assert!(out["details"].get("account").is_none());
    assert!(w.fake.0.lock().unwrap().ben_validates >= 1);
    assert!(w.fake.0.lock().unwrap().ben_creates.is_empty());
    let id = out["details"]["id"].as_str().unwrap().to_owned();
    let sealed = sealed_of(&w, &id).await.expect("held sealed");
    assert!(
        !String::from_utf8_lossy(&sealed).contains(TYPED_ACCOUNT),
        "sealed, not plain"
    );
    // #213 opens them with the same key and purpose.
    let opened = Sealer::from_hex(&SECRETS_KEY.repeat(32))
        .unwrap()
        .open(
            DEFAULT_ORG,
            &format!("portal_payment_details:{id}"),
            &sealed,
        )
        .unwrap();
    let held: Value = serde_json::from_str(&opened).unwrap();
    assert_eq!(held["method"], "ach");
    assert_eq!(held["entity_type"], "company");
    assert_eq!(
        held["values"]["beneficiary.bank_details.account_number"],
        TYPED_ACCOUNT
    );
    assert_eq!(
        held["values"]["beneficiary.bank_details.account_routing_type1"],
        "aba"
    );
    clean(&all_events_text(&w).await);

    // A person sees it waiting, masked, with the phone advice.
    let inbox = run(&w, &person("robert"), "inbox.get", json!({}))
        .await
        .unwrap();
    let waiting = &inbox["portal_payment_details"][0];
    assert_eq!(waiting["destination"], "USD ACH ••4321");
    assert_eq!(waiting["last_four"], "4321");
    assert_eq!(waiting["vendor_name"], "Acme Supply");
    assert_eq!(waiting["can_decline"], true);
    assert!(
        waiting["next"]
            .as_str()
            .unwrap()
            .contains("already had on file")
    );
    clean(&inbox.to_string());

    // Only a person declines; the sealed details go at once.
    assert!(matches!(
        run(
            &w,
            &agent("bot"),
            "vendor.decline_portal_details",
            json!({ "details_id": id })
        )
        .await,
        Err(CommandError::PersonOnly(_))
    ));
    assert!(
        run(
            &w,
            &as_pat,
            "vendor.decline_portal_details",
            json!({ "details_id": id })
        )
        .await
        .is_err()
    );
    let declined = run(
        &w,
        &person("robert"),
        "vendor.decline_portal_details",
        json!({ "details_id": id, "reason": "name doesn't match the W-9" }),
    )
    .await
    .unwrap();
    assert_eq!(declined["details"]["status"], "declined");
    assert_eq!(declined["details"]["holding"], false);
    assert!(sealed_of(&w, &id).await.is_none());
    assert!(matches!(
        run(
            &w,
            &person("robert"),
            "vendor.decline_portal_details",
            json!({ "details_id": id })
        )
        .await,
        Err(CommandError::Conflict(_))
    ));
    let seen = run(&w, &as_pat, "portal.payment_details", json!({}))
        .await
        .unwrap();
    assert_eq!(seen["details"][0]["status"], "declined");
    assert!(!seen.to_string().contains("W-9"), "no reason shown");
    assert_eq!(
        events(&w, "vendor.portal_payment_details_declined")
            .await
            .len(),
        1
    );

    // A newer submission replaces an open one; three a day.
    let second = run(
        &w,
        &as_pat,
        "portal.payment_details_submit",
        json!({ "fields": typed_fields() }),
    )
    .await
    .unwrap();
    let second_id = second["details"]["id"].as_str().unwrap().to_owned();
    run(
        &w,
        &as_pat,
        "portal.payment_details_submit",
        json!({ "fields": typed_fields() }),
    )
    .await
    .unwrap();
    assert!(sealed_of(&w, &second_id).await.is_none());
    let seen = run(&w, &as_pat, "portal.payment_details", json!({}))
        .await
        .unwrap();
    let replaced = seen["details"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["id"] == second_id.as_str())
        .unwrap();
    assert_eq!(replaced["status"], "replaced");
    assert_eq!(seen["remaining_today"], 0);
    assert!(matches!(
        run(
            &w,
            &as_pat,
            "portal.payment_details_submit",
            json!({ "fields": typed_fields() })
        )
        .await,
        Err(CommandError::Conflict(_))
    ));
    // Unknown input is refused.
    assert!(
        run(
            &w,
            &as_pat,
            "portal.payment_details_submit",
            json!({ "fields": {}, "vendor_id": v })
        )
        .await
        .is_err()
    );
    w.db.drop().await;
}

#[tokio::test]
async fn held_details_expire_and_close_when_a_person_accepts_the_same_account() {
    let Some(w) = world().await else { return };
    connect_airwallex(&w).await;
    let v = vendor(&w.db.state, &person("robert"), "Acme Supply").await;
    let pat = add_contact(&w, &v, "pat@acme.example").await;
    let sam = add_contact(&w, &v, "sam@acme.example").await;
    let as_pat = contact(&v, &pat);
    let first = run(
        &w,
        &as_pat,
        "portal.payment_details_submit",
        json!({ "fields": typed_fields() }),
    )
    .await
    .unwrap();
    let first_id = first["details"]["id"].as_str().unwrap().to_owned();

    // Thirty days on, Payvy lets them go.
    w.db.advance(29);
    assert_eq!(
        payvy_server::commands::portal_payee::expire(&w.db.state)
            .await
            .unwrap(),
        0
    );
    w.db.advance(2);
    assert_eq!(
        payvy_server::commands::portal_payee::expire(&w.db.state)
            .await
            .unwrap(),
        1
    );
    assert!(sealed_of(&w, &first_id).await.is_none());
    let seen = run(&w, &as_pat, "portal.payment_details", json!({}))
        .await
        .unwrap();
    assert_eq!(seen["details"][0]["status"], "expired");
    let expired = events(&w, "vendor.portal_payment_details_expired").await;
    assert_eq!(expired.len(), 1);
    assert_eq!(expired[0]["actor"], "payvy");

    // Sent again. A person calls the vendor at a number on file, enters the
    // same details, and accepts them: the held details close as accepted.
    let again = run(
        &w,
        &as_pat,
        "portal.payment_details_submit",
        json!({ "fields": typed_fields() }),
    )
    .await
    .unwrap();
    let again_id = again["details"]["id"].as_str().unwrap().to_owned();
    let made = confirm(
        &w.db.state,
        &person("robert"),
        "vendor.create_recipient",
        json!({ "vendor_id": v, "method": "ach", "entity_type": "company",
                "fields": typed_fields() }),
    )
    .await
    .unwrap();
    let proposal = made["result"]["proposal"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let before = w.sent.lock().unwrap().len();
    run(
        &w,
        &person("ann"),
        "vendor.accept_payee",
        json!({ "proposal_id": proposal }),
    )
    .await
    .unwrap();
    assert!(sealed_of(&w, &again_id).await.is_none());
    let seen = run(&w, &as_pat, "portal.payment_details", json!({}))
        .await
        .unwrap();
    assert_eq!(seen["details"][0]["status"], "accepted");
    assert_eq!(seen["details"][0]["account"], "••4321");
    assert_eq!(
        events(&w, "vendor.portal_payment_details_accepted")
            .await
            .len(),
        1
    );
    // Not from the portal this time, so every contact hears.
    let got = mails(&w.sent, before + 2).await;
    let mut to: Vec<&str> = got[before..].iter().map(|m| m.to.as_str()).collect();
    to.sort();
    assert_eq!(to, ["pat@acme.example", "sam@acme.example"]);
    let _ = sam;
    clean(&all_events_text(&w).await);
    w.db.drop().await;
}

#[tokio::test]
async fn a_key_without_beneficiaries_write_or_no_bank_means_contact_the_company() {
    let Some(w) = world().await else { return };
    let v = vendor(&w.db.state, &person("robert"), "Acme Supply").await;
    let pat = add_contact(&w, &v, "pat@acme.example").await;
    let as_pat = contact(&v, &pat);
    // No bank.
    let seen = run(&w, &as_pat, "portal.payment_details", json!({}))
        .await
        .unwrap();
    assert_eq!(seen["way"], "unavailable");
    for name in [
        "portal.payment_details_invite",
        "portal.payment_details_form",
    ] {
        let err = run(&w, &as_pat, name, json!({})).await.unwrap_err();
        assert!(err.to_string().contains("contact them"), "{name}: {err}");
    }
    // Airwallex refuses the key: the vendor is told to contact the company,
    // never about the key.
    connect_airwallex(&w).await;
    w.fake.0.lock().unwrap().forbid_beneficiaries = true;
    let err = run(
        &w,
        &as_pat,
        "portal.payment_details_submit",
        json!({ "fields": typed_fields() }),
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("contact them"), "{err}");
    assert!(!err.to_string().contains("Beneficiaries"), "{err}");
    let seen = run(&w, &as_pat, "portal.payment_details", json!({}))
        .await
        .unwrap();
    assert_eq!(seen["way"], "unavailable", "the refusal is remembered");
    assert_eq!(seen["details"], json!([]));
    w.db.drop().await;
}

// ── The wall: (org, vendor) scope, actors, routes ───────────────────────────

#[tokio::test]
async fn details_stay_with_their_vendor_and_company() {
    let Some(w) = world().await else { return };
    connect_airwallex(&w).await;
    let a = vendor(&w.db.state, &person("robert"), "Acme Supply").await;
    let b = vendor(&w.db.state, &person("robert"), "Bolt Hardware").await;
    let pat = add_contact(&w, &a, "pat@acme.example").await;
    let bo = add_contact(&w, &b, "bo@bolt.example").await;
    let out = run(
        &w,
        &contact(&a, &pat),
        "portal.payment_details_submit",
        json!({ "fields": typed_fields() }),
    )
    .await
    .unwrap();
    let id = out["details"]["id"].as_str().unwrap().to_owned();

    // Another vendor's contact sees none of it.
    let theirs = run(&w, &contact(&b, &bo), "portal.payment_details", json!({}))
        .await
        .unwrap();
    assert_eq!(theirs["details"], json!([]));
    // A contact's ids moved onto another vendor or company get nothing.
    let other = w.db.add_org().await;
    for forged in [
        contact(&b, &pat),
        Actor::vendor_contact(other, uuid(&a), uuid(&pat)),
        Actor::vendor_contact(DEFAULT_ORG, uuid(&a), Uuid::new_v4()),
    ] {
        assert!(matches!(
            run(&w, &forged, "portal.payment_details", json!({})).await,
            Err(CommandError::Forbidden(_))
        ));
        assert!(matches!(
            run(
                &w,
                &forged,
                "portal.payment_details_submit",
                json!({ "fields": typed_fields() })
            )
            .await,
            Err(CommandError::Forbidden(_))
        ));
    }
    // People and agents never run portal commands.
    for who in [person("robert"), agent("bot")] {
        for name in [
            "portal.payment_details",
            "portal.payment_details_form",
            "portal.payment_details_invite",
            "portal.payment_details_submit",
        ] {
            assert!(
                run(&w, &who, name, json!({ "fields": {} })).await.is_err(),
                "{name}"
            );
        }
    }
    // Another company can't decline (or see) them.
    let them = Actor::administrator(other, "admin");
    assert!(matches!(
        run(
            &w,
            &them,
            "vendor.decline_portal_details",
            json!({ "details_id": id })
        )
        .await,
        Err(CommandError::NotFound(_))
    ));
    assert!(matches!(
        run(
            &w,
            &person("robert"),
            "vendor.decline_portal_details",
            json!({ "details_id": Uuid::new_v4() })
        )
        .await,
        Err(CommandError::NotFound(_))
    ));
    // The table is isolated by company in the database too.
    let mut conn = sqlx::PgConnection::connect(&w.db.app_url).await.unwrap();
    let (enabled, forced): (bool, bool) = sqlx::query_as(
        "SELECT relrowsecurity, relforcerowsecurity FROM pg_class WHERE relname = 'portal_payment_details'",
    )
    .fetch_one(&mut conn)
    .await
    .unwrap();
    assert!(enabled && forced);
    w.db.drop().await;
}

#[tokio::test]
async fn the_portal_route_runs_it_for_the_signed_in_contact() {
    let Some(w) = world().await else { return };
    connect_airwallex(&w).await;
    let v = vendor(&w.db.state, &person("robert"), "Acme Supply").await;
    let pat = add_contact(&w, &v, "pat@acme.example").await;
    commit(
        &w.db.state,
        &person("robert"),
        "vendor.portal_invite",
        json!({ "contact_id": pat }),
    )
    .await
    .unwrap();
    let mail = mails(&w.sent, 1).await.remove(0);
    let at = mail.text.find("#token=").unwrap() + "#token=".len();
    let token = &mail.text[at..at + 64];
    let app = payvy_server::router(w.db.state.clone());
    let res = app
        .clone()
        .oneshot(
            Request::post("/portal/auth/session")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(json!({ "token": token }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let cookie = res
        .headers()
        .get(header::SET_COOKIE)
        .unwrap()
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    let res = app
        .oneshot(
            Request::post("/portal/api/commands/portal.payment_details_submit")
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::COOKIE, &cookie)
                .header(CLIENT_HEADER, "portal")
                .body(Body::from(
                    json!({ "input": { "fields": typed_fields() } }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body = res.into_body().collect().await.unwrap().to_bytes();
    let text = String::from_utf8_lossy(&body);
    clean(&text);
    let out: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(out["result"]["details"]["status"], "pending");
    w.db.drop().await;
}

// ── #234: details take effect without a person, unless the company says ────

/// The vendor's active payee: (destination, decided_by, origin).
async fn active_payee(w: &World, vendor_id: &str) -> Option<(String, String, String)> {
    let mut conn = conn(w).await;
    sqlx::query_as(
        "SELECT destination, decided_by, COALESCE(originated_by, proposed_by) FROM vendor_payees
          WHERE vendor_id = $1 AND status = 'active'",
    )
    .bind(uuid(vendor_id))
    .fetch_optional(&mut conn)
    .await
    .unwrap()
}

#[tokio::test]
async fn by_default_mercury_details_take_effect_as_the_vendor_contact() {
    let Some(w) = world_auto().await else { return };
    let settings = run(&w, &person("robert"), "vendor_portal.settings", json!({}))
        .await
        .unwrap();
    assert_eq!(settings["settings"]["require_payee_approval"], false);
    connect_mercury(&w).await;
    let v = vendor(&w.db.state, &person("robert"), "King Environmental").await;
    let pat = add_contact(&w, &v, "pat@king.example").await;
    add_contact(&w, &v, "sam@king.example").await;
    commit(
        &w.db.state,
        &person("robert"),
        "vendor.set_remittance_email",
        json!({ "vendor_id": v, "email": "AR@king.example" }),
    )
    .await
    .unwrap();
    let as_pat = contact(&v, &pat);
    run(&w, &as_pat, "portal.payment_details_invite", json!({}))
        .await
        .unwrap();
    {
        let mut b = w.fake.0.lock().unwrap();
        let i = b.invites.get_mut("invite-1").unwrap();
        i["status"] = json!("completed");
        i["recipientId"] = json!(KING);
    }
    let before = w.sent.lock().unwrap().len();
    assert_eq!(payment_worker::check_invites(&w.db.state).await.unwrap(), 1);

    // The payee is accepted, as the contact, with no proposal waiting.
    let (destination, decided_by, origin) = active_payee(&w, &v).await.expect("active payee");
    assert!(destination.ends_with("6789"), "{destination}");
    assert_eq!(decided_by, format!("vendor_contact:{pat}"));
    assert_eq!(origin, format!("vendor_contact:{pat}"));
    let accepted = events(&w, "vendor.payee_accepted").await;
    assert_eq!(accepted.len(), 1);
    assert_eq!(accepted[0]["actor"], format!("vendor_contact:{pat}"));
    assert_eq!(accepted[0]["payload"]["auto_accepted"], true);
    assert_eq!(accepted[0]["payload"]["notify_vendor"], true);
    assert_eq!(accepted[0]["payload"]["sole_approver"], false);

    // The change email always goes, to everyone but the contact.
    let got = mails(&w.sent, before + 2).await;
    let mut to: Vec<&str> = got[before..].iter().map(|m| m.to.as_str()).collect();
    to.sort();
    assert_eq!(to, ["ar@king.example", "sam@king.example"]);

    // The company is told in Waiting on you, and nothing waits to accept.
    let inbox = run(&w, &person("robert"), "inbox.get", json!({}))
        .await
        .unwrap();
    assert_eq!(inbox["payee_changes"], json!([]));
    let change = &inbox["vendor_payee_changes"][0];
    assert_eq!(
        change["title"],
        "King Environmental changed where it is paid"
    );
    assert_eq!(change["new_last_four"], "6789");
    assert!(change["previous_last_four"].is_null());
    assert_eq!(change["changed_by"], format!("vendor_contact:{pat}"));
    let notice = change["id"].as_str().unwrap().to_owned();

    let seen = run(&w, &as_pat, "portal.payment_details", json!({}))
        .await
        .unwrap();
    assert_eq!(seen["details"][0]["status"], "accepted");
    assert_eq!(seen["details"][0]["account"], "••6789");

    // A person marks it seen; only a person, and only once.
    assert!(matches!(
        run(
            &w,
            &agent("bot"),
            "vendor.acknowledge_payee_change",
            json!({ "notice_id": notice })
        )
        .await,
        Err(CommandError::PersonOnly(_))
    ));
    run(
        &w,
        &person("robert"),
        "vendor.acknowledge_payee_change",
        json!({ "notice_id": notice }),
    )
    .await
    .unwrap();
    assert!(matches!(
        run(
            &w,
            &person("robert"),
            "vendor.acknowledge_payee_change",
            json!({ "notice_id": notice })
        )
        .await,
        Err(CommandError::Conflict(_))
    ));
    let inbox = run(&w, &person("robert"), "inbox.get", json!({}))
        .await
        .unwrap();
    assert_eq!(inbox["vendor_payee_changes"], json!([]));
    assert_eq!(events(&w, "vendor.payee_change_seen").await.len(), 1);
    clean(&all_events_text(&w).await);
    w.db.drop().await;
}

#[tokio::test]
async fn by_default_airwallex_creates_the_beneficiary_and_it_takes_effect() {
    let Some(w) = world_auto().await else { return };
    connect_airwallex(&w).await;
    let v = vendor(&w.db.state, &person("robert"), "Acme Supply").await;
    let pat = add_contact(&w, &v, "pat@acme.example").await;
    add_contact(&w, &v, "sam@acme.example").await;
    let as_pat = contact(&v, &pat);
    let before = w.sent.lock().unwrap().len();
    let out = run(
        &w,
        &as_pat,
        "portal.payment_details_submit",
        json!({ "fields": typed_fields() }),
    )
    .await
    .unwrap();
    clean(&out.to_string());
    assert_eq!(out["details"]["status"], "accepted");
    assert_eq!(out["details"]["account"], "••4321");
    assert_eq!(w.fake.0.lock().unwrap().ben_creates.len(), 1);
    let id = out["details"]["id"].as_str().unwrap().to_owned();
    assert!(sealed_of(&w, &id).await.is_none(), "deleted once created");

    let (destination, decided_by, origin) = active_payee(&w, &v).await.expect("active payee");
    assert!(destination.contains("4321"), "{destination}");
    assert_eq!(decided_by, format!("vendor_contact:{pat}"));
    assert_eq!(origin, format!("vendor_contact:{pat}"));
    let accepted = events(&w, "vendor.payee_accepted").await;
    assert_eq!(accepted[0]["actor"], format!("vendor_contact:{pat}"));
    assert_eq!(accepted[0]["payload"]["auto_accepted"], true);
    assert_eq!(events(&w, "vendor.recipient_created").await.len(), 1);
    let got = mails(&w.sent, before + 1).await;
    let to: Vec<&str> = got[before..].iter().map(|m| m.to.as_str()).collect();
    assert_eq!(to, ["sam@acme.example"]);
    let inbox = run(&w, &person("robert"), "inbox.get", json!({}))
        .await
        .unwrap();
    assert_eq!(inbox["portal_payment_details"], json!([]));
    assert_eq!(inbox["vendor_payee_changes"][0]["new_last_four"], "4321");

    // New details replace them at once; the company sees old and new.
    let mut other = typed_fields();
    other["beneficiary.bank_details.account_number"] = json!("000555556789");
    run(
        &w,
        &as_pat,
        "portal.payment_details_submit",
        json!({ "fields": other }),
    )
    .await
    .unwrap();
    assert_eq!(w.fake.0.lock().unwrap().ben_creates.len(), 2);
    let (destination, _, _) = active_payee(&w, &v).await.unwrap();
    assert!(destination.contains("6789"), "{destination}");
    let inbox = run(&w, &person("robert"), "inbox.get", json!({}))
        .await
        .unwrap();
    let latest = inbox["vendor_payee_changes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n["new_last_four"] == "6789")
        .unwrap();
    assert_eq!(latest["previous_last_four"], "4321");
    assert_eq!(latest["new_last_four"], "6789");
    clean(&all_events_text(&w).await);
    clean(&inbox.to_string());
    w.db.drop().await;
}

#[tokio::test]
async fn when_required_a_person_accepts_held_details_and_the_beneficiary_is_created() {
    let Some(w) = world().await else { return };
    let configured = events(&w, "vendor_portal.configured").await;
    assert_eq!(
        configured.last().unwrap()["payload"]["to"]["require_payee_approval"],
        true
    );
    assert_eq!(configured.last().unwrap()["actor"], "robert");
    connect_airwallex(&w).await;
    let v = vendor(&w.db.state, &person("robert"), "Acme Supply").await;
    let pat = add_contact(&w, &v, "pat@acme.example").await;
    add_contact(&w, &v, "sam@acme.example").await;
    let as_pat = contact(&v, &pat);
    let out = run(
        &w,
        &as_pat,
        "portal.payment_details_submit",
        json!({ "fields": typed_fields() }),
    )
    .await
    .unwrap();
    assert_eq!(out["details"]["status"], "pending");
    assert!(w.fake.0.lock().unwrap().ben_creates.is_empty());
    assert!(
        active_payee(&w, &v).await.is_none(),
        "nothing until a person"
    );
    let id = out["details"]["id"].as_str().unwrap().to_owned();
    let inbox = run(&w, &person("robert"), "inbox.get", json!({}))
        .await
        .unwrap();
    assert_eq!(inbox["portal_payment_details"][0]["can_accept"], true);

    // Only a person accepts, and it is confirmed.
    assert!(matches!(
        run(
            &w,
            &agent("bot"),
            "vendor.accept_portal_details",
            json!({ "details_id": id })
        )
        .await,
        Err(CommandError::PersonOnly(_))
    ));
    assert!(matches!(
        run(
            &w,
            &person("robert"),
            "vendor.accept_portal_details",
            json!({ "details_id": id })
        )
        .await,
        Err(CommandError::NeedsConfirmation(_))
    ));
    let before = w.sent.lock().unwrap().len();
    let done = confirm(
        &w.db.state,
        &person("robert"),
        "vendor.accept_portal_details",
        json!({ "details_id": id }),
    )
    .await
    .unwrap();
    clean(&done.to_string());
    assert_eq!(done["result"]["details"]["status"], "accepted");
    assert_eq!(w.fake.0.lock().unwrap().ben_creates.len(), 1);
    assert!(sealed_of(&w, &id).await.is_none());
    let (_, decided_by, origin) = active_payee(&w, &v).await.expect("active payee");
    assert_eq!(decided_by, "robert");
    assert_eq!(origin, format!("vendor_contact:{pat}"));
    let accepted = events(&w, "vendor.payee_accepted").await;
    assert_eq!(accepted[0]["actor"], "robert");
    assert_eq!(accepted[0]["payload"]["auto_accepted"], false);
    let got = mails(&w.sent, before + 1).await;
    assert_eq!(got[before].to, "sam@acme.example");
    let seen = run(&w, &as_pat, "portal.payment_details", json!({}))
        .await
        .unwrap();
    assert_eq!(seen["details"][0]["status"], "accepted");
    let inbox = run(&w, &person("robert"), "inbox.get", json!({}))
        .await
        .unwrap();
    assert_eq!(inbox["portal_payment_details"], json!([]));
    assert_eq!(inbox["vendor_payee_changes"], json!([]), "a person did it");
    assert!(matches!(
        confirm(
            &w.db.state,
            &person("robert"),
            "vendor.accept_portal_details",
            json!({ "details_id": id }),
        )
        .await,
        Err(CommandError::Conflict(_))
    ));
    clean(&all_events_text(&w).await);
    w.db.drop().await;
}

#[tokio::test]
async fn an_unclear_create_waits_for_a_person_and_is_never_sent_again() {
    let Some(w) = world_auto().await else { return };
    connect_airwallex(&w).await;
    let v = vendor(&w.db.state, &person("robert"), "Acme Supply").await;
    let pat = add_contact(&w, &v, "pat@acme.example").await;
    let as_pat = contact(&v, &pat);
    w.fake.0.lock().unwrap().unclear_creates = true;
    let out = run(
        &w,
        &as_pat,
        "portal.payment_details_submit",
        json!({ "fields": typed_fields() }),
    )
    .await
    .unwrap();
    assert_eq!(out["details"]["status"], "pending");
    assert_eq!(w.fake.0.lock().unwrap().create_posts, 1);
    let id = out["details"]["id"].as_str().unwrap().to_owned();
    assert!(sealed_of(&w, &id).await.is_none(), "never sent again");
    assert!(active_payee(&w, &v).await.is_none());
    assert!(events(&w, "vendor.payee_accepted").await.is_empty());
    assert_eq!(
        events(&w, "vendor.portal_beneficiary_unclear").await.len(),
        1
    );

    // It waits in Waiting on you for a person to look in Airwallex.
    let inbox = run(&w, &person("robert"), "inbox.get", json!({}))
        .await
        .unwrap();
    let waiting = &inbox["portal_payment_details"][0];
    assert_eq!(waiting["id"], id.as_str());
    assert_eq!(waiting["create_attempt"], "unclear");
    assert_eq!(waiting["can_accept"], false);
    assert_eq!(waiting["can_decline"], true);
    assert!(
        waiting["next"]
            .as_str()
            .unwrap()
            .contains("won't send them again")
    );

    // Nothing sends it again: not a person's accept, not the vendor, not
    // the background work.
    w.fake.0.lock().unwrap().unclear_creates = false;
    assert!(matches!(
        confirm(
            &w.db.state,
            &person("robert"),
            "vendor.accept_portal_details",
            json!({ "details_id": id }),
        )
        .await,
        Err(CommandError::Conflict(_))
    ));
    let again = run(
        &w,
        &as_pat,
        "portal.payment_details_submit",
        json!({ "fields": typed_fields() }),
    )
    .await
    .unwrap_err();
    assert!(again.to_string().contains("contact them"), "{again}");
    payment_worker::check_invites(&w.db.state).await.unwrap();
    payvy_server::commands::portal_payee::expire(&w.db.state)
        .await
        .unwrap();
    assert_eq!(w.fake.0.lock().unwrap().create_posts, 1);

    // A person can still decline it.
    run(
        &w,
        &person("robert"),
        "vendor.decline_portal_details",
        json!({ "details_id": id }),
    )
    .await
    .unwrap();
    clean(&all_events_text(&w).await);
    w.db.drop().await;
}
