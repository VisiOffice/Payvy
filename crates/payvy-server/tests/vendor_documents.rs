mod common;

use base64::Engine;
use chrono::{DateTime, Utc};
use common::{TestDb, agent, commit, person, vendor};
use payvy_server::commands::CommandError;
use payvy_server::secrets::Sealer;
use payvy_server::{Actor, Bank};
use serde_json::{Value, json};
use uuid::Uuid;

fn test_sealer_state(db: &TestDb) -> payvy_server::AppState {
    let sealer = Sealer::from_hex(&"ab".repeat(32)).unwrap();
    db.state.clone().with_bank(Bank::new(sealer))
}

fn minimal_pdf(tag: &str) -> Vec<u8> {
    format!("%PDF-1.4\n% {tag}\n1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj\n2 0 obj << /Type /Pages /Kids [3 0 R] /Count 1 >> endobj\n3 0 obj << /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] >> endobj\nxref\n0 4\n0000000000 65535 f \ntrailer << /Size 4 /Root 1 0 R >>\nstartxref\n0\n%%EOF\n")
        .into_bytes()
}

async fn upload_vendor_doc(
    state: &payvy_server::AppState,
    who: &Actor,
    filename: &str,
    tag: &str,
) -> Value {
    let b64 = base64::engine::general_purpose::STANDARD.encode(minimal_pdf(tag));
    commit(
        state,
        who,
        "document.upload",
        json!({
            "filename": filename,
            "content_base64": b64,
            "vendor_document": true,
        }),
    )
    .await
    .unwrap()["result"]
        .clone()
}

#[tokio::test]
async fn lifecycle_superseding_and_history_on_vendor_documents() {
    let Some(db) = TestDb::with_storage().await else {
        return;
    };
    let state = test_sealer_state(&db);
    let ap_agent = agent("ap-bot");
    let clerk = person("alice");
    let v = vendor(&state, &clerk, "Acme Roofing").await;

    // Agent uploads & files COI #1 (two separate steps: upload + file_document).
    let up1 = upload_vendor_doc(&state, &ap_agent, "coi-2027.pdf", "coi-1").await;
    assert_eq!(up1["status"], "vendor_document");
    let filed1 = commit(
        &state,
        &ap_agent,
        "vendor.file_document",
        json!({
            "vendor_id": v,
            "document_id": up1["id"],
            "kind": "coi",
            "expires_on": "2027-02-01",
            "note": "Initial policy",
        }),
    )
    .await
    .unwrap();
    assert_eq!(
        filed1["events"],
        json!(["vendor.document_filed", "document.filed_on_vendor"])
    );
    let vd1 = filed1["result"]["document"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(filed1["result"]["document"]["status"], "submitted");
    assert_eq!(filed1["result"]["document"]["expires_on"], "2027-02-01");

    // Person accepts COI #1.
    let acc1 = commit(
        &state,
        &clerk,
        "vendor.accept_document",
        json!({ "vendor_document_id": vd1 }),
    )
    .await
    .unwrap();
    assert_eq!(acc1["events"], json!(["vendor.document_accepted"]));
    assert_eq!(acc1["result"]["document"]["status"], "accepted");
    assert_eq!(acc1["result"]["document"]["accepted_by"], "alice");
    assert!(acc1["result"]["superseded_document_id"].is_null());

    // Upload & file COI #2 with updated expiry date, then accept it.
    let up2 = upload_vendor_doc(&state, &clerk, "coi-2028.pdf", "coi-2").await;
    let vd2 = commit(
        &state,
        &clerk,
        "vendor.file_document",
        json!({
            "vendor_id": v,
            "document_id": up2["id"],
            "kind": "coi",
        }),
    )
    .await
    .unwrap()["result"]["document"]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    let acc2 = commit(
        &state,
        &clerk,
        "vendor.accept_document",
        json!({
            "vendor_document_id": vd2,
            "expires_on": "2028-02-01",
        }),
    )
    .await
    .unwrap();
    assert_eq!(
        acc2["events"],
        json!(["vendor.document_superseded", "vendor.document_accepted"])
    );
    assert_eq!(acc2["result"]["superseded_document_id"], vd1);
    assert_eq!(acc2["result"]["document"]["expires_on"], "2028-02-01");

    // Both appear in list_documents: COI #2 accepted, COI #1 superseded (history kept).
    let listed = commit(
        &state,
        &ap_agent,
        "vendor.list_documents",
        json!({ "vendor_id": v }),
    )
    .await
    .unwrap()["result"]
        .clone();
    let docs = listed["documents"].as_array().unwrap();
    assert_eq!(docs.len(), 2);
    assert_eq!(docs[0]["id"], vd2);
    assert_eq!(docs[0]["status"], "accepted");
    assert_eq!(docs[1]["id"], vd1);
    assert_eq!(docs[1]["status"], "superseded");
    assert_eq!(docs[1]["superseded_by"], vd2);

    // Superseded COI #1 is no longer reported as expiring.
    let exp = commit(
        &state,
        &ap_agent,
        "vendor.expiring_documents",
        json!({ "within_days": 30 }),
    )
    .await
    .unwrap()["result"]
        .clone();
    assert!(exp["expired"].as_array().unwrap().is_empty());
    assert!(exp["expiring_soon"].as_array().unwrap().is_empty());

    // Remove COI #1; excluded by default, visible with include_removed.
    let rem = commit(
        &state,
        &clerk,
        "vendor.remove_document",
        json!({ "vendor_document_id": vd1, "reason": "Duplicate upload" }),
    )
    .await
    .unwrap();
    assert_eq!(rem["events"], json!(["vendor.document_removed"]));

    let after_rem = commit(
        &state,
        &clerk,
        "vendor.list_documents",
        json!({ "vendor_id": v }),
    )
    .await
    .unwrap()["result"]["documents"]
        .as_array()
        .unwrap()
        .len();
    assert_eq!(after_rem, 1);

    let with_removed = commit(
        &state,
        &clerk,
        "vendor.list_documents",
        json!({ "vendor_id": v, "include_removed": true }),
    )
    .await
    .unwrap()["result"]["documents"]
        .as_array()
        .unwrap()
        .len();
    assert_eq!(with_removed, 2);

    db.drop().await;
}

#[tokio::test]
async fn agent_cannot_accept_reject_remove_request_or_set_tin() {
    let Some(db) = TestDb::with_storage().await else {
        return;
    };
    let state = test_sealer_state(&db);
    let bot = agent("ap-bot");
    let alice = person("alice");
    let v = vendor(&state, &alice, "Beta Plumbing").await;

    // Agent CAN upload, file, list, and read expiring documents.
    let up = upload_vendor_doc(&state, &bot, "w9.pdf", "agent-w9").await;
    let vd = commit(
        &state,
        &bot,
        "vendor.file_document",
        json!({ "vendor_id": v, "document_id": up["id"], "kind": "w9" }),
    )
    .await
    .unwrap()["result"]["document"]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    commit(
        &state,
        &bot,
        "vendor.list_documents",
        json!({ "vendor_id": v }),
    )
    .await
    .unwrap();
    commit(&state, &bot, "vendor.expiring_documents", json!({}))
        .await
        .unwrap();

    // Agent CANNOT accept, reject, remove, request, cancel, or set a TIN.
    assert!(matches!(
        commit(
            &state,
            &bot,
            "vendor.accept_document",
            json!({ "vendor_document_id": vd }),
        )
        .await,
        Err(CommandError::PersonOnly("vendor.accept_document"))
    ));
    assert!(matches!(
        commit(
            &state,
            &bot,
            "vendor.reject_document",
            json!({ "vendor_document_id": vd, "reason": "Unsigned" }),
        )
        .await,
        Err(CommandError::PersonOnly("vendor.reject_document"))
    ));
    assert!(matches!(
        commit(
            &state,
            &bot,
            "vendor.remove_document",
            json!({ "vendor_document_id": vd }),
        )
        .await,
        Err(CommandError::PersonOnly("vendor.remove_document"))
    ));
    assert!(matches!(
        commit(
            &state,
            &bot,
            "vendor.request_document",
            json!({ "vendor_id": v, "kind": "coi" }),
        )
        .await,
        Err(CommandError::PersonOnly("vendor.request_document"))
    ));
    let req_id = commit(
        &state,
        &alice,
        "vendor.request_document",
        json!({ "vendor_id": v, "kind": "coi" }),
    )
    .await
    .unwrap()["result"]["request"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(matches!(
        commit(
            &state,
            &bot,
            "vendor.cancel_document_request",
            json!({ "request_id": req_id }),
        )
        .await,
        Err(CommandError::PersonOnly("vendor.cancel_document_request"))
    ));
    assert!(matches!(
        commit(
            &state,
            &bot,
            "vendor.set_tax_id",
            json!({ "vendor_id": v, "tin_type": "ein", "tin": "12-3456789" }),
        )
        .await,
        Err(CommandError::PersonOnly("vendor.set_tax_id"))
    ));

    db.drop().await;
}

#[tokio::test]
async fn tin_is_sealed_and_never_appears_in_results_events_or_errors() {
    let Some(db) = TestDb::with_storage().await else {
        return;
    };
    let state = test_sealer_state(&db);
    let alice = person("alice");
    let v = vendor(&state, &alice, "Gamma Consulting").await;

    let up = upload_vendor_doc(&state, &alice, "w9.pdf", "tin-w9").await;
    let vd = commit(
        &state,
        &alice,
        "vendor.file_document",
        json!({ "vendor_id": v, "document_id": up["id"], "kind": "w9" }),
    )
    .await
    .unwrap()["result"]["document"]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    // Accept W-9 with EIN.
    let ein_raw = "84-2917365";
    let ein_digits = "842917365";
    let acc = commit(
        &state,
        &alice,
        "vendor.accept_document",
        json!({
            "vendor_document_id": vd,
            "tin_type": "ein",
            "tin": ein_raw,
        }),
    )
    .await
    .unwrap();
    assert_eq!(acc["result"]["tax_id"]["type"], "ein");
    assert_eq!(acc["result"]["tax_id"]["last4"], "7365");
    assert_eq!(acc["result"]["tax_id"]["source_document_id"], vd);
    assert_eq!(
        acc["events"],
        json!(["vendor.document_accepted", "vendor.tax_id_set"])
    );

    let acc_ser = serde_json::to_string(&acc).unwrap();
    assert!(!acc_ser.contains(ein_raw));
    assert!(!acc_ser.contains(ein_digits));

    // Check vendor.get and vendor.list_documents: show type + last4 only.
    for (cmd, input) in [
        ("vendor.get", json!({ "vendor_id": v })),
        ("vendor.list_documents", json!({ "vendor_id": v })),
    ] {
        let out = commit(&state, &alice, cmd, input).await.unwrap();
        assert_eq!(out["result"]["tax_id"]["type"], "ein");
        assert_eq!(out["result"]["tax_id"]["last4"], "7365");
        let s = serde_json::to_string(&out).unwrap();
        assert!(!s.contains(ein_raw), "{cmd} leaked dashed TIN");
        assert!(!s.contains(ein_digits), "{cmd} leaked digit TIN");
    }

    // Setting the exact same TIN again is a no-op Conflict and never leaks the TIN.
    let dup_err = commit(
        &state,
        &alice,
        "vendor.set_tax_id",
        json!({ "vendor_id": v, "tin_type": "ein", "tin": ein_digits }),
    )
    .await
    .unwrap_err();
    assert!(matches!(dup_err, CommandError::Conflict(_)));
    assert!(!dup_err.to_string().contains(ein_digits));
    assert!(!dup_err.to_string().contains(ein_raw));

    // Invalid formats (bad characters, wrong length, numeric JSON) never leak input in errors.
    for (bad_json, secret_needle) in [
        (
            json!({ "vendor_id": v, "tin_type": "ein", "tin": "99-887766x" }),
            "99-887766x",
        ),
        (
            json!({ "vendor_id": v, "tin_type": "ssn", "tin": "99-8877665" }),
            "99-8877665",
        ),
        (
            json!({ "vendor_id": v, "tin_type": "ssn", "tin": 776655443 }),
            "776655443",
        ),
    ] {
        let err = commit(&state, &alice, "vendor.set_tax_id", bad_json)
            .await
            .unwrap_err();
        assert!(matches!(err, CommandError::Invalid(_)));
        assert!(
            !err.to_string().contains(secret_needle),
            "error leaked {secret_needle}: {err}"
        );
    }

    // Changing TIN to an SSN works and emits vendor.tax_id_set without the value.
    let ssn_raw = "612-34-8901";
    let ssn_digits = "612348901";
    let updated = commit(
        &state,
        &alice,
        "vendor.set_tax_id",
        json!({ "vendor_id": v, "tin_type": "ssn", "tin": ssn_raw }),
    )
    .await
    .unwrap();
    assert_eq!(updated["result"]["tax_id"]["type"], "ssn");
    assert_eq!(updated["result"]["tax_id"]["last4"], "8901");
    assert_eq!(updated["events"], json!(["vendor.tax_id_set"]));
    let upd_ser = serde_json::to_string(&updated).unwrap();
    assert!(!upd_ser.contains(ssn_raw));
    assert!(!upd_ser.contains(ssn_digits));

    // Inspect EVERY stored event in the database: none contain either TIN!
    let events = commit(&state, &alice, "event.list", json!({ "limit": 200 }))
        .await
        .unwrap();
    let events_ser = serde_json::to_string(&events).unwrap();
    for secret in [ein_raw, ein_digits, ssn_raw, ssn_digits] {
        assert!(!events_ser.contains(secret), "event.list leaked {secret}");
    }
    // The tax ID events carry the type only: not even the last four digits.
    let tin_events: Vec<&Value> = events["result"]["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["kind"] == "vendor.tax_id_set")
        .collect();
    assert_eq!(tin_events.len(), 2);
    for e in tin_events {
        let payload = e["payload"].as_object().unwrap();
        assert!(!payload.contains_key("last4"), "event carried last4: {e}");
    }

    // Verify ciphertext in vendor_tax_ids does not contain plaintext digits,
    // and decrypts properly only with the org+vendor AAD.
    let mut tx = state.store.begin(payvy_store::DEFAULT_ORG).await.unwrap();
    let row = payvy_store::vendor_documents::get_tax_id(&mut tx, Uuid::parse_str(&v).unwrap())
        .await
        .unwrap()
        .unwrap();
    tx.rollback().await.unwrap();
    assert!(!String::from_utf8_lossy(&row.tin_sealed).contains(ssn_digits));
    let opened = state
        .bank
        .as_ref()
        .unwrap()
        .sealer
        .open(
            payvy_store::DEFAULT_ORG,
            &format!("vendor_tin:{v}"),
            &row.tin_sealed,
        )
        .unwrap();
    assert_eq!(opened, ssn_digits);

    db.drop().await;
}

#[tokio::test]
async fn filed_vendor_document_never_becomes_inbox_document_or_bill() {
    let Some(db) = TestDb::with_storage().await else {
        return;
    };
    let state = test_sealer_state(&db);
    let alice = person("alice");
    let v = vendor(&state, &alice, "Delta Electrical").await;

    // Upload with vendor_document: true -> immediately status = "vendor_document".
    let up = upload_vendor_doc(&state, &alice, "w9.pdf", "never-inbox").await;
    let doc_id = up["id"].as_str().unwrap().to_owned();
    assert_eq!(up["status"], "vendor_document");

    // Not in inbox list, not in background invoice reader queue.
    let inbox = commit(
        &state,
        &alice,
        "document.list",
        json!({ "status": "inbox" }),
    )
    .await
    .unwrap()["result"]["documents"]
        .as_array()
        .unwrap()
        .len();
    assert_eq!(inbox, 0);

    let assert_not_in_reader_queue = || async {
        let now = *db.clock.lock().unwrap();
        let mut tx = state.store.begin(payvy_store::DEFAULT_ORG).await.unwrap();
        let q = payvy_store::documents_to_extract(
            &mut tx,
            now,
            chrono::Duration::minutes(15),
            3,
            50,
            None,
        )
        .await
        .unwrap();
        tx.rollback().await.unwrap();
        assert!(q.is_empty(), "vendor document entered reader queue: {q:?}");
    };
    assert_not_in_reader_queue().await;

    // Cannot create a bill, extract, attach as bill supporting doc, arrange, or trash.
    assert!(matches!(
        commit(
            &state,
            &alice,
            "bill.create",
            json!({
                "vendor_id": v,
                "invoice_number": "INV-1",
                "invoice_date": "2027-01-15",
                "amount_cents": 1000,
                "document_id": doc_id,
            }),
        )
        .await,
        Err(CommandError::Conflict(_))
    ));
    assert!(matches!(
        commit(
            &state,
            &alice,
            "document.extract",
            json!({ "document_id": doc_id }),
        )
        .await,
        Err(CommandError::Conflict(_) | CommandError::NotConfigured(_))
    ));
    assert!(matches!(
        commit(
            &state,
            &alice,
            "document.trash",
            json!({ "document_id": doc_id, "reason": "test" }),
        )
        .await,
        Err(CommandError::Conflict(_))
    ));

    // File on vendor, accept, then remove — still NEVER enters inbox or becomes a bill.
    let vd = commit(
        &state,
        &alice,
        "vendor.file_document",
        json!({ "vendor_id": v, "document_id": doc_id, "kind": "w9" }),
    )
    .await
    .unwrap()["result"]["document"]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    assert_not_in_reader_queue().await;

    commit(
        &state,
        &alice,
        "vendor.accept_document",
        json!({ "vendor_document_id": vd }),
    )
    .await
    .unwrap();
    commit(
        &state,
        &alice,
        "vendor.remove_document",
        json!({ "vendor_document_id": vd }),
    )
    .await
    .unwrap();

    assert_not_in_reader_queue().await;
    let inbox_after = commit(
        &state,
        &alice,
        "document.list",
        json!({ "status": "inbox" }),
    )
    .await
    .unwrap()["result"]["documents"]
        .as_array()
        .unwrap()
        .len();
    assert_eq!(inbox_after, 0);
    assert!(matches!(
        commit(
            &state,
            &alice,
            "bill.create",
            json!({
                "vendor_id": v,
                "invoice_number": "INV-2",
                "invoice_date": "2027-01-15",
                "amount_cents": 1000,
                "document_id": doc_id,
            }),
        )
        .await,
        Err(CommandError::Conflict(_))
    ));

    // Filing an accidentally-inbox-uploaded W-9 moves it out of inbox permanently.
    let b64 = base64::engine::general_purpose::STANDARD.encode(minimal_pdf("emailed-w9"));
    let inbox_doc = commit(
        &state,
        &alice,
        "document.upload",
        json!({ "filename": "emailed-w9.pdf", "content_base64": b64 }),
    )
    .await
    .unwrap()["result"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    commit(
        &state,
        &alice,
        "vendor.file_document",
        json!({ "vendor_id": v, "document_id": inbox_doc, "kind": "w9" }),
    )
    .await
    .unwrap();
    assert_not_in_reader_queue().await;
    assert!(matches!(
        commit(
            &state,
            &alice,
            "bill.create",
            json!({
                "vendor_id": v,
                "invoice_number": "INV-3",
                "invoice_date": "2027-01-15",
                "amount_cents": 1000,
                "document_id": inbox_doc,
            }),
        )
        .await,
        Err(CommandError::Conflict(_))
    ));

    db.drop().await;
}

#[tokio::test]
async fn expiry_is_computed_in_company_time_zone() {
    let Some(db) = TestDb::with_storage().await else {
        return;
    };
    // 2027-06-15 03:00:00Z is 2027-06-15 in UTC, but 2027-06-14 20:00 in America/Los_Angeles!
    *db.clock.lock().unwrap() = "2027-06-15T03:00:00Z".parse::<DateTime<Utc>>().unwrap();
    let state = test_sealer_state(&db);
    let alice = person("alice");
    let v = vendor(&state, &alice, "Pacific Builders").await;

    let up = upload_vendor_doc(&state, &alice, "coi.pdf", "tz-coi").await;
    let vd = commit(
        &state,
        &alice,
        "vendor.file_document",
        json!({
            "vendor_id": v,
            "document_id": up["id"],
            "kind": "coi",
            "expires_on": "2027-06-14",
        }),
    )
    .await
    .unwrap()["result"]["document"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    commit(
        &state,
        &alice,
        "vendor.accept_document",
        json!({ "vendor_document_id": vd }),
    )
    .await
    .unwrap();

    // Default company time zone is UTC -> today is 2027-06-15 -> 2027-06-14 is EXPIRED.
    let utc_exp = commit(
        &state,
        &alice,
        "vendor.expiring_documents",
        json!({ "within_days": 7 }),
    )
    .await
    .unwrap()["result"]
        .clone();
    assert_eq!(utc_exp["today"], "2027-06-15");
    assert_eq!(utc_exp["expired"].as_array().unwrap().len(), 1);
    assert_eq!(utc_exp["expired"][0]["expiry_state"], "expired");
    assert_eq!(utc_exp["expired"][0]["days_until_expiry"], -1);
    assert!(utc_exp["expiring_soon"].as_array().unwrap().is_empty());

    // Switch company time zone to America/Los_Angeles -> today is 2027-06-14 -> EXPIRING TODAY (not expired!).
    commit(
        &state,
        &alice,
        "org.set_time_zone",
        json!({ "time_zone": "America/Los_Angeles" }),
    )
    .await
    .unwrap();

    let la_exp = commit(
        &state,
        &alice,
        "vendor.expiring_documents",
        json!({ "within_days": 7 }),
    )
    .await
    .unwrap()["result"]
        .clone();
    assert_eq!(la_exp["today"], "2027-06-14");
    assert!(la_exp["expired"].as_array().unwrap().is_empty());
    assert_eq!(la_exp["expiring_soon"].as_array().unwrap().len(), 1);
    assert_eq!(la_exp["expiring_soon"][0]["expiry_state"], "expiring_soon");
    assert_eq!(la_exp["expiring_soon"][0]["days_until_expiry"], 0);

    // Check within_days filtering with a second document expiring in 10 days (2027-06-24).
    let up2 = upload_vendor_doc(&state, &alice, "contract.pdf", "tz-contract").await;
    let vd2 = commit(
        &state,
        &alice,
        "vendor.file_document",
        json!({
            "vendor_id": v,
            "document_id": up2["id"],
            "kind": "contract",
            "expires_on": "2027-06-24",
        }),
    )
    .await
    .unwrap()["result"]["document"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    commit(
        &state,
        &alice,
        "vendor.accept_document",
        json!({ "vendor_document_id": vd2 }),
    )
    .await
    .unwrap();

    let nine = commit(
        &state,
        &alice,
        "vendor.expiring_documents",
        json!({ "within_days": 9 }),
    )
    .await
    .unwrap()["result"]["expiring_soon"]
        .as_array()
        .unwrap()
        .len();
    assert_eq!(nine, 1);

    let ten = commit(
        &state,
        &alice,
        "vendor.expiring_documents",
        json!({ "within_days": 10 }),
    )
    .await
    .unwrap()["result"]["expiring_soon"]
        .as_array()
        .unwrap()
        .len();
    assert_eq!(ten, 2);

    db.drop().await;
}

#[tokio::test]
async fn document_requests_fulfilment_cancellation_and_no_op_errors() {
    let Some(db) = TestDb::with_storage().await else {
        return;
    };
    let state = test_sealer_state(&db);
    let alice = person("alice");
    let v = vendor(&state, &alice, "Northstar Freight").await;

    // Request a W-9 and a COI.
    let w9_req = commit(
        &state,
        &alice,
        "vendor.request_document",
        json!({
            "vendor_id": v,
            "kind": "w9",
            "due_on": "2027-01-19",
            "note": "Needed for 1099",
        }),
    )
    .await
    .unwrap();
    assert_eq!(w9_req["events"], json!(["vendor.document_requested"]));
    let w9_req_id = w9_req["result"]["request"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(w9_req["result"]["request"]["status"], "open");
    assert_eq!(w9_req["result"]["request"]["overdue"], true); // clock is 2027-01-20

    // Duplicate open request of same kind is a Conflict (no-op error).
    assert!(matches!(
        commit(
            &state,
            &alice,
            "vendor.request_document",
            json!({ "vendor_id": v, "kind": "w9" }),
        )
        .await,
        Err(CommandError::Conflict(_))
    ));

    let coi_req_id = commit(
        &state,
        &alice,
        "vendor.request_document",
        json!({ "vendor_id": v, "kind": "coi", "due_on": "2027-02-01" }),
    )
    .await
    .unwrap()["result"]["request"]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    // Filing (submitted only) does NOT fulfil the request.
    let up_w8 = upload_vendor_doc(&state, &alice, "w8-ben.pdf", "req-w8").await;
    let vd_w8 = commit(
        &state,
        &alice,
        "vendor.file_document",
        json!({ "vendor_id": v, "document_id": up_w8["id"], "kind": "w8" }),
    )
    .await
    .unwrap()["result"]["document"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let list_before = commit(
        &state,
        &alice,
        "vendor.list_documents",
        json!({ "vendor_id": v }),
    )
    .await
    .unwrap()["result"]["document_requests"]
        .clone();
    assert!(
        list_before
            .as_array()
            .unwrap()
            .iter()
            .all(|r| r["status"] == "open")
    );

    // Accepting a W-8 fulfils the open W-9 request (tax form equivalence) and leaves COI open.
    let acc = commit(
        &state,
        &alice,
        "vendor.accept_document",
        json!({ "vendor_document_id": vd_w8 }),
    )
    .await
    .unwrap();
    assert_eq!(
        acc["events"],
        json!([
            "vendor.document_accepted",
            "vendor.document_request_fulfilled"
        ])
    );
    assert_eq!(acc["result"]["fulfilled_requests"], json!([w9_req_id]));

    // Cancelling an already-fulfilled request is a Conflict.
    assert!(matches!(
        commit(
            &state,
            &alice,
            "vendor.cancel_document_request",
            json!({ "request_id": w9_req_id }),
        )
        .await,
        Err(CommandError::Conflict(_))
    ));

    // Cancel COI request; cancelling again is a Conflict.
    let cancelled = commit(
        &state,
        &alice,
        "vendor.cancel_document_request",
        json!({ "request_id": coi_req_id }),
    )
    .await
    .unwrap();
    assert_eq!(
        cancelled["events"],
        json!(["vendor.document_request_cancelled"])
    );
    assert_eq!(cancelled["result"]["request"]["status"], "cancelled");
    assert!(matches!(
        commit(
            &state,
            &alice,
            "vendor.cancel_document_request",
            json!({ "request_id": coi_req_id }),
        )
        .await,
        Err(CommandError::Conflict(_))
    ));

    db.drop().await;
}

#[tokio::test]
async fn reject_requires_reason_and_no_op_writes_error() {
    let Some(db) = TestDb::with_storage().await else {
        return;
    };
    let state = test_sealer_state(&db);
    let alice = person("alice");
    let v = vendor(&state, &alice, "Summit Landscaping").await;

    let up = upload_vendor_doc(&state, &alice, "coi.pdf", "rej-coi").await;
    let doc_id = up["id"].as_str().unwrap().to_owned();
    let vd = commit(
        &state,
        &alice,
        "vendor.file_document",
        json!({ "vendor_id": v, "document_id": doc_id, "kind": "coi" }),
    )
    .await
    .unwrap()["result"]["document"]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    // Filing the same document_id again is a Conflict.
    assert!(matches!(
        commit(
            &state,
            &alice,
            "vendor.file_document",
            json!({ "vendor_id": v, "document_id": doc_id, "kind": "coi" }),
        )
        .await,
        Err(CommandError::Conflict(_))
    ));

    // Reject with blank/whitespace reason fails with Invalid.
    for blank in ["", "   "] {
        assert!(matches!(
            commit(
                &state,
                &alice,
                "vendor.reject_document",
                json!({ "vendor_document_id": vd, "reason": blank }),
            )
            .await,
            Err(CommandError::Invalid(_))
        ));
    }

    // Reject with valid reason succeeds.
    let rej = commit(
        &state,
        &alice,
        "vendor.reject_document",
        json!({ "vendor_document_id": vd, "reason": "Missing signature on page 1" }),
    )
    .await
    .unwrap();
    assert_eq!(rej["events"], json!(["vendor.document_rejected"]));
    assert_eq!(rej["result"]["document"]["status"], "rejected");
    assert_eq!(
        rej["result"]["document"]["rejection_reason"],
        "Missing signature on page 1"
    );

    // Rejecting or accepting an already-rejected doc is a Conflict (no-op error).
    assert!(matches!(
        commit(
            &state,
            &alice,
            "vendor.reject_document",
            json!({ "vendor_document_id": vd, "reason": "Again" }),
        )
        .await,
        Err(CommandError::Conflict(_))
    ));
    assert!(matches!(
        commit(
            &state,
            &alice,
            "vendor.accept_document",
            json!({ "vendor_document_id": vd }),
        )
        .await,
        Err(CommandError::Conflict(_))
    ));

    // Removing twice is a Conflict (no-op error).
    commit(
        &state,
        &alice,
        "vendor.remove_document",
        json!({ "vendor_document_id": vd }),
    )
    .await
    .unwrap();
    assert!(matches!(
        commit(
            &state,
            &alice,
            "vendor.remove_document",
            json!({ "vendor_document_id": vd }),
        )
        .await,
        Err(CommandError::Conflict(_))
    ));

    db.drop().await;
}

#[tokio::test]
async fn rls_isolates_vendor_documents_requests_and_tax_ids_across_companies() {
    let Some(db) = TestDb::with_storage().await else {
        return;
    };
    let state = test_sealer_state(&db);
    let org_a_user = person("alice");
    let org_b_id = db.add_org().await;
    let org_b_user = Actor::administrator(org_b_id, "bob");

    let vendor_a = vendor(&state, &org_a_user, "Org A Vendor").await;
    let vendor_b = vendor(&state, &org_b_user, "Org B Vendor").await;

    let up_a = upload_vendor_doc(&state, &org_a_user, "a-w9.pdf", "rls-a-w9").await;
    let vd_a = commit(
        &state,
        &org_a_user,
        "vendor.file_document",
        json!({
            "vendor_id": vendor_a,
            "document_id": up_a["id"],
            "kind": "w9",
            "expires_on": "2027-01-25",
        }),
    )
    .await
    .unwrap()["result"]["document"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    commit(
        &state,
        &org_a_user,
        "vendor.accept_document",
        json!({
            "vendor_document_id": vd_a,
            "tin_type": "ein",
            "tin": "55-1234567",
        }),
    )
    .await
    .unwrap();
    let req_a = commit(
        &state,
        &org_a_user,
        "vendor.request_document",
        json!({ "vendor_id": vendor_a, "kind": "coi" }),
    )
    .await
    .unwrap()["result"]["request"]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    // Org B cannot see, act on, or cross-link Org A's records.
    assert!(matches!(
        commit(
            &state,
            &org_b_user,
            "vendor.list_documents",
            json!({ "vendor_id": vendor_a }),
        )
        .await,
        Err(CommandError::NotFound(_))
    ));
    assert!(matches!(
        commit(
            &state,
            &org_b_user,
            "vendor.file_document",
            json!({ "vendor_id": vendor_b, "document_id": up_a["id"], "kind": "w9" }),
        )
        .await,
        Err(CommandError::NotFound(_))
    ));
    assert!(matches!(
        commit(
            &state,
            &org_b_user,
            "vendor.remove_document",
            json!({ "vendor_document_id": vd_a }),
        )
        .await,
        Err(CommandError::NotFound(_))
    ));
    assert!(matches!(
        commit(
            &state,
            &org_b_user,
            "vendor.cancel_document_request",
            json!({ "request_id": req_a }),
        )
        .await,
        Err(CommandError::NotFound(_))
    ));
    assert!(matches!(
        commit(
            &state,
            &org_b_user,
            "vendor.set_tax_id",
            json!({ "vendor_id": vendor_a, "tin_type": "ein", "tin": "55-9999999" }),
        )
        .await,
        Err(CommandError::NotFound(_))
    ));

    // Org B's expiring_documents sees nothing from Org A.
    let exp_b = commit(
        &state,
        &org_b_user,
        "vendor.expiring_documents",
        json!({ "within_days": 365 }),
    )
    .await
    .unwrap()["result"]
        .clone();
    assert!(exp_b["expired"].as_array().unwrap().is_empty());
    assert!(exp_b["expiring_soon"].as_array().unwrap().is_empty());

    // Direct Postgres queries under Org B's RLS session see zero rows in all three tables.
    let mut tx = state.store.begin(org_b_id).await.unwrap();
    let (vd_count, req_count, tin_count): (i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM vendor_documents),
                (SELECT count(*) FROM vendor_document_requests),
                (SELECT count(*) FROM vendor_tax_ids)",
    )
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    tx.rollback().await.unwrap();
    assert_eq!((vd_count, req_count, tin_count), (0, 0, 0));

    // VendorOwner role sees neither the W-9 filed above nor the tax_id, and cannot mutate.
    commit(
        &state,
        &org_a_user,
        "person.add",
        json!({ "email": "owner@a.test", "name": "Owner", "actor": "owner", "roles": ["vendor_owner"] }),
    )
    .await
    .unwrap();
    commit(
        &state,
        &org_a_user,
        "vendor.update",
        json!({ "vendor_id": vendor_a, "owner_actor": "owner" }),
    )
    .await
    .unwrap();
    let owner = Actor::person(payvy_store::DEFAULT_ORG, "owner");
    let owner_list = commit(
        &state,
        &owner,
        "vendor.list_documents",
        json!({ "vendor_id": vendor_a }),
    )
    .await
    .unwrap()["result"]
        .clone();
    assert!(owner_list["documents"].as_array().unwrap().is_empty());
    assert!(owner_list["tax_id"].is_null());
    assert!(matches!(
        commit(
            &state,
            &owner,
            "vendor.set_tax_id",
            json!({ "vendor_id": vendor_a, "tin_type": "ein", "tin": "55-1234567" }),
        )
        .await,
        Err(CommandError::Forbidden(_))
    ));

    db.drop().await;
}

#[tokio::test]
async fn http_download_enforces_rls_and_removal_and_mcp_hides_person_only_commands() {
    use axum::body::Body;
    use axum::http::{Request, StatusCode, header};
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    let Some(db) = TestDb::with_storage().await else {
        return;
    };
    let state = test_sealer_state(&db);
    let alice = person("alice");
    let v = vendor(&state, &alice, "Harbor Logistics").await;

    let pdf_bytes = minimal_pdf("http-download");
    let b64 = base64::engine::general_purpose::STANDARD.encode(&pdf_bytes);
    let doc_id = commit(
        &state,
        &alice,
        "document.upload",
        json!({ "filename": "coi.pdf", "content_base64": b64, "vendor_document": true }),
    )
    .await
    .unwrap()["result"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let vd = commit(
        &state,
        &alice,
        "vendor.file_document",
        json!({ "vendor_id": v, "document_id": doc_id, "kind": "coi" }),
    )
    .await
    .unwrap()["result"]["document"]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    // Same org downloads bytes cleanly.
    let res = payvy_server::router(state.clone())
        .oneshot(
            Request::get(format!("/api/vendor-documents/{vd}/file"))
                .header(
                    header::AUTHORIZATION,
                    format!("Bearer {}", common::ADMIN_KEY),
                )
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body = res.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(&body[..], &pdf_bytes[..]);

    // Another org gets 404.
    let other_org = db.add_org().await;
    let mut tx = state.store.begin(other_org).await.unwrap();
    payvy_store::set_actor_roles(&mut tx, other_org, "eve", &[payvy_store::Role::Admin])
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let (other_key, hash) = payvy_server::new_api_key().unwrap();
    state
        .store
        .insert_api_key(other_org, "eve", payvy_store::ActorKind::Person, &hash)
        .await
        .unwrap();
    let res = payvy_server::router(state.clone())
        .oneshot(
            Request::get(format!("/api/vendor-documents/{vd}/file"))
                .header(header::AUTHORIZATION, format!("Bearer {other_key}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::NOT_FOUND);

    // After removal, download returns 404 even in the same org.
    commit(
        &state,
        &alice,
        "vendor.remove_document",
        json!({ "vendor_document_id": vd }),
    )
    .await
    .unwrap();
    let res = payvy_server::router(state.clone())
        .oneshot(
            Request::get(format!("/api/vendor-documents/{vd}/file"))
                .header(
                    header::AUTHORIZATION,
                    format!("Bearer {}", common::ADMIN_KEY),
                )
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::NOT_FOUND);

    // MCP tools/list for an agent includes prepare/read commands and hides person-only commands.
    let (agent_key, agent_hash) = payvy_server::new_api_key().unwrap();
    state
        .store
        .insert_api_key(
            payvy_store::DEFAULT_ORG,
            "ap-bot",
            payvy_store::ActorKind::Agent,
            &agent_hash,
        )
        .await
        .unwrap();
    let mcp_res = payvy_server::router(state.clone())
        .oneshot(
            Request::post("/mcp")
                .header(header::AUTHORIZATION, format!("Bearer {agent_key}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {} })
                        .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(mcp_res.status(), StatusCode::OK);
    let mcp_body: Value =
        serde_json::from_slice(&mcp_res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let tool_names: Vec<&str> = mcp_body["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    for allowed in [
        "vendor_file_document",
        "vendor_list_documents",
        "vendor_expiring_documents",
    ] {
        assert!(
            tool_names.contains(&allowed),
            "expected agent tool {allowed} in MCP list"
        );
    }
    for hidden in [
        "vendor_accept_document",
        "vendor_reject_document",
        "vendor_remove_document",
        "vendor_request_document",
        "vendor_cancel_document_request",
        "vendor_set_tax_id",
    ] {
        assert!(
            !tool_names.contains(&hidden),
            "person-only tool {hidden} leaked to agent MCP list"
        );
    }

    db.drop().await;
}

#[tokio::test]
async fn vendor_owner_never_sees_or_opens_tax_forms() {
    use axum::body::Body;
    use axum::http::{Request, StatusCode, header};
    use tower::ServiceExt;

    let Some(db) = TestDb::with_storage().await else {
        return;
    };
    let state = test_sealer_state(&db);
    let alice = person("alice");
    let v = vendor(&state, &alice, "Harbor Logistics").await;

    let mut filed = Vec::new();
    for (kind, name) in [("w9", "w9.pdf"), ("w8", "w8.pdf"), ("coi", "coi.pdf")] {
        let doc = upload_vendor_doc(&state, &alice, name, kind).await;
        let vd = commit(
            &state,
            &alice,
            "vendor.file_document",
            json!({ "vendor_id": v, "document_id": doc["id"], "kind": kind }),
        )
        .await
        .unwrap()["result"]["document"]["id"]
            .as_str()
            .unwrap()
            .to_owned();
        filed.push((kind, vd));
    }

    commit(
        &state,
        &alice,
        "person.add",
        json!({ "email": "owner@a.test", "name": "Owner", "actor": "owner", "roles": ["vendor_owner"] }),
    )
    .await
    .unwrap();
    commit(
        &state,
        &alice,
        "vendor.update",
        json!({ "vendor_id": v, "owner_actor": "owner" }),
    )
    .await
    .unwrap();
    let owner = Actor::person(payvy_store::DEFAULT_ORG, "owner");

    let kinds = |docs: &Value| -> Vec<String> {
        docs.as_array()
            .unwrap()
            .iter()
            .map(|d| d["kind"].as_str().unwrap().to_owned())
            .collect()
    };

    // The company sees all three; the vendor owner sees only the COI, in both reads.
    let company = commit(
        &state,
        &alice,
        "vendor.list_documents",
        json!({ "vendor_id": v }),
    )
    .await
    .unwrap()["result"]
        .clone();
    assert_eq!(kinds(&company["documents"]).len(), 3);
    let listed = commit(
        &state,
        &owner,
        "vendor.list_documents",
        json!({ "vendor_id": v }),
    )
    .await
    .unwrap()["result"]
        .clone();
    assert_eq!(kinds(&listed["documents"]), vec!["coi"]);
    let owned = commit(&state, &owner, "vendor.get", json!({ "vendor_id": v }))
        .await
        .unwrap()["result"]
        .clone();
    assert_eq!(owned["scope"], "owned");
    assert_eq!(kinds(&owned["documents"]), vec!["coi"]);
    let filtered = commit(
        &state,
        &owner,
        "vendor.list_documents",
        json!({ "vendor_id": v, "kind": "w9" }),
    )
    .await
    .unwrap()["result"]
        .clone();
    assert!(filtered["documents"].as_array().unwrap().is_empty());

    // Opening the files: tax forms are 404 for the owner, the COI opens.
    let (owner_key, hash) = payvy_server::new_api_key().unwrap();
    state
        .store
        .insert_api_key(
            payvy_store::DEFAULT_ORG,
            "owner",
            payvy_store::ActorKind::Person,
            &hash,
        )
        .await
        .unwrap();
    for (kind, vd) in &filed {
        let open = |key: String| {
            let state = state.clone();
            let vd = vd.clone();
            async move {
                payvy_server::router(state)
                    .oneshot(
                        Request::get(format!("/api/vendor-documents/{vd}/file"))
                            .header(header::AUTHORIZATION, format!("Bearer {key}"))
                            .body(Body::empty())
                            .unwrap(),
                    )
                    .await
                    .unwrap()
                    .status()
            }
        };
        let expected = if *kind == "coi" {
            StatusCode::OK
        } else {
            StatusCode::NOT_FOUND
        };
        assert_eq!(
            open(owner_key.clone()).await,
            expected,
            "owner opening {kind}"
        );
        assert_eq!(
            open(common::ADMIN_KEY.to_owned()).await,
            StatusCode::OK,
            "admin opening {kind}"
        );
    }

    db.drop().await;
}
