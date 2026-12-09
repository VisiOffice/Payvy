//! Vendor portal invoice uploads (issue #182): a vendor contact's file goes
//! through the same intake as an upload or an email, lands in the company's
//! inbox marked as from the portal, and is read and matched with the
//! signed-in vendor as a hint a person checks, never a silent match.

use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use base64::Engine;
use http_body_util::BodyExt;
use payvy_server::auth::{Auth, CLIENT_HEADER};
use payvy_server::commands::CommandError;
use payvy_server::mailer::{Mail, Mailer};
use payvy_server::portal::Portal;
use payvy_server::scan::{Scanner, Verdict};
use payvy_server::{Actor, AppState};
use payvy_store::DEFAULT_ORG;
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;

mod common;
use common::{TestDb, agent, commit, person, vendor};

const APP: &str = "https://app.example.com";
const PORTAL: &str = "https://vendors.example.com";

fn with_portal(state: AppState, sent: Arc<Mutex<Vec<Mail>>>) -> AppState {
    state
        .with_auth(Auth::new(APP, Mailer::Memory(sent)))
        .with_portal(Portal::new(PORTAL).unwrap())
}

/// A database with document storage and the portal, its portal on.
async fn db() -> Option<(TestDb, Arc<Mutex<Vec<Mail>>>)> {
    let mut db = TestDb::with_storage().await?;
    let sent = Arc::new(Mutex::new(Vec::new()));
    db.state = with_portal(db.state.clone(), sent.clone());
    commit(
        &db.state,
        &person("robert"),
        "vendor_portal.configure",
        json!({ "enabled": true }),
    )
    .await
    .unwrap();
    Some((db, sent))
}

async fn accept_uploads(db: &TestDb, input: Value) {
    commit(
        &db.state,
        &person("robert"),
        "vendor_portal.configure_uploads",
        input,
    )
    .await
    .unwrap();
}

/// A vendor and one of its contacts, as the portal session acts.
async fn contact_of(db: &TestDb, name: &str, email: &str) -> (String, Actor) {
    contact_at(&db.state, DEFAULT_ORG, &person("robert"), name, email).await
}

async fn contact_at(
    state: &AppState,
    org: Uuid,
    by: &Actor,
    name: &str,
    email: &str,
) -> (String, Actor) {
    let v = vendor(state, by, name).await;
    let c = commit(
        state,
        by,
        "vendor.contact_add",
        json!({ "vendor_id": v, "email": email, "name": "Pat" }),
    )
    .await
    .unwrap()["result"]["contact"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let actor = Actor::vendor_contact(org, v.parse().unwrap(), c.parse().unwrap());
    (v, actor)
}

/// A small PDF, different for every `tag`.
fn pdf(tag: &str) -> Vec<u8> {
    format!("%PDF-1.4\n% {tag}\n%%EOF\n").into_bytes()
}

fn b64(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

async fn upload(
    db: &TestDb,
    who: &Actor,
    filename: &str,
    bytes: &[u8],
    po: Option<&str>,
) -> Result<Value, CommandError> {
    let mut input = json!({ "filename": filename, "content_base64": b64(bytes) });
    if let Some(po) = po {
        input["po_number"] = json!(po);
    }
    commit(&db.state, who, "portal.upload", input)
        .await
        .map(|out| out["result"]["upload"].clone())
}

async fn portal_documents(db: &TestDb) -> Vec<Value> {
    commit(
        &db.state,
        &person("robert"),
        "document.list",
        json!({ "source": "portal" }),
    )
    .await
    .unwrap()["result"]["documents"]
        .as_array()
        .unwrap()
        .clone()
}

async fn uploads(db: &TestDb, who: &Actor) -> Value {
    commit(&db.state, who, "portal.uploads", json!({}))
        .await
        .unwrap()["result"]
        .clone()
}

async fn invoices(db: &TestDb, who: &Actor) -> Vec<Value> {
    commit(&db.state, who, "portal.invoices", json!({}))
        .await
        .unwrap()["result"]["invoices"]
        .as_array()
        .unwrap()
        .clone()
}

/// An agent's reading of the invoice, printed by `vendor_name`.
fn reading(vendor_name: &str, number: &str, po: Option<&str>) -> Value {
    json!({
        "kind": "invoice", "vendor_name": vendor_name, "vendor_email": null,
        "vendor_address": null, "account_number": null, "invoice_number": number,
        "invoice_date": "2027-01-10", "due_date": "2027-02-09", "terms": "Net 30", "currency": "USD",
        "po_number": po, "subtotal": "425.00", "tax": "34.00", "total": "459.00",
        "lines": [
            { "description": "30 yd roll-off haul", "amount": "300.00" },
            { "description": "Disposal, 2.5 tons", "amount": "125.00" }
        ],
        "notes": null, "invoices": []
    })
}

async fn read(db: &TestDb, document_id: &str, reading: Value) -> Value {
    commit(
        &db.state,
        &agent("quarry-ap"),
        "document.submit_reading",
        json!({ "document_id": document_id, "reading": reading, "model": "test" }),
    )
    .await
    .unwrap()["result"]
        .clone()
}

async fn events_of(db: &TestDb, kind: &str) -> Vec<Value> {
    commit(
        &db.state,
        &person("robert"),
        "event.list",
        json!({ "limit": 200 }),
    )
    .await
    .unwrap()["result"]["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["kind"] == kind)
        .cloned()
        .collect()
}

#[tokio::test]
async fn uploads_are_off_until_an_admin_turns_them_on() {
    let Some((db, _)) = db().await else { return };
    let (_, pat) = contact_of(&db, "Quarry Supply", "pat@quarry.example").await;

    let settings = commit(
        &db.state,
        &person("robert"),
        "vendor_portal.settings",
        json!({}),
    )
    .await
    .unwrap();
    assert_eq!(
        settings["result"]["uploads"],
        json!({ "accept_uploads": false, "max_mb": 20, "per_day": 50 })
    );
    assert!(matches!(
        upload(&db, &pat, "inv.pdf", &pdf("off"), None).await,
        Err(CommandError::Forbidden(_))
    ));
    assert_eq!(uploads(&db, &pat).await["accepting"], false);

    // Person-only: an agent can't open the door to outside files.
    assert!(matches!(
        commit(
            &db.state,
            &agent("bot"),
            "vendor_portal.configure_uploads",
            json!({ "accept_uploads": true }),
        )
        .await,
        Err(CommandError::PersonOnly(_))
    ));
    for bad in [
        json!({ "accept_uploads": true, "max_file_mb": 26 }),
        json!({ "accept_uploads": true, "max_file_mb": 0 }),
        json!({ "accept_uploads": true, "files_per_day": 501 }),
    ] {
        assert!(matches!(
            commit(
                &db.state,
                &person("robert"),
                "vendor_portal.configure_uploads",
                bad
            )
            .await,
            Err(CommandError::Invalid(_))
        ));
    }
    accept_uploads(&db, json!({ "accept_uploads": true })).await;
    // Nothing changed: an error, never a bare success.
    assert!(matches!(
        commit(
            &db.state,
            &person("robert"),
            "vendor_portal.configure_uploads",
            json!({ "accept_uploads": true }),
        )
        .await,
        Err(CommandError::Conflict(_))
    ));
    assert_eq!(
        events_of(&db, "vendor_portal.uploads_configured")
            .await
            .len(),
        1
    );
    assert_eq!(
        upload(&db, &pat, "inv.pdf", &pdf("on"), None)
            .await
            .unwrap()["status"],
        "received"
    );
    db.drop().await;
}

#[tokio::test]
async fn an_upload_is_an_inbox_document_read_and_matched_like_any_other() {
    let Some((db, _)) = db().await else { return };
    accept_uploads(&db, json!({ "accept_uploads": true })).await;
    let (v, pat) = contact_of(&db, "Quarry Supply", "pat@quarry.example").await;

    let up = upload(&db, &pat, "../INV-7.pdf", &pdf("inv-7"), Some(" PO-4410 "))
        .await
        .unwrap();
    assert_eq!(up["status"], "received");
    assert_eq!(up["label"], "Received");
    assert_eq!(up["filename"], "INV-7.pdf");
    assert_eq!(up["po_number"], "PO-4410");
    // Not read yet, so not an invoice in the list yet.
    assert!(up.get("invoice_id").is_none());

    // In the company's inbox, from the portal, with who sent it.
    let docs = portal_documents(&db).await;
    assert_eq!(docs.len(), 1);
    let doc = &docs[0];
    assert_eq!(doc["source"], "portal");
    assert_eq!(doc["status"], "inbox");
    assert_eq!(doc["portal_vendor_id"], v.as_str());
    assert_eq!(
        doc["submitted_by_contact"],
        pat.portal.unwrap().contact_id.to_string()
    );
    let doc_id = doc["id"].as_str().unwrap().to_owned();
    let other_sources = commit(
        &db.state,
        &person("robert"),
        "document.list",
        json!({ "source": "email" }),
    )
    .await
    .unwrap();
    assert_eq!(other_sources["result"]["documents"], json!([]));
    assert!(matches!(
        commit(
            &db.state,
            &person("robert"),
            "document.list",
            json!({ "source": "fax" })
        )
        .await,
        Err(CommandError::Invalid(_))
    ));
    let detail = commit(
        &db.state,
        &person("robert"),
        "document.get",
        json!({ "document_id": doc_id }),
    )
    .await
    .unwrap();
    let origin = &detail["result"]["document"]["portal"];
    assert_eq!(origin["vendor_name"], "Quarry Supply");
    assert_eq!(origin["contact_email"], "pat@quarry.example");
    assert_eq!(origin["po_number"], "PO-4410");

    // Events in the same transaction, by the contact.
    let received = events_of(&db, "document.received").await;
    assert_eq!(received.len(), 1);
    assert_eq!(received[0]["payload"]["source"], "portal");
    assert_eq!(received[0]["actor"], pat.name);
    let uploaded = events_of(&db, "portal.uploaded").await;
    assert_eq!(uploaded.len(), 1);
    assert_eq!(uploaded[0]["payload"]["outcome"], "received");
    assert_eq!(uploaded[0]["entity_id"], v.as_str());

    // Read like any inbox document. The printed name alone is a medium
    // match; the signed-in vendor agrees, so it is sure.
    let out = read(&db, &doc_id, reading("Quarry Supply Co", "INV-7", None)).await;
    assert_eq!(
        out["extraction"]["vendor_match"]["vendor_id"],
        v.as_str(),
        "{out:#}"
    );
    assert_eq!(out["extraction"]["vendor_match"]["confidence"], "high");
    let checks = out["extraction"]["checks"].as_array().unwrap();
    let portal_check = checks
        .iter()
        .find(|c| c["check"] == "portal_vendor")
        .unwrap();
    assert_eq!(portal_check["ok"], true);

    // The vendor sees it as Received, and the upload points to it.
    let list = invoices(&db, &pat).await;
    assert_eq!(list.len(), 1);
    assert_eq!(list[0]["status"], "received");
    assert_eq!(list[0]["invoice_number"], "INV-7");
    let mine = uploads(&db, &pat).await;
    assert_eq!(mine["uploads"][0]["invoice_id"], doc_id.as_str());

    // Payvy made no bill by itself.
    let bills = commit(&db.state, &person("robert"), "bill.list", json!({}))
        .await
        .unwrap();
    assert_eq!(bills["result"]["bills"], json!([]));

    // A person makes the bill; the vendor's PO number is its PO reference
    // because the invoice printed none.
    let input = out["bill_input"].clone();
    assert_eq!(input["vendor_id"], v.as_str());
    let made = commit(&db.state, &person("robert"), "bill.create", input)
        .await
        .unwrap();
    let bill = &made["result"]["bill"];
    assert_eq!(bill["po_reference"], "PO-4410", "{made:#}");
    let bill_id = bill["id"].as_str().unwrap().to_owned();
    let list = invoices(&db, &pat).await;
    assert_eq!(list.len(), 1);
    assert_eq!(list[0]["id"], bill_id.as_str());
    assert_ne!(list[0]["status"], "received");
    assert_eq!(
        uploads(&db, &pat).await["uploads"][0]["invoice_id"],
        bill_id.as_str()
    );
    db.drop().await;
}

#[tokio::test]
async fn a_reading_naming_another_vendor_is_flagged_never_reassigned() {
    let Some((db, _)) = db().await else { return };
    accept_uploads(&db, json!({ "accept_uploads": true })).await;
    let (v, pat) = contact_of(&db, "Quarry Supply", "pat@quarry.example").await;
    let (king, kim) = contact_of(&db, "King Environmental", "kim@kingenv.example").await;

    let up = upload(&db, &pat, "king.pdf", &pdf("king-189727"), Some("PO-1"))
        .await
        .unwrap();
    assert_eq!(up["status"], "received");
    let doc_id = portal_documents(&db).await[0]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let out = read(&db, &doc_id, reading("King Environmental", "189727", None)).await;
    let matched = &out["extraction"]["vendor_match"];
    // Still the vendor who sent it, never King; not sure, and flagged.
    assert_eq!(matched["vendor_id"], v.as_str(), "{out:#}");
    assert_eq!(matched["confidence"], "medium");
    let check = out["extraction"]["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["check"] == "portal_vendor")
        .unwrap()
        .clone();
    assert_eq!(check["ok"], false);
    assert!(
        check["detail"]
            .as_str()
            .unwrap()
            .contains("King Environmental")
    );
    assert_eq!(out["ready"], false);
    assert!(
        out["failed_checks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c == "portal_vendor")
    );

    // Neither vendor sees it as an invoice until a person decides.
    assert!(invoices(&db, &pat).await.is_empty());
    assert!(invoices(&db, &kim).await.is_empty());
    // King's contact doesn't see Quarry's upload.
    assert_eq!(uploads(&db, &kim).await["uploads"], json!([]));

    // A person who decides it is King's makes the bill; Quarry's PO number
    // doesn't follow it onto another vendor's bill.
    let mut input = out["bill_input"].clone();
    if input.is_null() {
        input = json!({
            "vendor_id": king, "invoice_number": "189727", "invoice_date": "2027-01-10",
            "amount_cents": 45_900, "document_id": doc_id,
            "extraction_id": out["extraction"]["id"],
        });
    }
    input["vendor_id"] = json!(king);
    let made = commit(&db.state, &person("robert"), "bill.create", input)
        .await
        .unwrap();
    assert!(made["result"]["bill"]["po_reference"].is_null(), "{made:#}");
    db.drop().await;
}

#[tokio::test]
async fn the_same_file_again_is_a_duplicate_with_its_date_and_says_nothing_of_others() {
    let Some((db, _)) = db().await else { return };
    accept_uploads(&db, json!({ "accept_uploads": true })).await;
    let (_, pat) = contact_of(&db, "Quarry Supply", "pat@quarry.example").await;
    let (_, kim) = contact_of(&db, "King Environmental", "kim@kingenv.example").await;
    let file = pdf("inv-9");
    upload(&db, &pat, "inv-9.pdf", &file, None).await.unwrap();

    db.advance(3);
    let again = upload(&db, &pat, "inv-9 (1).pdf", &file, None)
        .await
        .unwrap();
    assert_eq!(again["status"], "duplicate");
    assert_eq!(again["label"], "Duplicate");
    assert_eq!(again["received_on"], "2027-01-20");
    assert_eq!(portal_documents(&db).await.len(), 1);

    // Another vendor with the same bytes learns nothing about who sent them
    // or when: the company has the file, so it is received.
    let theirs = upload(&db, &kim, "copy.pdf", &file, None).await.unwrap();
    assert_eq!(theirs["status"], "received");
    assert!(theirs.get("received_on").is_none());
    assert_eq!(portal_documents(&db).await.len(), 1);

    let mine = uploads(&db, &pat).await["uploads"].clone();
    assert_eq!(mine.as_array().unwrap().len(), 2);
    assert_eq!(mine[0]["status"], "duplicate");
    assert_eq!(mine[1]["status"], "received");
    let outcomes: Vec<Value> = events_of(&db, "portal.uploaded")
        .await
        .iter()
        .map(|e| e["payload"]["outcome"].clone())
        .collect();
    assert_eq!(outcomes.len(), 3);
    assert_eq!(outcomes.iter().filter(|o| *o == "duplicate").count(), 2);
    db.drop().await;
}

#[tokio::test]
async fn types_sizes_and_a_daily_limit_per_vendor() {
    let Some((db, _)) = db().await else { return };
    accept_uploads(
        &db,
        json!({ "accept_uploads": true, "max_file_mb": 1, "files_per_day": 2 }),
    )
    .await;
    let (_, pat) = contact_of(&db, "Quarry Supply", "pat@quarry.example").await;
    let (_, kim) = contact_of(&db, "King Environmental", "kim@kingenv.example").await;

    // Only a PDF or an image, read from the bytes, whatever the name says.
    for bad in [&b"PK\x03\x04 a docx"[..], b"<html>%PDF-", b""] {
        assert!(matches!(
            upload(&db, &pat, "invoice.pdf", bad, None).await,
            Err(CommandError::Invalid(_))
        ));
    }
    let png = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 1, 2, 3];
    assert_eq!(
        upload(&db, &pat, "photo.png", &png, None).await.unwrap()["status"],
        "received"
    );
    // The company's size limit.
    let mut big = pdf("big");
    big.resize(1024 * 1024 + 1, b' ');
    assert!(matches!(
        upload(&db, &pat, "big.pdf", &big, None).await,
        Err(CommandError::Invalid(_))
    ));
    assert!(matches!(
        upload(&db, &pat, "po.pdf", &pdf("po"), Some(&"9".repeat(65))).await,
        Err(CommandError::Invalid(_))
    ));
    assert!(matches!(
        commit(
            &db.state,
            &pat,
            "portal.upload",
            json!({ "filename": "x.pdf", "content_base64": "not base64!" }),
        )
        .await,
        Err(CommandError::Invalid(_))
    ));

    // Two a day for this vendor, refused files not counted.
    upload(&db, &pat, "two.pdf", &pdf("two"), None)
        .await
        .unwrap();
    assert_eq!(uploads(&db, &pat).await["remaining_today"], 0);
    let third = upload(&db, &pat, "three.pdf", &pdf("three"), None).await;
    assert!(
        matches!(third, Err(CommandError::RateLimited(_))),
        "{third:?}"
    );
    assert_eq!(third.unwrap_err().status(), StatusCode::TOO_MANY_REQUESTS);
    // Another vendor has its own count.
    upload(&db, &kim, "k.pdf", &pdf("k"), None).await.unwrap();
    // A day later there is room again.
    db.advance(1);
    upload(&db, &pat, "three.pdf", &pdf("three"), None)
        .await
        .unwrap();
    db.drop().await;
}

fn eicar(bytes: &[u8]) -> Verdict {
    if bytes.windows(5).any(|w| w == b"EICAR") {
        Verdict::Infected("Eicar-Test-Signature".into())
    } else {
        Verdict::Clean
    }
}

#[tokio::test]
async fn a_file_the_scan_refuses_never_reaches_the_inbox() {
    let Some((mut db, _)) = db().await else {
        return;
    };
    db.state = db.state.clone().with_scanner(Scanner::Rule(eicar));
    accept_uploads(&db, json!({ "accept_uploads": true })).await;
    let (_, pat) = contact_of(&db, "Quarry Supply", "pat@quarry.example").await;

    let up = upload(&db, &pat, "bad.pdf", &pdf("EICAR"), None)
        .await
        .unwrap();
    assert_eq!(up["status"], "not_accepted");
    assert_eq!(up["label"], "Not accepted");
    // What the scanner found is the company's record, not the vendor's.
    assert!(!up.to_string().contains("Eicar"));
    assert!(portal_documents(&db).await.is_empty());
    assert!(events_of(&db, "document.received").await.is_empty());
    let ev = events_of(&db, "portal.uploaded").await;
    assert_eq!(ev[0]["payload"]["outcome"], "rejected");
    assert_eq!(ev[0]["payload"]["scan"], "Eicar-Test-Signature");
    let mine = uploads(&db, &pat).await;
    assert_eq!(mine["uploads"][0]["status"], "not_accepted");
    assert!(!mine.to_string().contains("Eicar"));

    // A clean file goes through.
    let ok = upload(&db, &pat, "ok.pdf", &pdf("clean"), None)
        .await
        .unwrap();
    assert_eq!(ok["status"], "received");
    assert_eq!(portal_documents(&db).await.len(), 1);
    db.drop().await;
}

#[tokio::test]
async fn uploads_stay_within_one_vendor_of_one_company() {
    let Some((db, _)) = db().await else { return };
    accept_uploads(&db, json!({ "accept_uploads": true })).await;
    let (v, pat) = contact_of(&db, "Quarry Supply", "pat@quarry.example").await;
    let (king, kim) = contact_of(&db, "King Environmental", "kim@kingenv.example").await;
    upload(&db, &pat, "mine.pdf", &pdf("mine"), None)
        .await
        .unwrap();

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
    commit(
        &db.state,
        &them,
        "vendor_portal.configure_uploads",
        json!({ "accept_uploads": true }),
    )
    .await
    .unwrap();
    let (theirs, their_pat) = contact_at(
        &db.state,
        other,
        &them,
        "Quarry Supply",
        "pat@quarry.example",
    )
    .await;
    // The other company's portal shows none of ours.
    assert_eq!(uploads(&db, &their_pat).await["uploads"], json!([]));
    upload(&db, &their_pat, "theirs.pdf", &pdf("theirs"), None)
        .await
        .unwrap();
    assert_eq!(
        uploads(&db, &pat).await["uploads"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(uploads(&db, &kim).await["uploads"], json!([]));
    // Our inbox has only our file.
    assert_eq!(portal_documents(&db).await.len(), 1);

    // A contact's ids moved to another vendor or company reach nothing.
    let pat_contact = pat.portal.unwrap().contact_id;
    let kim_contact = kim.portal.unwrap().contact_id;
    for forged in [
        Actor::vendor_contact(DEFAULT_ORG, king.parse().unwrap(), pat_contact),
        Actor::vendor_contact(DEFAULT_ORG, v.parse().unwrap(), kim_contact),
        Actor::vendor_contact(other, v.parse().unwrap(), pat_contact),
        Actor::vendor_contact(other, theirs.parse().unwrap(), pat_contact),
    ] {
        for (name, input) in [
            ("portal.uploads", json!({})),
            (
                "portal.upload",
                json!({ "filename": "x.pdf", "content_base64": b64(&pdf("forged")) }),
            ),
        ] {
            assert!(
                matches!(
                    commit(&db.state, &forged, name, input).await,
                    Err(CommandError::Forbidden(_))
                ),
                "{forged:?} {name}"
            );
        }
    }
    // People and agents at the company never upload as a vendor.
    for who in [person("robert"), agent("bot")] {
        assert!(matches!(
            commit(
                &db.state,
                &who,
                "portal.upload",
                json!({ "filename": "x.pdf", "content_base64": b64(&pdf("company")) }),
            )
            .await,
            Err(CommandError::Forbidden(_))
        ));
    }
    // Removing the contact stops their uploads at once.
    commit(
        &db.state,
        &person("robert"),
        "vendor.contact_remove",
        json!({ "contact_id": pat_contact }),
    )
    .await
    .unwrap();
    assert!(matches!(
        upload(&db, &pat, "late.pdf", &pdf("late"), None).await,
        Err(CommandError::Forbidden(_))
    ));
    db.drop().await;
}

/// Through the router, as the portal page sends it: the portal cookie, a
/// body larger than the default limit, and nothing for a signed-out caller.
#[tokio::test]
async fn the_portal_page_uploads_with_its_session() {
    let Some((db, sent)) = db().await else { return };
    accept_uploads(&db, json!({ "accept_uploads": true })).await;
    let (_, pat) = contact_of(&db, "Quarry Supply", "pat@quarry.example").await;
    let contact = pat.portal.unwrap().contact_id;
    commit(
        &db.state,
        &person("robert"),
        "vendor.portal_invite",
        json!({ "contact_id": contact }),
    )
    .await
    .unwrap();
    let mut token = None;
    for _ in 0..100 {
        if let Some(mail) = sent.lock().unwrap().last() {
            let at = mail.text.find("#token=").unwrap() + "#token=".len();
            token = Some(mail.text[at..at + 64].to_owned());
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    let opened = payvy_server::router(db.state.clone())
        .oneshot(
            Request::post("/portal/auth/session")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(json!({ "token": token.unwrap() }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(opened.status(), StatusCode::OK);
    let cookie = opened.headers()[header::SET_COOKIE]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();

    // A 3 MB file is over axum's default 2 MB body.
    let mut file = pdf("large");
    file.resize(3 * 1024 * 1024, b' ');
    let body =
        json!({ "input": { "filename": "large.pdf", "content_base64": b64(&file) } }).to_string();
    let send = |cookie: Option<&str>| {
        let mut req = Request::post("/portal/api/commands/portal.upload")
            .header(header::CONTENT_TYPE, "application/json")
            .header(CLIENT_HEADER, "portal");
        if let Some(cookie) = cookie {
            req = req.header(header::COOKIE, cookie);
        }
        req.body(Body::from(body.clone())).unwrap()
    };
    let res = payvy_server::router(db.state.clone())
        .oneshot(send(None))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
    let res = payvy_server::router(db.state.clone())
        .oneshot(send(Some(&cookie)))
        .await
        .unwrap();
    let status = res.status();
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    let out: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(status, StatusCode::OK, "{out}");
    assert_eq!(out["result"]["upload"]["status"], "received");
    assert_eq!(portal_documents(&db).await.len(), 1);
    db.drop().await;
}
