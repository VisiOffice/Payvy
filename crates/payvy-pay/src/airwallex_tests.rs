use super::*;
use axum::{Router, body::Body, extract::State, http::Request, response::Response};
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex as StdMutex},
    time::Duration,
};

const FUTURE: &str = "2099-01-01T00:00:00+0000";
const PAST: &str = "2000-01-01T00:00:00+0000";

#[derive(Clone)]
struct Reply {
    status: u16,
    body: Value,
    delay: Duration,
}

impl Reply {
    fn ok(body: Value) -> Self {
        Self {
            status: 200,
            body,
            delay: Duration::ZERO,
        }
    }
    fn with_status(status: u16, body: Value) -> Self {
        Self {
            status,
            body,
            delay: Duration::ZERO,
        }
    }
    fn delayed(status: u16, body: Value, delay: Duration) -> Self {
        Self {
            status,
            body,
            delay,
        }
    }
}

fn login(token: &str, expires: &str) -> Reply {
    Reply::with_status(201, json!({"token": token, "expires_at": expires}))
}

struct Captured {
    method: String,
    uri: String,
    authorization: String,
    client_id: String,
    api_key: String,
    api_version: String,
    login_as: String,
    body: String,
}

#[derive(Clone)]
struct FakeState {
    replies: Arc<StdMutex<VecDeque<Reply>>>,
    requests: Arc<StdMutex<Vec<Captured>>>,
}

struct Fake {
    origin: String,
    state: FakeState,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Fake {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Fake {
    async fn start(replies: Vec<Reply>) -> Self {
        let state = FakeState {
            replies: Arc::new(StdMutex::new(replies.into())),
            requests: Arc::new(StdMutex::new(vec![])),
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let app = Router::new().fallback(respond).with_state(state.clone());
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self {
            origin,
            state,
            task,
        }
    }

    fn client(&self) -> Airwallex {
        Airwallex::with_timeout(
            &self.origin,
            "client-id-1234",
            "api-key-secret-9876",
            Some("acct-1"),
            Duration::from_secs(5),
        )
        .unwrap()
    }

    fn client_timeout(&self, timeout: Duration) -> Airwallex {
        Airwallex::with_timeout(
            &self.origin,
            "client-id-1234",
            "api-key-secret-9876",
            None,
            timeout,
        )
        .unwrap()
    }

    fn login_count(&self) -> usize {
        self.state
            .requests
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.uri.contains("/authentication/login"))
            .count()
    }

    fn requests_to(&self, needle: &str) -> usize {
        self.state
            .requests
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.uri.contains(needle))
            .count()
    }
}

async fn respond(State(state): State<FakeState>, request: Request<Body>) -> Response {
    let (parts, body) = request.into_parts();
    let bytes = axum::body::to_bytes(body, 1024 * 1024).await.unwrap();
    let header = |name: &str| {
        parts
            .headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_owned()
    };
    state.requests.lock().unwrap().push(Captured {
        method: parts.method.to_string(),
        uri: parts.uri.to_string(),
        authorization: header("authorization"),
        client_id: header("x-client-id"),
        api_key: header("x-api-key"),
        api_version: header("x-api-version"),
        login_as: header("x-login-as"),
        body: String::from_utf8(bytes.to_vec()).unwrap(),
    });
    let reply = state.replies.lock().unwrap().pop_front().unwrap_or(Reply {
        status: 500,
        body: json!({}),
        delay: Duration::ZERO,
    });
    if !reply.delay.is_zero() {
        tokio::time::sleep(reply.delay).await;
    }
    Response::builder()
        .status(reply.status)
        .header("content-type", "application/json")
        .body(Body::from(reply.body.to_string()))
        .unwrap()
}

fn beneficiary_json(account: &str, name: &str) -> Value {
    json!({
        "id": "ben-1",
        "beneficiary": {
            "bank_details": {
                "account_currency": "USD",
                "account_name": name,
                "account_number": account,
                "account_routing_type1": "aba",
                "account_routing_value1": "021000021",
                "bank_country_code": "US",
                "bank_name": "Test Bank",
                "local_clearing_system": "ACH"
            },
            "entity_type": "COMPANY",
            "type": "BANK_ACCOUNT"
        },
        "transfer_methods": ["LOCAL"]
    })
}

fn transfer_json(status: &str) -> Value {
    json!({
        "id": "tr-1",
        "request_id": "payvy-bill-1-1",
        "status": status,
        "beneficiary_id": "ben-1",
        "source_currency": "USD",
        "transfer_currency": "USD",
        "transfer_amount": 50.25,
        "source_amount": 50.25,
        "fee_amount": 1.25,
        "fee_currency": "USD",
        "created_at": "2025-07-09T15:05:45+0000",
        "updated_at": "2025-07-09T15:05:46+0000"
    })
}

fn sample_request() -> TransferRequest {
    TransferRequest::new(
        "payvy-bill-1-1",
        "ben-1",
        "USD",
        "USD",
        5025,
        AirwallexRail::Ach,
        "Payvy bill 1",
    )
}

#[test]
fn debug_and_constants_do_not_leak_secrets() {
    let c = Airwallex::new(
        AIRWALLEX_SANDBOX,
        "client-id-1234",
        "api-key-secret-9876",
        None,
    )
    .unwrap();
    let dbg = format!("{c:?}");
    assert!(!dbg.contains("api-key-secret-9876"));
    assert!(!dbg.contains("client-id-1234"));
    assert_eq!(AIRWALLEX_API_VERSION, "2025-06-30");
    assert!(AIRWALLEX_PRODUCTION.starts_with("https://api.airwallex.com"));
    assert!(AIRWALLEX_SANDBOX.contains("sandbox"));
}

#[test]
fn exact_minor_units() {
    assert_eq!(exact_minor(&json!(0.1), "USD"), Some(10));
    assert_eq!(exact_minor(&json!(0.2), "USD"), Some(20));
    assert_eq!(exact_minor(&json!("0.30"), "USD"), Some(30));
    assert_eq!(exact_minor(&json!(12345), "JPY"), Some(12345));
    assert_eq!(exact_minor(&json!("1.234"), "BHD"), Some(1234));
    assert_eq!(exact_minor(&json!("1.234"), "KWD"), Some(1234));
    assert_eq!(exact_minor(&json!("12.3"), "KRW"), None);
    assert_eq!(exact_minor(&json!("1.2345"), "USD"), None);
    assert_eq!(exact_minor(&json!(null), "USD"), None);
    assert_eq!(currency_exponent("JPY"), 0);
    assert_eq!(currency_exponent("OMR"), 3);
    assert_eq!(currency_exponent("USD"), 2);
    assert_eq!(format_major(5025, "USD"), "50.25");
    assert_eq!(format_major(1234, "BHD"), "1.234");
    assert_eq!(format_major(500, "JPY"), "500");
}

#[test]
fn status_mapping_table() {
    assert_eq!(
        payvy_status("IN_APPROVAL"),
        Some(Status::AwaitingBankApproval)
    );
    assert_eq!(payvy_status("APPROVAL_REJECTED"), Some(Status::Rejected));
    assert_eq!(payvy_status("APPROVAL_BLOCKED"), Some(Status::Rejected));
    assert_eq!(payvy_status("APPROVAL_RECALLED"), Some(Status::Cancelled));
    for s in ["SCHEDULED", "OVERDUE", "PROCESSING", "SENT"] {
        assert_eq!(payvy_status(s), Some(Status::Pending), "{s}");
    }
    assert_eq!(payvy_status("PAID"), Some(Status::Sent));
    assert_eq!(payvy_status("FAILED"), Some(Status::Failed));
    assert_eq!(payvy_status("CANCELLED"), Some(Status::Cancelled));
    assert_eq!(payvy_status("SOMETHING_NEW"), None);
    assert_eq!(payvy_status(""), None);
}

#[test]
fn beneficiary_redaction_and_fingerprint() {
    let b = Airwallex::parse_beneficiary(&beneficiary_json("123456789", "Supply Co")).unwrap();
    assert_eq!(b.display, "USD ACH ••6789");
    assert_eq!(b.methods, vec![AirwallexRail::Ach]);
    assert_eq!(b.currency, "USD");
    assert_eq!(b.bank_country, "US");
    let shown = serde_json::to_string(&b).unwrap();
    assert!(!shown.contains("123456789"), "{shown}");
    assert!(!shown.contains("021000021"), "{shown}");
    let dbg = format!("{b:?}");
    assert!(!dbg.contains("123456789"), "{dbg}");
    // Same destination, renamed: same fingerprint.
    let renamed =
        Airwallex::parse_beneficiary(&beneficiary_json("123456789", "Other Name")).unwrap();
    assert_eq!(b.fingerprint, renamed.fingerprint);
    // Different account: different fingerprint.
    let changed =
        Airwallex::parse_beneficiary(&beneficiary_json("987654321", "Supply Co")).unwrap();
    assert_ne!(b.fingerprint, changed.fingerprint);
    assert_eq!(changed.display, "USD ACH ••4321");
}

#[test]
fn webhook_verify_cases() {
    let secret = b"whsec_test_secret";
    let body = br#"{"id":"evt_1","name":"payout.transfer.paid"}"#;
    let ts = "1700000000000";
    let mut mac = HmacSha256::new_from_slice(secret).unwrap();
    mac.update(ts.as_bytes());
    mac.update(body);
    let sig = hex::encode(mac.finalize().into_bytes());
    let now: i64 = 1_700_000_000_000;
    assert!(verify_webhook(secret, ts, body, &sig, now, 300_000));
    // bad signature
    assert!(!verify_webhook(
        secret,
        ts,
        body,
        &"00".repeat(32),
        now,
        300_000
    ));
    // stale timestamp
    assert!(!verify_webhook(
        secret,
        ts,
        body,
        &sig,
        now + 10_000_000,
        300_000
    ));
    // tampered body
    assert!(!verify_webhook(secret, ts, b"{}", &sig, now, 300_000));
    // malformed signature / timestamp
    assert!(!verify_webhook(secret, ts, body, "not-hex", now, 300_000));
    assert!(!verify_webhook(secret, "nope", body, &sig, now, 300_000));
}

#[tokio::test]
async fn one_login_shared_by_several_calls() {
    let fake = Fake::start(vec![
        login("token-aaa-111", FUTURE),
        Reply::ok(json!([{"currency":"USD","available_amount":10,"pending_amount":1,"reserved_amount":2}])),
        Reply::ok(json!({"items":[],"has_more":false})),
        Reply::ok(json!({"items":[beneficiary_json("123456789","Supply Co")],"has_more":false})),
    ])
    .await;
    let client = fake.client();
    let b = client.balances().await;
    let t = client
        .financial_transactions(&FinancialTransactionQuery::default())
        .await;
    let bens = client.beneficiaries().await;
    assert_eq!(b.unwrap()[0].available_minor, 1000);
    assert!(t.unwrap().is_empty());
    assert_eq!(bens.unwrap().len(), 1);
    assert_eq!(fake.login_count(), 1);
    {
        let reqs = fake.state.requests.lock().unwrap();
        assert_eq!(reqs[0].method, "POST");
        assert_eq!(reqs[0].client_id, "client-id-1234");
        assert_eq!(reqs[0].api_key, "api-key-secret-9876");
        assert_eq!(reqs[0].login_as, "acct-1");
        assert!(
            reqs.iter()
                .skip(1)
                .all(|r| r.authorization == "Bearer token-aaa-111")
        );
        assert!(
            reqs.iter()
                .all(|r| !r.authorization.contains("api-key-secret"))
        );
        assert_eq!(reqs[1].api_version, AIRWALLEX_API_VERSION);
    }
    // Concurrent callers share one login: fresh client, parallel calls.
    let fake_c = Fake::start(vec![
        login("token-conc-1", FUTURE),
        Reply::ok(
            json!([{"currency":"USD","available_amount":1,"pending_amount":0,"reserved_amount":0}]),
        ),
        Reply::ok(
            json!([{"currency":"USD","available_amount":1,"pending_amount":0,"reserved_amount":0}]),
        ),
        Reply::ok(
            json!([{"currency":"USD","available_amount":1,"pending_amount":0,"reserved_amount":0}]),
        ),
    ])
    .await;
    let cc = std::sync::Arc::new(fake_c.client());
    let (r1, r2) = {
        let c1 = cc.clone();
        let c2 = cc.clone();
        tokio::join!(async move { c1.balances().await }, async move {
            c2.balances().await
        })
    };
    // One of the parallel calls may have consumed replies in either order;
    // both are balances so both succeed, with a single login.
    assert!(r1.is_ok() && r2.is_ok());
    assert_eq!(fake_c.login_count(), 1);
}

#[tokio::test]
async fn renewal_after_token_expires_and_401_relogin_once() {
    // Expired token: second call logs in again.
    let fake = Fake::start(vec![
        login("token-old-1", PAST),
        Reply::ok(
            json!([{"currency":"USD","available_amount":1,"pending_amount":0,"reserved_amount":0}]),
        ),
        login("token-new-2", FUTURE),
        Reply::ok(
            json!([{"currency":"USD","available_amount":2,"pending_amount":0,"reserved_amount":0}]),
        ),
    ])
    .await;
    let client = fake.client();
    assert_eq!(client.balances().await.unwrap()[0].available_minor, 100);
    assert_eq!(client.balances().await.unwrap()[0].available_minor, 200);
    assert_eq!(fake.login_count(), 2);

    // 401 -> clear, relogin once, retry succeeds.
    let fake = Fake::start(vec![
        login("token-first-1", FUTURE),
        Reply::with_status(
            401,
            json!({"code":"credentials_expired","message":"expired"}),
        ),
        login("token-second-2", FUTURE),
        Reply::ok(
            json!([{"currency":"USD","available_amount":3,"pending_amount":0,"reserved_amount":0}]),
        ),
    ])
    .await;
    let client = fake.client();
    assert_eq!(client.balances().await.unwrap()[0].available_minor, 300);
    assert_eq!(fake.login_count(), 2);
    assert_eq!(fake.requests_to("/balances/current"), 2);
    let auths: Vec<String> = fake
        .state
        .requests
        .lock()
        .unwrap()
        .iter()
        .filter(|r| r.uri.contains("balances"))
        .map(|r| r.authorization.clone())
        .collect();
    assert_eq!(auths[0], "Bearer token-first-1");
    assert_eq!(auths[1], "Bearer token-second-2");
}

#[tokio::test]
async fn balances_exact_and_financial_paging() {
    let fake = Fake::start(vec![
        login("token-bal-1", FUTURE),
        Reply::ok(json!([
            {"currency":"USD","available_amount":0.1,"pending_amount":0.2,"reserved_amount":"1234.56"},
            {"currency":"JPY","available_amount":12345,"pending_amount":0,"reserved_amount":0},
            {"currency":"BHD","available_amount":"1.234","pending_amount":0.001,"reserved_amount":0}
        ])),
        Reply::ok(json!({"items":[
            {"id":"ft-1","amount":-200.21,"fee":1.5,"currency":"USD","status":"SETTLED","source_id":"src-1","source_type":"PAYOUT","created_at":"2025-01-01T00:00:00+0000"},
            {"id":"ft-2","amount":10,"fee":0,"currency":"USD","status":"PENDING","source_id":"src-2","source_type":"DEPOSIT","created_at":"2025-01-02T00:00:00+0000"}
        ],"has_more":true})),
        Reply::ok(json!({"items":[
            {"id":"ft-3","amount":"0.30","fee":"0.01","currency":"USD","status":"SETTLED","source_id":"src-3","source_type":"FEE","created_at":"2025-01-03T00:00:00+0000"}
        ],"has_more":false})),
    ])
    .await;
    let client = fake.client();
    let balances = client.balances().await.unwrap();
    assert_eq!(balances[0].available_minor, 10);
    assert_eq!(balances[0].pending_minor, 20);
    assert_eq!(balances[0].reserved_minor, 123456);
    assert_eq!(balances[1].available_minor, 12345);
    assert_eq!(balances[2].available_minor, 1234);
    assert_eq!(balances[2].pending_minor, 1);

    let txs = client
        .financial_transactions(&FinancialTransactionQuery {
            currency: Some("USD".into()),
            limit: 10,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(txs.len(), 3);
    assert_eq!(txs[0].amount_minor, -20021);
    assert_eq!(txs[0].fee_minor, 150);
    assert_eq!(txs[2].amount_minor, 30);
    assert_eq!(fake.requests_to("/financial_transactions"), 2);
    // Unknown shape -> error, not zero.
    let fake = Fake::start(vec![
        login("token-bal-2", FUTURE),
        Reply::ok(json!({"unexpected": true})),
    ])
    .await;
    assert!(fake.client().balances().await.is_err());
}

#[tokio::test]
async fn beneficiaries_paged_and_single() {
    let fake = Fake::start(vec![
        login("token-ben-1", FUTURE),
        Reply::ok(json!({"items":[beneficiary_json("123456789","A Co")],"has_more":true})),
        Reply::ok(json!({"items":[beneficiary_json("987654321","B Co")],"has_more":false})),
        Reply::ok(beneficiary_json("123456789", "A Co")),
        Reply::with_status(404, json!({"code":"not_found","message":"gone"})),
    ])
    .await;
    let client = fake.client();
    let all = client.beneficiaries().await.unwrap();
    assert_eq!(all.len(), 2);
    assert_eq!(all[1].display, "USD ACH ••4321");
    assert_ne!(all[0].fingerprint, all[1].fingerprint);
    assert_eq!(
        client.beneficiary("ben-1").await.unwrap().unwrap().id,
        "ben-1"
    );
    assert!(client.beneficiary("missing").await.unwrap().is_none());
}

#[tokio::test]
async fn validate_create_and_lookup() {
    let fake = Fake::start(vec![
        login("token-tr-1", FUTURE),
        Reply::ok(json!({"fee_amount":1.25,"fee_currency":"USD","transfer_amount":50.25,"source_amount":50.25,"amount_beneficiary_receives":50.25,"amount_payer_pays":51.50})),
        Reply::with_status(201, transfer_json("PROCESSING")),
        Reply::ok(transfer_json("PAID")),
        Reply::ok(json!({"items":[transfer_json("PAID")],"page_after":null})),
    ])
    .await;
    let client = fake.client();
    let v = client.validate_transfer(&sample_request()).await.unwrap();
    assert_eq!(v.fee_minor, Some(125));
    assert_eq!(v.amount_payer_pays_minor, Some(5150));
    match client.create_transfer(&sample_request()).await.unwrap() {
        CreateTransferOutcome::Created(t) => {
            assert_eq!(t.amount_minor, 5025);
            assert_eq!(t.fee_minor, Some(125));
            assert_eq!(t.payvy_status(), Some(Status::Pending));
        }
        other => panic!("expected Created, got {other:?}"),
    }
    // Captured create body: no transfer_date, fixed reason/fee payer.
    let create_body: Value = {
        let reqs = fake.state.requests.lock().unwrap();
        serde_json::from_str(&reqs[2].body).unwrap()
    };
    assert!(create_body.get("transfer_date").is_none());
    assert_eq!(create_body["reason"], "bill_payment");
    assert_eq!(create_body["fee_paid_by"], "PAYER");
    assert_eq!(create_body["beneficiary_id"], "ben-1");
    assert_eq!(create_body["transfer_amount"], "50.25");
    // With a saved beneficiary the `beneficiary` object must be empty:
    // the rail comes from the beneficiary record.
    assert!(create_body.get("beneficiary").is_none());
    let t = client.transfer("tr-1").await.unwrap();
    assert_eq!(t.payvy_status(), Some(Status::Sent));
    let found = client
        .transfer_by_request_id("payvy-bill-1-1", "2025-01-01T00:00:00+0000")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(found.id, "tr-1");
    let reqs = fake.state.requests.lock().unwrap();
    let list_uri = &reqs.last().unwrap().uri;
    assert!(
        list_uri.contains("from_created_at=2025-01-01"),
        "{list_uri}"
    );
    assert!(list_uri.contains("to_created_at=2025-01-31"), "{list_uri}");
}

#[tokio::test]
async fn duplicate_request_id_already_exists_and_no_match_unclear() {
    let fake = Fake::start(vec![
        login("token-dup-1", FUTURE),
        Reply::with_status(
            400,
            json!({"code":"request_id_duplicate","message":"duplicate request_id 123456789"}),
        ),
        Reply::ok(json!({"items":[transfer_json("SENT")],"page_after":null})),
    ])
    .await;
    match fake
        .client()
        .create_transfer(&sample_request())
        .await
        .unwrap()
    {
        CreateTransferOutcome::AlreadyExists(t) => assert_eq!(t.id, "tr-1"),
        other => panic!("expected AlreadyExists, got {other:?}"),
    }

    let fake = Fake::start(vec![
        login("token-dup-2", FUTURE),
        Reply::with_status(
            400,
            json!({"code":"request_id_duplicate","message":"duplicate"}),
        ),
        Reply::ok(json!({"items":[],"page_after":null})),
    ])
    .await;
    assert!(matches!(
        fake.client().create_transfer(&sample_request()).await,
        Err(BankError::Unclear(_))
    ));
}

#[tokio::test]
async fn timeout_unclear_and_refusal_redacted() {
    let fake = Fake::start(vec![
        login("token-to-1", FUTURE),
        Reply::delayed(200, json!([]), Duration::from_millis(1500)),
    ])
    .await;
    let client = fake.client_timeout(Duration::from_millis(200));
    assert!(matches!(
        client.balances().await,
        Err(BankError::Unclear(_))
    ));

    // 5xx and 429 -> Unclear on create
    for status in [500u16, 429] {
        let fake = Fake::start(vec![
            login("token-err-1", FUTURE),
            Reply::with_status(
                status,
                json!({"code":"oops","message":"account 123456789 failed"}),
            ),
        ])
        .await;
        assert!(matches!(
            fake.client().create_transfer(&sample_request()).await,
            Err(BankError::Unclear(_))
        ));
    }

    // Clear 4xx refusal, text redacted.
    let fake = Fake::start(vec![
        login("token-ref-1", FUTURE),
        Reply::with_status(400, json!({"code":"invalid_argument","message":"account 123456789 routing 021000021 refused"})),
    ])
    .await;
    match fake.client().create_transfer(&sample_request()).await {
        Err(BankError::Refused(msg)) => {
            assert!(!msg.contains("123456789"), "{msg}");
            assert!(!msg.contains("021000021"), "{msg}");
            assert!(msg.contains("[number]"), "{msg}");
        }
        other => panic!("expected Refused, got {other:?}"),
    }
}

#[tokio::test]
async fn ids_with_path_characters_are_refused_before_any_call() {
    let client = Airwallex::new("http://127.0.0.1:9", "cid", "key", None).unwrap();
    for bad in ["../balances/current", "tr/1", "", "tr?x=1", "tr 1"] {
        assert!(matches!(
            client.transfer(bad).await,
            Err(BankError::Refused(_))
        ));
        assert!(matches!(
            client.beneficiary(bad).await,
            Err(BankError::Refused(_))
        ));
        assert!(matches!(
            client.cancel_transfer(bad).await,
            Err(BankError::Refused(_))
        ));
    }
}

#[test]
fn typed_details_fingerprint_like_the_beneficiary_they_create() {
    let new = NewBeneficiary {
        schema: BeneficiarySchemaQuery {
            bank_country: "US".into(),
            currency: "USD".into(),
            rail: AirwallexRail::Ach,
            entity_type: EntityType::Company,
            address_country: "US".into(),
        },
        values: [
            ("beneficiary.bank_details.account_name", "Supply Co"),
            ("beneficiary.bank_details.account_number", "123456789"),
            ("beneficiary.bank_details.account_routing_type1", "aba"),
            (
                "beneficiary.bank_details.account_routing_value1",
                "021000021",
            ),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect(),
    };
    let made = Airwallex::parse_beneficiary(&beneficiary_json("123456789", "Supply Co")).unwrap();
    assert_eq!(new.fingerprint(), made.fingerprint);
    assert_eq!(new.last_four().as_deref(), Some("6789"));
    assert_eq!(new.display(), made.display);
}
