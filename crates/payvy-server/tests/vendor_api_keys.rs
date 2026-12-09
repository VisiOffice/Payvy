//! Read-only API keys for vendors: a signed-in vendor contact makes one,
//! its vendor's systems read that vendor's portal invoices and payments
//! with it, and either side can revoke it. Through the real router where a
//! machine would go, and through the dispatcher for the actor gates.

use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use chrono::Duration;
use http_body_util::BodyExt;
use payvy_domain::commands::{COMMANDS, RiskTier, VENDOR_KEY_COMMANDS};
use payvy_domain::permissions::Permission;
use payvy_server::auth::Auth;
use payvy_server::commands::{self, CommandError, Mode};
use payvy_server::mailer::{Mail, Mailer};
use payvy_server::portal::Portal;
use payvy_server::{Actor, hash_key};
use payvy_store::DEFAULT_ORG;
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;

mod common;
use common::{TestDb, agent, bill, commit, confirm, person, vendor};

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
    body: Value,
}

async fn call(db: &TestDb, req: Request<Body>) -> Res {
    let res = payvy_server::router(db.state.clone())
        .oneshot(req)
        .await
        .unwrap();
    let status = res.status();
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    Res {
        status,
        body: serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    }
}

fn bearer(path: &str, key: &str, body: Value) -> Request<Body> {
    Request::post(path)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::AUTHORIZATION, format!("Bearer {key}"))
        .body(Body::from(body.to_string()))
        .unwrap()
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
    commit(
        &db.state,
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

fn contact_actor(vendor_id: &str, contact_id: &str) -> Actor {
    Actor::vendor_contact(
        DEFAULT_ORG,
        vendor_id.parse().unwrap(),
        contact_id.parse().unwrap(),
    )
}

/// A vendor, its contact, a bill, and a key the contact made:
/// (vendor, contact, bill, key_id, secret).
async fn setup(db: &TestDb) -> (String, String, String, String, String) {
    portal_on(db).await;
    let v = vendor(&db.state, &person("robert"), "Quarry Supply").await;
    let c = add_contact(db, &v, "pat@quarry.example").await;
    let b = bill(&db.state, &person("robert"), &v, "INV-1", 45_900).await;
    let made = commit(
        &db.state,
        &contact_actor(&v, &c),
        "portal.key_create",
        json!({ "name": "ar-agent" }),
    )
    .await
    .unwrap();
    assert_eq!(made["events"], json!(["vendor_api_key.created"]));
    let secret = made["result"]["key"].as_str().unwrap().to_owned();
    assert!(secret.starts_with("pvk_"), "{secret}");
    (
        v,
        c,
        b,
        made["result"]["id"].as_str().unwrap().to_owned(),
        secret,
    )
}

async fn portal_get(db: &TestDb, key: &str, name: &str, input: Value) -> Res {
    call(
        db,
        bearer(
            &format!("/portal/api/commands/{name}"),
            key,
            json!({ "input": input }),
        ),
    )
    .await
}

fn mcp(key: &str, body: Value) -> Request<Body> {
    Request::post("/mcp")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::AUTHORIZATION, format!("Bearer {key}"))
        .body(Body::from(body.to_string()))
        .unwrap()
}

async fn events(db: &TestDb, org: Uuid) -> Vec<payvy_store::Event> {
    let mut tx = db.state.store.begin(org).await.unwrap();
    let events = payvy_store::list_events(&mut tx, None, 200).await.unwrap();
    tx.rollback().await.unwrap();
    events
}

/// A second person, so someone other than whoever made a bill pays it.
async fn ada(db: &TestDb) -> Actor {
    commit(
        &db.state,
        &person("robert"),
        "person.add",
        json!({ "email": "ada@acme.example", "name": "Ada", "actor": "ada", "roles": ["admin"] }),
    )
    .await
    .unwrap();
    Actor::person(DEFAULT_ORG, "ada")
}

/// Records a bill as paid by check, outside the bank.
async fn pay_by_check(db: &TestDb, who: &Actor, bill_id: &str) {
    confirm(
        &db.state,
        who,
        "bill.release",
        json!({ "bill_id": bill_id, "pay_elsewhere": true, "send_remittance": false }),
    )
    .await
    .unwrap();
    confirm(
        &db.state,
        who,
        "bill.mark_paid",
        json!({ "bill_id": bill_id, "paid_on": "2027-01-20", "method": "check",
                "reference": "Check 1042", "send_remittance": false }),
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn a_key_reads_only_its_own_vendors_invoices_and_payments() {
    let Some((db, _)) = db().await else { return };
    let (v, c, b, key_id, secret) = setup(&db).await;
    let contact = contact_actor(&v, &c);
    let ada = ada(&db).await;
    pay_by_check(&db, &ada, &b).await;
    // A second vendor with its own paid bill and its own key, in the same
    // company.
    let other = vendor(&db.state, &person("robert"), "Granite Co").await;
    let other_contact = add_contact(&db, &other, "lee@granite.example").await;
    let other_bill = bill(&db.state, &person("robert"), &other, "INV-9", 100).await;
    pay_by_check(&db, &ada, &other_bill).await;
    // A second company with a vendor and a paid bill.
    let org2 = db.add_org().await;
    let them = Actor::administrator(org2, "admin");
    commit(
        &db.state,
        &them,
        "vendor_portal.configure",
        json!({ "enabled": true }),
    )
    .await
    .unwrap();
    let their_vendor = vendor(&db.state, &them, "Foreign Supply").await;
    let their_bill = bill(&db.state, &them, &their_vendor, "INV-2", 200).await;
    let missing = Uuid::new_v4().to_string();

    let me = portal_get(&db, &secret, "portal.whoami", json!({})).await;
    assert_eq!(me.status, StatusCode::OK, "{}", me.body);
    assert_eq!(me.body["result"]["vendor"]["name"], "Quarry Supply");

    let list = portal_get(&db, &secret, "portal.invoices", json!({})).await;
    assert_eq!(list.status, StatusCode::OK, "{}", list.body);
    let invoices = list.body["result"]["invoices"].as_array().unwrap();
    assert_eq!(invoices.len(), 1, "{invoices:?}");
    assert_eq!(invoices[0]["id"], b.as_str());
    assert_eq!(invoices[0]["invoice_number"], "INV-1");
    assert_eq!(invoices[0]["amount_cents"], 45_900);
    for hidden in ["workflow_id", "memo", "created_by", "state"] {
        assert!(invoices[0].get(hidden).is_none(), "{hidden} leaked");
    }

    let paid = portal_get(&db, &secret, "portal.payments", json!({})).await;
    assert_eq!(paid.status, StatusCode::OK, "{}", paid.body);
    let payments = paid.body["result"]["payments"].as_array().unwrap();
    assert_eq!(payments.len(), 1, "{payments:?}");
    // A payment recorded another way is named by its bill.
    assert_eq!(payments[0]["id"], b.as_str());
    let pdf = portal_get(&db, &secret, "portal.payment_pdf", json!({ "id": b })).await;
    assert_eq!(pdf.status, StatusCode::OK, "{}", pdf.body);

    // The key answers with exactly what the signed-in contact gets: the
    // same serializers, so the same whitelist of fields.
    for (name, input) in [
        ("portal.whoami", json!({})),
        ("portal.invoices", json!({})),
        ("portal.invoice", json!({ "id": b })),
        ("portal.payments", json!({})),
        ("portal.payment", json!({ "id": b })),
        ("portal.payment_pdf", json!({ "id": b })),
    ] {
        let by_key = portal_get(&db, &secret, name, input.clone()).await;
        assert_eq!(by_key.status, StatusCode::OK, "{name}: {}", by_key.body);
        let by_contact = commit(&db.state, &contact, name, input).await.unwrap();
        assert_eq!(by_key.body["result"], by_contact["result"], "{name}");
    }

    // An invoice or payment of another vendor, of another company, and one
    // that doesn't exist are the same not-found.
    for name in ["portal.invoice", "portal.payment", "portal.payment_pdf"] {
        for id in [&other_bill, &their_bill, &missing] {
            let one = portal_get(&db, &secret, name, json!({ "id": id })).await;
            assert_eq!(
                one.status,
                StatusCode::NOT_FOUND,
                "{name} {id}: {}",
                one.body
            );
            assert_eq!(one.body["error"]["code"], "not_found");
        }
    }
    // Nothing of the other vendor is anywhere in what the key lists.
    let everything = format!("{} {}", list.body, paid.body);
    assert!(!everything.contains("INV-9"), "{everything}");
    assert!(!everything.contains(&other_bill), "{everything}");

    // The other vendor's key reads the other vendor, and only that.
    let theirs = commit(
        &db.state,
        &contact_actor(&other, &other_contact),
        "portal.key_create",
        json!({ "name": "granite" }),
    )
    .await
    .unwrap();
    let other_secret = theirs["result"]["key"].as_str().unwrap();
    let list = portal_get(&db, other_secret, "portal.invoices", json!({})).await;
    let numbers: Vec<&str> = list.body["result"]["invoices"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["invoice_number"].as_str().unwrap())
        .collect();
    assert_eq!(numbers, ["INV-9"]);
    let one = portal_get(&db, other_secret, "portal.invoice", json!({ "id": b })).await;
    assert_eq!(one.status, StatusCode::NOT_FOUND, "{}", one.body);

    // A key that names another company than its own is unknown there.
    let moved = secret.replacen(&DEFAULT_ORG.to_string(), &org2.to_string(), 1);
    assert_ne!(moved, secret);
    let res = portal_get(&db, &moved, "portal.invoices", json!({})).await;
    assert_eq!(res.status, StatusCode::UNAUTHORIZED, "{}", res.body);

    // The company sees the key, its last use, and never the secret or hash.
    let listed = commit(
        &db.state,
        &person("robert"),
        "vendor.key_list",
        json!({ "vendor_id": v }),
    )
    .await
    .unwrap();
    let keys = listed["result"]["keys"].as_array().unwrap();
    assert_eq!(keys.len(), 1);
    assert_eq!(keys[0]["id"], key_id.as_str());
    assert!(keys[0]["last_used_at"].is_string(), "{keys:?}");
    assert!(keys[0]["revoked_at"].is_null());
    assert!(!listed.to_string().contains(&secret));
    assert!(!listed.to_string().contains(&hash_key(&secret)));
    db.drop().await;
}

#[tokio::test]
async fn a_key_runs_no_company_command_and_no_portal_write() {
    let Some((db, _)) = db().await else { return };
    let (v, c, b, key_id, secret) = setup(&db).await;
    let key_actor = Actor::vendor_key(
        DEFAULT_ORG,
        v.parse().unwrap(),
        c.parse().unwrap(),
        key_id.parse().unwrap(),
    );

    // Everything but the listed portal reads is refused, read or write,
    // previewed or committed: every company command, every portal write,
    // key management, and any portal read that isn't on the list.
    assert!(VENDOR_KEY_COMMANDS.contains(&"portal.invoices"));
    for spec in COMMANDS
        .iter()
        .filter(|s| !VENDOR_KEY_COMMANDS.contains(&s.name))
    {
        for mode in [
            Mode::Preview,
            Mode::Commit {
                confirm_token: None,
            },
        ] {
            let res = commands::run(
                &db.state,
                &key_actor,
                spec.name,
                json!({ "id": key_id }),
                mode,
            )
            .await;
            assert!(
                matches!(res, Err(CommandError::Forbidden(_))),
                "a vendor key ran {}: {res:?}",
                spec.name
            );
        }
    }
    // Whatever the list says, a key never runs anything but a portal read.
    for spec in COMMANDS {
        if spec.tier != RiskTier::Read || spec.permission != Permission::Portal {
            assert!(
                !VENDOR_KEY_COMMANDS.contains(&spec.name),
                "{} is not a portal read",
                spec.name
            );
        }
    }
    for name in [
        "portal.upload",
        "portal.uploads",
        "portal.key_list",
        "portal.payment_details",
        "portal.payment_details_form",
    ] {
        assert!(!VENDOR_KEY_COMMANDS.contains(&name), "{name}");
    }

    // Over HTTP on the portal route: company commands, portal writes and
    // key management are forbidden.
    for (name, input) in [
        ("vendor.list", json!({})),
        ("bill.get", json!({ "bill_id": b })),
        ("portal.key_create", json!({ "name": "more" })),
        ("portal.key_list", json!({})),
        ("portal.key_revoke", json!({ "id": key_id })),
        (
            "portal.upload",
            json!({ "filename": "a.pdf", "content_base64": "JVBERi0=" }),
        ),
        ("portal.uploads", json!({})),
        ("portal.payment_details", json!({})),
        ("portal.payment_details_form", json!({})),
    ] {
        let res = portal_get(&db, &secret, name, input).await;
        assert_eq!(res.status, StatusCode::FORBIDDEN, "{name}: {}", res.body);
    }
    // The company's routes don't know a vendor key at all, even for a
    // command the key may run on the portal route.
    for path in [
        "/api/commands/portal.invoices",
        "/api/commands/vendor.list",
        "/api/commands/bill.list",
    ] {
        let res = call(&db, bearer(path, &secret, json!({ "input": {} }))).await;
        assert_eq!(res.status, StatusCode::UNAUTHORIZED, "{path}: {}", res.body);
    }
    for path in [
        "/api/commands".to_owned(),
        format!("/api/documents/{}/file", Uuid::new_v4()),
        format!("/api/vendor-documents/{}/file", Uuid::new_v4()),
    ] {
        let res = call(
            &db,
            Request::get(&path)
                .header(header::AUTHORIZATION, format!("Bearer {secret}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(res.status, StatusCode::UNAUTHORIZED, "{path}: {}", res.body);
    }
    // The key is not a portal session either: the session route and the
    // cookie mean nothing to it.
    let res = call(
        &db,
        Request::post("/portal/api/commands/portal.invoices")
            .header(header::CONTENT_TYPE, "application/json")
            .header("x-payvy-client", "web")
            .header(header::COOKIE, format!("payvy_portal={secret}"))
            .body(Body::from(json!({ "input": {} }).to_string()))
            .unwrap(),
    )
    .await;
    assert_eq!(res.status, StatusCode::UNAUTHORIZED, "{}", res.body);

    // MCP: the key sees only the listed read-only tools, and calls one.
    let tools = call(
        &db,
        mcp(
            &secret,
            json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }),
        ),
    )
    .await;
    assert_eq!(tools.status, StatusCode::OK, "{}", tools.body);
    let mut names: Vec<String> = tools.body["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_owned())
        .collect();
    names.sort();
    let mut expected: Vec<String> = VENDOR_KEY_COMMANDS
        .iter()
        .map(|n| n.replace('.', "_"))
        .collect();
    expected.sort();
    assert_eq!(names, expected);
    for tool in tools.body["result"]["tools"].as_array().unwrap() {
        assert_eq!(tool["annotations"]["readOnlyHint"], true, "{tool}");
    }
    let called = call(
        &db,
        mcp(
            &secret,
            json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/call",
                    "params": { "name": "portal_invoices", "arguments": {} } }),
        ),
    )
    .await;
    assert_eq!(called.status, StatusCode::OK, "{}", called.body);
    assert!(
        called.body["result"]["structuredContent"]["result"]["invoices"]
            .as_array()
            .is_some_and(|a| a.len() == 1),
        "{}",
        called.body
    );
    for tool in [
        "vendor_list",
        "bill_list",
        "portal_key_create",
        "portal_upload",
    ] {
        let refused = call(
            &db,
            mcp(
                &secret,
                json!({ "jsonrpc": "2.0", "id": 3, "method": "tools/call",
                        "params": { "name": tool, "arguments": {} } }),
            ),
        )
        .await;
        assert_eq!(
            refused.body["result"]["isError"], true,
            "{tool}: {}",
            refused.body
        );
    }

    // Nothing above wrote anything but the record of what the key read.
    let kinds: Vec<String> = events(&db, DEFAULT_ORG)
        .await
        .into_iter()
        .filter(|e| e.actor == format!("vendor_key:{key_id}"))
        .map(|e| e.kind)
        .collect();
    assert_eq!(kinds, ["vendor_api_key.used"]);
    db.drop().await;
}

#[tokio::test]
async fn people_agents_and_other_vendors_never_manage_a_vendors_keys() {
    let Some((db, _)) = db().await else { return };
    let (v, _c, _b, key_id, secret) = setup(&db).await;
    // Nobody at the company makes a key for a vendor.
    for who in [person("robert"), agent("bot")] {
        for (name, input) in [
            ("portal.key_create", json!({ "name": "ours" })),
            ("portal.key_list", json!({})),
            ("portal.key_revoke", json!({ "id": key_id })),
        ] {
            assert!(
                matches!(
                    commit(&db.state, &who, name, input).await,
                    Err(CommandError::Forbidden(_))
                ),
                "{} ran {name}",
                who.name
            );
        }
    }
    // A contact of another vendor sees none of this vendor's keys and
    // can't revoke one: it is not found, like an id that doesn't exist.
    let other = vendor(&db.state, &person("robert"), "Granite Co").await;
    let lee = add_contact(&db, &other, "lee@granite.example").await;
    let lee = contact_actor(&other, &lee);
    let listed = commit(&db.state, &lee, "portal.key_list", json!({}))
        .await
        .unwrap();
    assert_eq!(listed["result"]["keys"], json!([]));
    for id in [key_id.clone(), Uuid::new_v4().to_string()] {
        assert!(matches!(
            commit(&db.state, &lee, "portal.key_revoke", json!({ "id": id })).await,
            Err(CommandError::NotFound(_))
        ));
    }
    assert_eq!(works(&db, &secret).await, StatusCode::OK);
    // A contact whose vendor id is forged to another vendor's has no scope.
    let forged = Actor::vendor_contact(
        DEFAULT_ORG,
        v.parse().unwrap(),
        lee.portal.as_ref().unwrap().contact_id,
    );
    assert!(matches!(
        commit(
            &db.state,
            &forged,
            "portal.key_create",
            json!({ "name": "x" })
        )
        .await,
        Err(CommandError::Forbidden(_))
    ));

    // The company lists with read access and revokes as a person; an agent
    // reads the list but never revokes.
    let seen = commit(
        &db.state,
        &agent("bot"),
        "vendor.key_list",
        json!({ "vendor_id": v }),
    )
    .await
    .unwrap();
    assert_eq!(seen["result"]["keys"][0]["id"], key_id.as_str());
    assert!(!seen.to_string().contains(&hash_key(&secret)));
    assert!(matches!(
        commit(
            &db.state,
            &agent("bot"),
            "vendor.key_revoke",
            json!({ "id": key_id })
        )
        .await,
        Err(CommandError::PersonOnly(_))
    ));
    db.drop().await;
}

async fn works(db: &TestDb, key: &str) -> StatusCode {
    portal_get(db, key, "portal.invoices", json!({}))
        .await
        .status
}

async fn works_on_mcp(db: &TestDb, key: &str) -> StatusCode {
    call(
        db,
        mcp(
            key,
            json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }),
        ),
    )
    .await
    .status
}

async fn new_key(db: &TestDb, contact: &Actor, name: &str) -> (String, String) {
    let made = commit(
        &db.state,
        contact,
        "portal.key_create",
        json!({ "name": name }),
    )
    .await
    .unwrap();
    (
        made["result"]["id"].as_str().unwrap().to_owned(),
        made["result"]["key"].as_str().unwrap().to_owned(),
    )
}

#[tokio::test]
async fn revoked_and_expired_keys_and_cut_off_contacts_are_refused() {
    let Some((db, _)) = db().await else { return };
    let (v, c, _b, key_id, secret) = setup(&db).await;
    assert_eq!(works(&db, &secret).await, StatusCode::OK);
    assert_eq!(works_on_mcp(&db, &secret).await, StatusCode::OK);

    // The vendor revokes it in the portal; a second revoke is an error.
    let contact = contact_actor(&v, &c);
    let revoked = commit(
        &db.state,
        &contact,
        "portal.key_revoke",
        json!({ "id": key_id }),
    )
    .await
    .unwrap();
    assert_eq!(revoked["events"], json!(["vendor_api_key.revoked"]));
    assert_eq!(works(&db, &secret).await, StatusCode::UNAUTHORIZED);
    assert_eq!(works_on_mcp(&db, &secret).await, StatusCode::UNAUTHORIZED);
    assert!(matches!(
        commit(
            &db.state,
            &contact,
            "portal.key_revoke",
            json!({ "id": key_id })
        )
        .await,
        Err(CommandError::Conflict(_))
    ));
    // A key revoked between the sign-in check and the read is refused by
    // the read itself.
    let stale = Actor::vendor_key(
        DEFAULT_ORG,
        v.parse().unwrap(),
        c.parse().unwrap(),
        key_id.parse().unwrap(),
    );
    assert!(matches!(
        commit(&db.state, &stale, "portal.invoices", json!({})).await,
        Err(CommandError::Forbidden(_))
    ));

    // A person at the company revokes a fresh key.
    let (id2, secret2) = new_key(&db, &contact, "second").await;
    let revoked = commit(
        &db.state,
        &person("robert"),
        "vendor.key_revoke",
        json!({ "id": id2 }),
    )
    .await
    .unwrap();
    assert_eq!(revoked["events"], json!(["vendor_api_key.revoked"]));
    assert_eq!(works(&db, &secret2).await, StatusCode::UNAUTHORIZED);
    assert!(matches!(
        commit(
            &db.state,
            &person("robert"),
            "vendor.key_revoke",
            json!({ "id": id2 })
        )
        .await,
        Err(CommandError::Conflict(_))
    ));
    // A revoke from another company is not found.
    let org2 = db.add_org().await;
    let (id_live, secret_live) = new_key(&db, &contact, "live").await;
    assert!(matches!(
        commit(
            &db.state,
            &Actor::administrator(org2, "admin"),
            "vendor.key_revoke",
            json!({ "id": id_live }),
        )
        .await,
        Err(CommandError::NotFound(_))
    ));
    assert_eq!(works(&db, &secret_live).await, StatusCode::OK);

    // An expired key is refused once its time passes.
    let made = commit(
        &db.state,
        &contact,
        "portal.key_create",
        json!({ "name": "short", "expires_at": "2027-01-21T08:00:00Z" }),
    )
    .await
    .unwrap();
    let secret3 = made["result"]["key"].as_str().unwrap().to_owned();
    assert_eq!(works(&db, &secret3).await, StatusCode::OK);
    *db.clock.lock().unwrap() += Duration::days(2);
    assert_eq!(works(&db, &secret3).await, StatusCode::UNAUTHORIZED);
    assert_eq!(works(&db, &secret_live).await, StatusCode::OK);
    // A key that would already be expired, or would last more than a
    // year, is refused as input.
    for at in ["2027-01-01T00:00:00Z", "2029-01-01T00:00:00Z"] {
        assert!(
            matches!(
                commit(
                    &db.state,
                    &contact,
                    "portal.key_create",
                    json!({ "name": "bad", "expires_at": at }),
                )
                .await,
                Err(CommandError::Invalid(_))
            ),
            "{at}"
        );
    }
    // Without a date a key lasts a year.
    let (_, secret_year) = new_key(&db, &contact, "year").await;
    *db.clock.lock().unwrap() += Duration::days(364);
    assert_eq!(works(&db, &secret_year).await, StatusCode::OK);
    *db.clock.lock().unwrap() += Duration::days(2);
    assert_eq!(works(&db, &secret_year).await, StatusCode::UNAUTHORIZED);

    // Removing the contact revokes the keys it made, in the same command.
    let (_, secret4) = new_key(&db, &contact, "fourth").await;
    assert_eq!(works(&db, &secret4).await, StatusCode::OK);
    let removed = commit(
        &db.state,
        &person("robert"),
        "vendor.contact_remove",
        json!({ "contact_id": c }),
    )
    .await
    .unwrap();
    // Every key of the contact that wasn't revoked yet, expired or not.
    assert_eq!(removed["result"]["ended"]["keys_revoked"], 4, "{removed}");
    assert_eq!(works(&db, &secret4).await, StatusCode::UNAUTHORIZED);
    assert_eq!(works_on_mcp(&db, &secret4).await, StatusCode::UNAUTHORIZED);
    // The same address added again is a new contact: the old key stays dead.
    add_contact(&db, &v, "pat@quarry.example").await;
    assert_eq!(works(&db, &secret4).await, StatusCode::UNAUTHORIZED);
    db.drop().await;
}

#[tokio::test]
async fn stopping_access_or_the_portal_revokes_keys_for_good() {
    let Some((db, _)) = db().await else { return };
    let (v, c, _b, _key_id, secret) = setup(&db).await;
    // A second contact of the same vendor has its own key.
    let sam = add_contact(&db, &v, "sam@quarry.example").await;
    let (_, sams) = new_key(&db, &contact_actor(&v, &sam), "sam").await;

    // Stopping one contact's access revokes that contact's keys only, and
    // giving access back revives nothing.
    let off = commit(
        &db.state,
        &person("robert"),
        "vendor.contact_set_access",
        json!({ "contact_id": c, "portal_access": false }),
    )
    .await
    .unwrap();
    assert_eq!(off["result"]["ended"]["keys_revoked"], 1, "{off}");
    assert_eq!(works(&db, &secret).await, StatusCode::UNAUTHORIZED);
    assert_eq!(works(&db, &sams).await, StatusCode::OK);
    commit(
        &db.state,
        &person("robert"),
        "vendor.contact_set_access",
        json!({ "contact_id": c, "portal_access": true }),
    )
    .await
    .unwrap();
    assert_eq!(works(&db, &secret).await, StatusCode::UNAUTHORIZED);

    // Turning the portal off revokes every key; on again revives none.
    commit(
        &db.state,
        &person("robert"),
        "vendor_portal.configure",
        json!({ "enabled": false }),
    )
    .await
    .unwrap();
    assert_eq!(works(&db, &sams).await, StatusCode::UNAUTHORIZED);
    portal_on(&db).await;
    assert_eq!(works(&db, &sams).await, StatusCode::UNAUTHORIZED);
    let listed = commit(
        &db.state,
        &person("robert"),
        "vendor.key_list",
        json!({ "vendor_id": v }),
    )
    .await
    .unwrap();
    let keys = listed["result"]["keys"].as_array().unwrap();
    assert_eq!(keys.len(), 2);
    assert!(keys.iter().all(|k| k["revoked_at"].is_string()), "{keys:?}");
    db.drop().await;
}

#[tokio::test]
async fn a_server_without_a_portal_takes_no_vendor_key() {
    let Some((mut db, _)) = db().await else {
        return;
    };
    let (_v, _c, _b, _key_id, secret) = setup(&db).await;
    assert_eq!(works(&db, &secret).await, StatusCode::OK);
    db.state.portal = None;
    let rest = portal_get(&db, &secret, "portal.invoices", json!({})).await;
    assert_ne!(rest.status, StatusCode::OK, "{}", rest.body);
    assert_eq!(works_on_mcp(&db, &secret).await, StatusCode::UNAUTHORIZED);
    db.drop().await;
}

#[tokio::test]
async fn use_is_on_the_record_and_the_secret_never_is() {
    let Some((db, _)) = db().await else { return };
    let (v, _c, b, key_id, secret) = setup(&db).await;

    // Each read is an event under the key's own actor, naming the command.
    let read = portal_get(&db, &secret, "portal.invoices", json!({})).await;
    assert_eq!(read.body["events"], json!(["vendor_api_key.used"]));
    portal_get(&db, &secret, "portal.invoice", json!({ "id": b })).await;
    // A read that finds nothing leaves no event.
    let missing = Uuid::new_v4();
    portal_get(&db, &secret, "portal.invoice", json!({ "id": missing })).await;
    let all = events(&db, DEFAULT_ORG).await;
    let mut used: Vec<(String, String)> = all
        .iter()
        .filter(|e| e.kind == "vendor_api_key.used")
        .map(|e| {
            assert_eq!(e.actor, format!("vendor_key:{key_id}"));
            assert_eq!(e.entity_id.map(|id| id.to_string()), Some(v.clone()));
            assert_eq!(e.payload["key_id"], key_id.as_str());
            (
                e.actor.clone(),
                e.payload["command"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    used.sort();
    assert_eq!(
        used.iter().map(|u| u.1.as_str()).collect::<Vec<_>>(),
        ["portal.invoice", "portal.invoices"]
    );

    // A system polling is on the record once an hour per command, not once
    // a call: the same read again adds nothing until the hour has passed.
    let count = |all: &[payvy_store::Event]| {
        all.iter()
            .filter(|e| e.kind == "vendor_api_key.used")
            .count()
    };
    for _ in 0..3 {
        let again = portal_get(&db, &secret, "portal.invoices", json!({})).await;
        assert_eq!(again.status, StatusCode::OK);
    }
    assert_eq!(count(&events(&db, DEFAULT_ORG).await), 2);
    *db.clock.lock().unwrap() += Duration::minutes(61);
    portal_get(&db, &secret, "portal.invoices", json!({})).await;
    assert_eq!(count(&events(&db, DEFAULT_ORG).await), 3);

    // Lists, events and errors carry no secret and no hash.
    let company_keys = commit(
        &db.state,
        &person("robert"),
        "vendor.key_list",
        json!({ "vendor_id": v }),
    )
    .await
    .unwrap();
    let everything = format!("{company_keys} {}", serde_json::to_string(&all).unwrap());
    assert!(
        everything.contains("vendor_api_key.created"),
        "{everything}"
    );
    assert!(!everything.contains(&secret), "secret leaked");
    assert!(!everything.contains(&hash_key(&secret)), "hash leaked");
    let secret_part = secret.rsplit('_').next().unwrap();
    assert!(!everything.contains(secret_part), "secret leaked");
    // Only the hash is stored.
    let mut tx = db.state.store.begin(DEFAULT_ORG).await.unwrap();
    let stored: String = sqlx::query_scalar("SELECT key_hash FROM vendor_api_keys WHERE id = $1")
        .bind(key_id.parse::<Uuid>().unwrap())
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    tx.rollback().await.unwrap();
    assert_eq!(stored, hash_key(&secret));
    assert!(!stored.contains(secret_part));

    // Wrong, malformed and another kind of key: all the same refusal.
    let wrong = format!("pvk_{DEFAULT_ORG}_{}", "0".repeat(64));
    for bad in [
        wrong.as_str(),
        "pvk_00000000-0000-0000-0000-000000000001_0000000000000000000000000000000000000000000000000000000000000000",
        "pvk_nope",
        "not-a-key",
    ] {
        let res = portal_get(&db, bad, "portal.invoices", json!({})).await;
        assert_eq!(res.status, StatusCode::UNAUTHORIZED, "{bad}");
        assert!(!res.body.to_string().contains(&secret));
    }
    db.drop().await;
}

#[tokio::test]
async fn a_key_is_rate_limited_by_itself() {
    let Some((db, _)) = db().await else { return };
    let (v, c, _b, key_id, secret) = setup(&db).await;
    let (_, other) = new_key(&db, &contact_actor(&v, &c), "other").await;
    let now = *db.clock.lock().unwrap();
    for _ in 0..payvy_server::VENDOR_KEY_LIMIT {
        assert!(db.state.vendor_key_limiter.check(
            &format!("vendor_key:{key_id}"),
            now,
            payvy_server::VENDOR_KEY_LIMIT
        ));
    }
    let limited = portal_get(&db, &secret, "portal.invoices", json!({})).await;
    assert_eq!(
        limited.status,
        StatusCode::TOO_MANY_REQUESTS,
        "{}",
        limited.body
    );
    assert_eq!(limited.body["error"]["code"], "rate_limited");
    assert_eq!(
        works_on_mcp(&db, &secret).await,
        StatusCode::TOO_MANY_REQUESTS
    );
    // Another key of the same vendor is not held back by it.
    assert_eq!(works(&db, &other).await, StatusCode::OK);
    // The window passes.
    *db.clock.lock().unwrap() += Duration::minutes(16);
    assert_eq!(works(&db, &secret).await, StatusCode::OK);
    db.drop().await;
}

#[tokio::test]
async fn a_vendor_has_at_most_twenty_live_keys() {
    let Some((db, _)) = db().await else { return };
    let (v, c, _b, key_id, _secret) = setup(&db).await;
    let contact = contact_actor(&v, &c);
    for n in 1..20 {
        new_key(&db, &contact, &format!("key-{n}")).await;
    }
    assert!(matches!(
        commit(
            &db.state,
            &contact,
            "portal.key_create",
            json!({ "name": "one too many" })
        )
        .await,
        Err(CommandError::Conflict(_))
    ));
    // Revoking one makes room.
    commit(
        &db.state,
        &contact,
        "portal.key_revoke",
        json!({ "id": key_id }),
    )
    .await
    .unwrap();
    let (room, _) = new_key(&db, &contact, "room").await;

    // What the vendor is shown about its keys names nobody at the company.
    commit(
        &db.state,
        &person("robert"),
        "vendor.key_revoke",
        json!({ "id": room }),
    )
    .await
    .unwrap();
    let shown = commit(&db.state, &contact, "portal.key_list", json!({}))
        .await
        .unwrap()["result"]
        .to_string();
    for hidden in [
        "revoked_by",
        "created_by",
        "contact_id",
        "robert",
        "vendor_contact:",
    ] {
        assert!(!shown.contains(hidden), "{hidden}: {shown}");
    }
    assert!(shown.contains("\"yours\":true"), "{shown}");

    // Making and revoking in a loop runs out too: forty keys a day.
    let mut last = new_key(&db, &contact, "loop-0").await.0;
    for n in 1..19 {
        commit(
            &db.state,
            &contact,
            "portal.key_revoke",
            json!({ "id": last }),
        )
        .await
        .unwrap();
        last = new_key(&db, &contact, &format!("loop-{n}")).await.0;
    }
    commit(
        &db.state,
        &contact,
        "portal.key_revoke",
        json!({ "id": last }),
    )
    .await
    .unwrap();
    assert!(matches!(
        commit(
            &db.state,
            &contact,
            "portal.key_create",
            json!({ "name": "forty-first" })
        )
        .await,
        Err(CommandError::RateLimited(_))
    ));
    for bad in ["", "   ", &"x".repeat(81)] {
        assert!(matches!(
            commit(
                &db.state,
                &contact,
                "portal.key_create",
                json!({ "name": bad })
            )
            .await,
            Err(CommandError::Invalid(_))
        ));
    }
    db.drop().await;
}

#[tokio::test]
async fn previewing_key_creation_makes_no_key() {
    let Some((db, _)) = db().await else { return };
    portal_on(&db).await;
    let v = vendor(&db.state, &person("robert"), "Quarry Supply").await;
    let c = add_contact(&db, &v, "pat@quarry.example").await;
    let contact = contact_actor(&v, &c);
    commands::run(
        &db.state,
        &contact,
        "portal.key_create",
        json!({ "name": "draft" }),
        Mode::Preview,
    )
    .await
    .unwrap();
    let listed = commit(&db.state, &contact, "portal.key_list", json!({}))
        .await
        .unwrap();
    assert_eq!(listed["result"]["keys"], json!([]));
    assert!(
        events(&db, DEFAULT_ORG)
            .await
            .iter()
            .all(|e| !e.kind.starts_with("vendor_api_key."))
    );
    db.drop().await;
}
