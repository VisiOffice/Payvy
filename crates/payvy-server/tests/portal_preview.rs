//! "View vendor portal": a person at the company looks at a vendor's portal
//! as the vendor sees it, read-only. No contact is signed in; the person
//! runs the listed portal reads scoped to that vendor, and every other
//! portal command answers "Preview is read-only". Through the dispatcher
//! for the gates, and through the real router for the ticket.

use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use payvy_domain::commands::{COMMANDS, PORTAL_PREVIEW_COMMANDS, RiskTier};
use payvy_domain::permissions::Permission;
use payvy_server::auth::Auth;
use payvy_server::commands::{self, CommandError, Mode, PREVIEW_HEADER};
use payvy_server::mailer::{Mail, Mailer};
use payvy_server::portal::Portal;
use payvy_server::{Actor, hash_key};
use payvy_store::{ActorKind, DEFAULT_ORG};
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;

mod common;
use common::{TestDb, agent, bill, commit, confirm, person, vendor};

const APP: &str = "https://app.example.com";
const PORTAL: &str = "https://vendors.example.com";

async fn db() -> Option<TestDb> {
    let mut db = TestDb::new().await?;
    let sent: Arc<Mutex<Vec<Mail>>> = Arc::new(Mutex::new(Vec::new()));
    db.state = db
        .state
        .clone()
        .with_auth(Auth::new(APP, Mailer::Memory(sent)))
        .with_portal(Portal::new(PORTAL).unwrap());
    Some(db)
}

async fn add_person(db: &TestDb, actor: &str, roles: Value) -> Actor {
    commit(
        &db.state,
        &person("robert"),
        "person.add",
        json!({ "email": format!("{actor}@acme.example"), "name": actor, "actor": actor, "roles": roles }),
    )
    .await
    .unwrap();
    Actor::person(DEFAULT_ORG, actor)
}

async fn add_contact(db: &TestDb, vendor_id: &str, email: &str) -> Actor {
    let id = commit(
        &db.state,
        &person("robert"),
        "vendor.contact_add",
        json!({ "vendor_id": vendor_id, "email": email, "name": "A Contact" }),
    )
    .await
    .unwrap()["result"]["contact"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    Actor::vendor_contact(DEFAULT_ORG, vendor_id.parse().unwrap(), id.parse().unwrap())
}

fn previewing(who: &Actor, vendor_id: &str) -> Actor {
    who.clone().previewing(vendor_id.parse().unwrap())
}

async fn events(db: &TestDb, org: Uuid) -> Vec<payvy_store::Event> {
    let mut tx = db.state.store.begin(org).await.unwrap();
    let events = payvy_store::list_events(&mut tx, None, 500).await.unwrap();
    tx.rollback().await.unwrap();
    events
}

async fn count(db: &TestDb, table_sql: &'static str) -> i64 {
    let mut tx = db.state.store.begin(DEFAULT_ORG).await.unwrap();
    let n: i64 = sqlx::query_scalar(table_sql)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    tx.rollback().await.unwrap();
    n
}

/// What a read answered: its result, or its refusal in words.
async fn answer(db: &TestDb, who: &Actor, name: &str, input: Value) -> Result<Value, String> {
    commit(&db.state, who, name, input)
        .await
        .map(|out| {
            assert_eq!(out["events"], json!([]), "{name} wrote an event");
            out["result"].clone()
        })
        .map_err(|e| format!("{}: {e}", e.code()))
}

struct World {
    vendor: String,
    /// Wrote a reply and made a key.
    pat: Actor,
    /// Wrote nothing: what a contact of the vendor sees, with nothing "yours".
    lee: Actor,
    ada: Actor,
    open_bill: String,
    paid_bill: String,
}

/// A vendor with two contacts, an invoice with a question and a reply, a
/// disputed invoice paid by check, and an API key.
async fn world(db: &TestDb) -> World {
    commit(
        &db.state,
        &person("robert"),
        "vendor_portal.configure",
        json!({ "enabled": true }),
    )
    .await
    .unwrap();
    let ada = add_person(db, "ada", json!(["admin"])).await;
    let v = vendor(&db.state, &person("robert"), "Quarry Supply").await;
    let pat = add_contact(db, &v, "pat@quarry.example").await;
    let lee = add_contact(db, &v, "lee@quarry.example").await;
    let open_bill = bill(&db.state, &person("robert"), &v, "INV-1", 45_900).await;
    commit(
        &db.state,
        &ada,
        "bill.message_send",
        json!({ "bill_id": open_bill, "body": "Which site is this for?" }),
    )
    .await
    .unwrap();
    commit(
        &db.state,
        &pat,
        "portal.reply",
        json!({ "id": open_bill, "body": "The north yard." }),
    )
    .await
    .unwrap();
    let paid_bill = bill(&db.state, &person("robert"), &v, "INV-2", 10_000).await;
    commit(
        &db.state,
        &person("robert"),
        "bill.dispute",
        json!({ "bill_id": paid_bill, "disputed_cents": 2_000, "reason": "INTERNAL-REASON",
                "vendor_note": "Two pallets arrived damaged." }),
    )
    .await
    .unwrap();
    confirm(
        &db.state,
        &ada,
        "bill.release",
        json!({ "bill_id": paid_bill, "pay_elsewhere": true, "send_remittance": false }),
    )
    .await
    .unwrap();
    confirm(
        &db.state,
        &ada,
        "bill.mark_paid",
        json!({ "bill_id": paid_bill, "paid_on": "2027-01-20", "method": "check",
                "reference": "Check 1042", "send_remittance": false }),
    )
    .await
    .unwrap();
    commit(
        &db.state,
        &pat,
        "portal.key_create",
        json!({ "name": "ar-agent" }),
    )
    .await
    .unwrap();
    World {
        vendor: v,
        pat,
        lee,
        ada,
        open_bill,
        paid_bill,
    }
}

/// An input for each previewable read. A command added to the list has no
/// input here and fails this test until someone gives it one.
async fn inputs(db: &TestDb, w: &World, name: &str) -> Vec<Value> {
    let payment = answer(db, &w.lee, "portal.payments", json!({}))
        .await
        .unwrap()["payments"][0]["id"]
        .clone();
    assert!(payment.is_string(), "the fixture has a payment");
    let missing = Uuid::new_v4();
    match name {
        "portal.whoami"
        | "portal.uploads"
        | "portal.payments"
        | "portal.payment_details"
        | "portal.key_list" => vec![json!({})],
        "portal.invoices" => vec![
            json!({}),
            json!({ "q": "INV-2" }),
            json!({ "q": "nothing" }),
        ],
        "portal.invoice" | "portal.messages" => vec![
            json!({ "id": w.open_bill }),
            json!({ "id": w.paid_bill }),
            json!({ "id": missing }),
        ],
        "portal.attachment" => vec![json!({ "document_id": missing })],
        "portal.payment" | "portal.payment_pdf" => {
            vec![json!({ "id": payment }), json!({ "id": missing })]
        }
        "portal.payment_details_form" => vec![json!({}), json!({ "entity_type": "personal" })],
        other => panic!("{other} is previewable but this test has no input for it"),
    }
}

#[tokio::test]
async fn each_previewable_read_answers_what_a_contact_gets() {
    let Some(db) = db().await else { return };
    let w = world(&db).await;
    let preview = previewing(&w.ada, &w.vendor);

    for name in PORTAL_PREVIEW_COMMANDS {
        for input in inputs(&db, &w, name).await {
            let contact = answer(&db, &w.lee, name, input.clone()).await;
            let seen = answer(&db, &preview, name, input.clone()).await;
            if *name == "portal.whoami" {
                // The one per-contact answer: no contact in a preview.
                let (contact, seen) = (contact.unwrap(), seen.unwrap());
                assert_eq!(seen["company"], contact["company"]);
                assert_eq!(seen["vendor"], contact["vendor"]);
                assert_eq!(seen["contact"], Value::Null);
                assert_eq!(seen["preview"], json!({ "portal_enabled": true }));
                assert_eq!(contact["contact"]["email"], "lee@quarry.example");
                continue;
            }
            assert_eq!(seen, contact, "{name} {input}");
        }
    }

    // The fixture is not empty: these reads returned real rows, the same.
    let invoices = answer(&db, &preview, "portal.invoices", json!({}))
        .await
        .unwrap();
    assert_eq!(invoices["invoices"].as_array().unwrap().len(), 2);
    let thread = answer(
        &db,
        &preview,
        "portal.messages",
        json!({ "id": w.open_bill }),
    )
    .await
    .unwrap();
    assert_eq!(thread["messages"].as_array().unwrap().len(), 2);
    // Nothing is "yours" in a preview: not the reply its author would see
    // as theirs, and not the question this very person wrote.
    for message in thread["messages"].as_array().unwrap() {
        assert_eq!(message["yours"], false, "{message}");
    }
    let pats = answer(&db, &w.pat, "portal.messages", json!({ "id": w.open_bill }))
        .await
        .unwrap();
    assert_eq!(pats["messages"][1]["yours"], true);
    let keys = answer(&db, &preview, "portal.key_list", json!({}))
        .await
        .unwrap();
    assert_eq!(keys["keys"].as_array().unwrap().len(), 1);
    assert_eq!(keys["keys"][0]["yours"], false);
    assert_eq!(keys["keys"][0]["last_used_at"], Value::Null);
    let text = keys.to_string();
    assert!(
        !text.contains("pvk_") && !text.contains("key_hash"),
        "{text}"
    );
    // The dispute's internal reason stays internal in a preview too.
    let all = format!(
        "{invoices}{thread}{}",
        answer(
            &db,
            &preview,
            "portal.messages",
            json!({ "id": w.paid_bill })
        )
        .await
        .unwrap()
    );
    assert!(all.contains("Two pallets arrived damaged."), "{all}");
    assert!(!all.contains("INTERNAL-REASON"), "{all}");

    // A previewed (rolled back) read answers the same as a committed one.
    let rolled = commands::run(
        &db.state,
        &preview,
        "portal.invoices",
        json!({}),
        Mode::Preview,
    )
    .await
    .unwrap();
    assert_eq!(rolled["result"], invoices);
}

#[tokio::test]
async fn every_other_portal_command_is_refused_in_a_preview() {
    let Some(db) = db().await else { return };
    let w = world(&db).await;
    let preview = previewing(&w.ada, &w.vendor);
    let before = events(&db, DEFAULT_ORG).await.len();
    let rows = "SELECT (SELECT count(*) FROM bill_messages) + (SELECT count(*) FROM vendor_api_keys)
                     + (SELECT count(*) FROM portal_uploads) + (SELECT count(*) FROM portal_payment_details)";
    let rows_before = count(&db, rows).await;

    let mut refused = Vec::new();
    for spec in COMMANDS
        .iter()
        .filter(|s| s.permission == Permission::Portal)
        .filter(|s| !PORTAL_PREVIEW_COMMANDS.contains(&s.name))
    {
        // Inputs a contact could really send, so a refusal is the gate's
        // and not a parse error.
        let input = match spec.name {
            "portal.reply" => json!({ "id": w.open_bill, "body": "from a preview" }),
            "portal.upload" => json!({ "filename": "a.pdf", "content_base64": "JVBERi0=" }),
            "portal.payment_details_submit" => json!({ "fields": {} }),
            "portal.key_create" => json!({ "name": "from a preview" }),
            "portal.key_revoke" => json!({ "id": Uuid::new_v4() }),
            _ => json!({}),
        };
        for mode in [
            Mode::Preview,
            Mode::Commit {
                confirm_token: None,
            },
        ] {
            let err = commands::run(&db.state, &preview, spec.name, input.clone(), mode.clone())
                .await
                .unwrap_err();
            assert!(
                matches!(&err, CommandError::Forbidden(m) if m == "Preview is read-only"),
                "{} {mode:?}: {err}",
                spec.name
            );
        }
        refused.push(spec.name);
    }
    // Every portal write is among them.
    for name in [
        "portal.reply",
        "portal.upload",
        "portal.payment_details_invite",
        "portal.payment_details_submit",
        "portal.key_create",
        "portal.key_revoke",
    ] {
        assert!(refused.contains(&name), "{name}");
    }
    for spec in COMMANDS
        .iter()
        .filter(|s| s.permission == Permission::Portal)
    {
        if spec.tier != RiskTier::Read {
            assert!(refused.contains(&spec.name), "{}", spec.name);
        }
    }
    assert_eq!(events(&db, DEFAULT_ORG).await.len(), before);
    assert_eq!(count(&db, rows).await, rows_before);

    // Outside a preview a person still runs no portal command at all.
    for name in ["portal.invoices", "portal.reply"] {
        let err = commit(&db.state, &w.ada, name, json!({}))
            .await
            .unwrap_err();
        assert!(
            matches!(&err, CommandError::Forbidden(m) if m.contains("runs only in a vendor contact's portal session")),
            "{name}: {err}"
        );
    }
    // And previewing opens no company command a person didn't already have,
    // nor closes one.
    let got = commit(
        &db.state,
        &preview,
        "vendor.get",
        json!({ "vendor_id": w.vendor }),
    )
    .await
    .unwrap();
    assert_eq!(got["result"]["vendor"]["name"], "Quarry Supply");
}

#[tokio::test]
async fn only_people_who_can_see_the_vendor_preview_it() {
    let Some(db) = db().await else { return };
    let w = world(&db).await;
    let hidden = vendor(&db.state, &person("robert"), "Granite Co").await;
    bill(&db.state, &person("robert"), &hidden, "GRANITE-1", 7_700).await;

    // Another company's vendor is not found, opening or reading.
    let other = db.add_org().await;
    let them = Actor::administrator(other, "admin");
    let theirs = vendor(&db.state, &them, "Elsewhere Supply").await;
    bill(&db.state, &them, &theirs, "ELSEWHERE-1", 6_600).await;
    let open = commit(
        &db.state,
        &w.ada,
        "vendor.portal_preview",
        json!({ "vendor_id": theirs }),
    )
    .await
    .unwrap_err();
    assert!(matches!(open, CommandError::NotFound("vendor")), "{open}");
    for name in PORTAL_PREVIEW_COMMANDS {
        let err = commit(&db.state, &previewing(&w.ada, &theirs), name, json!({}))
            .await
            .unwrap_err();
        assert!(
            matches!(
                err,
                CommandError::NotFound("vendor") | CommandError::Invalid(_)
            ),
            "{name}: {err}"
        );
    }
    let read = answer(
        &db,
        &previewing(&w.ada, &theirs),
        "portal.invoices",
        json!({}),
    )
    .await;
    assert_eq!(read.unwrap_err(), "not_found: vendor not found");

    // A vendor owner sees only their own vendors, on the vendor page and
    // in a preview alike.
    let olive = add_person(&db, "olive", json!(["vendor_owner"])).await;
    commit(
        &db.state,
        &w.ada,
        "vendor.update",
        json!({ "vendor_id": w.vendor, "owner_actor": "olive" }),
    )
    .await
    .unwrap();
    let opened = commit(
        &db.state,
        &olive,
        "vendor.portal_preview",
        json!({ "vendor_id": w.vendor }),
    )
    .await
    .unwrap();
    assert_eq!(opened["events"], json!(["vendor.portal_previewed"]));
    let own = answer(
        &db,
        &previewing(&olive, &w.vendor),
        "portal.invoices",
        json!({}),
    )
    .await
    .unwrap();
    assert_eq!(
        own,
        answer(&db, &w.lee, "portal.invoices", json!({}))
            .await
            .unwrap()
    );
    let open = commit(
        &db.state,
        &olive,
        "vendor.portal_preview",
        json!({ "vendor_id": hidden }),
    )
    .await
    .unwrap_err();
    assert!(matches!(open, CommandError::NotFound("vendor")), "{open}");
    let read = answer(
        &db,
        &previewing(&olive, &hidden),
        "portal.invoices",
        json!({}),
    )
    .await;
    assert_eq!(read.unwrap_err(), "not_found: vendor not found");
    // Someone removed from the company previews nothing.
    commit(
        &db.state,
        &w.ada,
        "person.remove",
        json!({ "actor": "olive" }),
    )
    .await
    .unwrap();
    let gone = commit(
        &db.state,
        &previewing(&olive, &w.vendor),
        "portal.invoices",
        json!({}),
    )
    .await
    .unwrap_err();
    assert!(matches!(gone, CommandError::Forbidden(_)), "{gone}");

    // Agents never preview: the command is person-only, and marking an
    // agent as previewing changes nothing.
    let clerk = agent("clerk");
    let open = commit(
        &db.state,
        &clerk,
        "vendor.portal_preview",
        json!({ "vendor_id": w.vendor }),
    )
    .await
    .unwrap_err();
    assert!(matches!(open, CommandError::PersonOnly(_)), "{open}");
    let marked = previewing(&clerk, &w.vendor);
    assert_eq!(marked.kind, ActorKind::Agent);
    assert_eq!(marked.preview_vendor(), None);
    let connection = Actor::connection(DEFAULT_ORG, Uuid::new_v4(), "claude", vec!["read".into()]);
    for who in [marked, previewing(&connection, &w.vendor)] {
        for name in ["portal.invoices", "portal.reply"] {
            let err = commit(&db.state, &who, name, json!({})).await.unwrap_err();
            assert!(matches!(err, CommandError::Forbidden(_)), "{name}: {err}");
        }
    }
    // A vendor contact is not made a previewer either: it keeps its own
    // vendor.
    let pat_marked = previewing(&w.pat, &hidden);
    assert_eq!(pat_marked.preview_vendor(), None);
    let pats = answer(&db, &pat_marked, "portal.invoices", json!({}))
        .await
        .unwrap();
    assert!(!pats.to_string().contains("GRANITE-1"), "{pats}");
}

#[tokio::test]
async fn it_works_with_no_contacts_and_the_portal_off_and_is_on_the_record() {
    let Some(db) = db().await else { return };
    let ada = add_person(&db, "ada", json!(["admin"])).await;
    let v = vendor(&db.state, &person("robert"), "Quarry Supply").await;
    bill(&db.state, &person("robert"), &v, "INV-1", 45_900).await;
    let before = events(&db, DEFAULT_ORG).await.len();

    // A preview of the command itself opens nothing.
    let looked = commands::run(
        &db.state,
        &ada,
        "vendor.portal_preview",
        json!({ "vendor_id": v }),
        Mode::Preview,
    )
    .await
    .unwrap();
    assert_eq!(looked["result"]["ticket"], Value::Null);
    assert_eq!(events(&db, DEFAULT_ORG).await.len(), before);

    let opened = commit(
        &db.state,
        &ada,
        "vendor.portal_preview",
        json!({ "vendor_id": v }),
    )
    .await
    .unwrap();
    assert_eq!(opened["events"], json!(["vendor.portal_previewed"]));
    let result = &opened["result"];
    assert_eq!(
        result["vendor"],
        json!({ "id": v, "name": "Quarry Supply" })
    );
    assert_eq!(
        result["portal"],
        json!({ "enabled": false, "available": true, "contacts_with_access": 0 })
    );
    assert!(result["ticket"].is_string());
    assert_eq!(result["commands"], json!(PORTAL_PREVIEW_COMMANDS));

    let all = events(&db, DEFAULT_ORG).await;
    assert_eq!(all.len(), before + 1);
    let event = all
        .iter()
        .find(|e| e.kind == "vendor.portal_previewed")
        .unwrap();
    assert_eq!(event.actor, "ada");
    assert_eq!(event.entity_id, Some(v.parse().unwrap()));
    assert_eq!(
        event.payload,
        json!({ "vendor_id": v, "person": "ada", "portal_enabled": false })
    );

    // Every read works with the portal off and nobody invited.
    let preview = previewing(&ada, &v);
    let me = answer(&db, &preview, "portal.whoami", json!({}))
        .await
        .unwrap();
    assert_eq!(me["vendor"]["name"], "Quarry Supply");
    assert_eq!(me["contact"], Value::Null);
    assert_eq!(me["preview"], json!({ "portal_enabled": false }));
    let invoices = answer(&db, &preview, "portal.invoices", json!({}))
        .await
        .unwrap();
    assert_eq!(invoices["invoices"][0]["invoice_number"], "INV-1");
    for name in [
        "portal.payments",
        "portal.uploads",
        "portal.payment_details",
        "portal.key_list",
    ] {
        answer(&db, &preview, name, json!({})).await.unwrap();
    }

    // Reads in a preview leave no trace of a contact or a key: no event at
    // all, no contact row, no session, no link, no upload.
    let after = events(&db, DEFAULT_ORG).await;
    assert_eq!(after.len(), before + 1);
    assert!(
        after.iter().all(|e| e.kind != "vendor_api_key.used"
            && !e.kind.starts_with("portal.")
            && !e.actor.starts_with("vendor_contact:")
            && !e.actor.starts_with("vendor_key:")),
        "{after:?}"
    );
    assert_eq!(
        count(
            &db,
            "SELECT (SELECT count(*) FROM vendor_contacts) + (SELECT count(*) FROM portal_sessions)
                  + (SELECT count(*) FROM portal_links) + (SELECT count(*) FROM portal_uploads)
                  + (SELECT count(*) FROM vendor_api_keys)"
        )
        .await,
        0
    );
}

#[tokio::test]
async fn preview_reads_touch_no_key_and_no_session() {
    let Some(db) = db().await else { return };
    let w = world(&db).await;
    let state = "SELECT md5(string_agg(t::text, '|')) FROM (
                   SELECT 'k' || id::text || coalesce(last_used_at::text, '-') AS t FROM vendor_api_keys
                   UNION ALL SELECT 's' || token_hash || last_seen_at::text FROM portal_sessions
                   UNION ALL SELECT 'c' || id::text FROM vendor_contacts
                   ORDER BY 1) x";
    async fn digest(db: &TestDb, sql: &'static str) -> Option<String> {
        let mut tx = db.state.store.begin(DEFAULT_ORG).await.unwrap();
        let d: Option<String> = sqlx::query_scalar(sql).fetch_one(&mut *tx).await.unwrap();
        tx.rollback().await.unwrap();
        d
    }
    let before = digest(&db, state).await;
    let events_before = events(&db, DEFAULT_ORG).await.len();
    let preview = previewing(&w.ada, &w.vendor);
    for name in PORTAL_PREVIEW_COMMANDS {
        for input in inputs(&db, &w, name).await {
            let _ = answer(&db, &preview, name, input).await;
        }
    }
    assert_eq!(digest(&db, state).await, before);
    assert_eq!(events(&db, DEFAULT_ORG).await.len(), events_before);
}

struct Res {
    status: StatusCode,
    body: Value,
}

async fn post(db: &TestDb, path: &str, key: &str, ticket: Option<&str>, body: Value) -> Res {
    let mut req = Request::post(path)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::AUTHORIZATION, format!("Bearer {key}"));
    if let Some(ticket) = ticket {
        req = req.header(PREVIEW_HEADER, ticket);
    }
    let res = payvy_server::router(db.state.clone())
        .oneshot(req.body(Body::from(body.to_string())).unwrap())
        .await
        .unwrap();
    let status = res.status();
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    Res {
        status,
        body: serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    }
}

async fn key_for(db: &TestDb, actor: &str, kind: ActorKind, key: &str) {
    db.state
        .store
        .insert_api_key(DEFAULT_ORG, actor, kind, &hash_key(key))
        .await
        .unwrap();
}

#[tokio::test]
async fn the_ticket_is_one_persons_for_one_vendor_on_the_company_route() {
    let Some(db) = db().await else { return };
    let w = world(&db).await;
    let other_vendor = vendor(&db.state, &person("robert"), "Granite Co").await;
    add_person(&db, "ben", json!(["admin"])).await;
    key_for(&db, "ada", ActorKind::Person, "ada-key").await;
    key_for(&db, "ben", ActorKind::Person, "ben-key").await;
    key_for(&db, "clerk", ActorKind::Agent, "clerk-key").await;

    let opened = post(
        &db,
        "/api/commands/vendor.portal_preview",
        "ada-key",
        None,
        json!({ "input": { "vendor_id": w.vendor } }),
    )
    .await;
    assert_eq!(opened.status, StatusCode::OK, "{}", opened.body);
    let ticket = opened.body["result"]["ticket"].as_str().unwrap();
    let good = format!("{}:{ticket}", w.vendor);

    let read = post(
        &db,
        "/api/commands/portal.invoices",
        "ada-key",
        Some(&good),
        json!({}),
    )
    .await;
    assert_eq!(read.status, StatusCode::OK, "{}", read.body);
    assert_eq!(
        read.body["result"],
        answer(&db, &w.lee, "portal.invoices", json!({}))
            .await
            .unwrap()
    );
    assert_eq!(read.body["events"], json!([]));

    let write = post(
        &db,
        "/api/commands/portal.reply",
        "ada-key",
        Some(&good),
        json!({ "input": { "id": w.open_bill, "body": "hello" } }),
    )
    .await;
    assert_eq!(write.status, StatusCode::FORBIDDEN);
    assert_eq!(write.body["error"]["message"], "Preview is read-only");

    // No ticket, a made-up one, the ticket on another vendor, another
    // person with it, and an agent with it: none reads.
    let wrong_vendor = format!("{other_vendor}:{ticket}");
    let forged = format!("{}:1.{}", w.vendor, "0".repeat(64));
    for (key, header) in [
        ("ada-key", None),
        ("ada-key", Some(ticket)),
        ("ada-key", Some(forged.as_str())),
        ("ada-key", Some(wrong_vendor.as_str())),
        ("ben-key", Some(good.as_str())),
        ("clerk-key", Some(good.as_str())),
    ] {
        let res = post(&db, "/api/commands/portal.invoices", key, header, json!({})).await;
        assert_eq!(
            res.status,
            StatusCode::FORBIDDEN,
            "{key} {header:?}: {}",
            res.body
        );
        assert!(res.body.to_string().find("INV-1").is_none(), "{}", res.body);
    }
    // The ticket means nothing on the portal's own route, which takes only
    // a vendor contact's session or a vendor's key.
    let portal_route = post(
        &db,
        "/portal/api/commands/portal.invoices",
        "ada-key",
        Some(&good),
        json!({}),
    )
    .await;
    assert_eq!(portal_route.status, StatusCode::UNAUTHORIZED);
    // And it changes nothing on a company command.
    let company = post(
        &db,
        "/api/commands/vendor.get",
        "ada-key",
        Some(&good),
        json!({ "input": { "vendor_id": other_vendor } }),
    )
    .await;
    assert_eq!(company.status, StatusCode::OK, "{}", company.body);
}
