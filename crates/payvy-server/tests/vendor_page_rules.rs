//! Vendor page rules ("always hide statement pages from this vendor"):
//! per-vendor rules set by a person, applied when a reading is recorded,
//! fenced against invoice/other/restored/multi-invoice pages, with clean vs.
//! contaminated reading handling, background reader one-shot re-read, and RLS.

use std::sync::{Arc, Mutex};

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::post;
use base64::Engine;
use payvy_extract::{Config, Extractor, Provider};
use payvy_server::commands::CommandError;
use payvy_store::DEFAULT_ORG;
use serde_json::{Value, json};
use uuid::Uuid;

mod common;
use common::{TestDb, agent, commit, person, vendor};

#[derive(Clone, Default)]
struct Fake {
    answers: Arc<Mutex<Vec<(StatusCode, Value)>>>,
    seen: Arc<Mutex<Vec<Value>>>,
}

impl Fake {
    fn answer(&self, body: Value) {
        self.answers.lock().unwrap().push((StatusCode::OK, body));
    }

    fn call_count(&self) -> usize {
        self.seen.lock().unwrap().len()
    }
}

async fn reply(State(fake): State<Fake>, Json(body): Json<Value>) -> (StatusCode, Json<Value>) {
    fake.seen.lock().unwrap().push(body);
    let next = {
        let mut q = fake.answers.lock().unwrap();
        (!q.is_empty()).then(|| q.remove(0))
    };
    let (status, body) = next.unwrap_or((
        StatusCode::INTERNAL_SERVER_ERROR,
        json!({ "error": { "message": "no answer queued" } }),
    ));
    (status, Json(body))
}

async fn db_with_fake() -> Option<(TestDb, Fake)> {
    let mut db = TestDb::with_storage().await?;
    let fake = Fake::default();
    let app = axum::Router::new()
        .route("/v1/chat/completions", post(reply))
        .with_state(fake.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let extractor = Extractor::new(Config {
        provider: Provider::OpenAiCompatible,
        base_url: format!("http://{addr}/v1"),
        api_key: Some("test-key".into()),
        model: "fake-model".into(),
    })
    .unwrap();
    db.state = db.state.clone().with_extractor(extractor);
    Some((db, fake))
}

fn openai_says(answer: &Value) -> Value {
    json!({
        "model": "fake-model",
        "choices": [{
            "finish_reason": "stop",
            "message": { "role": "assistant", "content": answer.to_string() }
        }]
    })
}

/// A valid `n`-page PDF, unique per call so hashes never collide.
fn pdf(n: usize) -> Vec<u8> {
    let kids: Vec<String> = (0..n).map(|i| format!("{} 0 R", i + 3)).collect();
    let mut objects = vec![
        "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
        format!("<< /Type /Pages /Kids [{}] /Count {n} >>", kids.join(" ")),
    ];
    for _ in 0..n {
        objects.push("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] >>".into());
    }
    let mut out = format!("%PDF-1.4\n% {}\n", Uuid::new_v4());
    let mut offsets = Vec::new();
    for (i, o) in objects.iter().enumerate() {
        offsets.push(out.len());
        out += &format!("{} 0 obj\n{o}\nendobj\n", i + 1);
    }
    let xref = out.len();
    out += &format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1);
    for o in offsets {
        out += &format!("{o:010} 00000 n \n");
    }
    out += &format!(
        "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
        objects.len() + 1
    );
    out.into_bytes()
}

async fn upload_pdf(db: &TestDb, n: usize, name: &str) -> String {
    let up = commit(
        &db.state,
        &person("robert"),
        "document.upload",
        json!({
            "filename": name,
            "content_base64": base64::engine::general_purpose::STANDARD.encode(pdf(n)),
        }),
    )
    .await
    .unwrap();
    up["result"]["id"].as_str().unwrap().to_owned()
}

fn clean_reading(vendor_name: &str, invoice_number: &str, page_kinds: Value) -> Value {
    json!({
        "kind": "invoice",
        "vendor_name": vendor_name,
        "vendor_email": null,
        "vendor_address": "100 Main St",
        "account_number": null,
        "invoice_number": invoice_number,
        "invoice_date": "2026-11-25",
        "due_date": "2026-12-25",
        "terms": "Net 30",
        "currency": "USD",
        "po_number": null,
        "service_address": null,
        "subtotal": "99.00",
        "tax": "0.00",
        "total": "99.00",
        "previous_balance": null,
        "payments_received": null,
        "amount_due": null,
        "lines": [{ "description": "Monthly rental", "amount": "99.00" }],
        "notes": null,
        "invoices": [],
        "page_kinds": page_kinds,
    })
}

async fn doc_get(db: &TestDb, doc_id: &str) -> Value {
    commit(
        &db.state,
        &person("robert"),
        "document.get",
        json!({ "document_id": doc_id }),
    )
    .await
    .unwrap()["result"]
        .clone()
}

#[tokio::test]
async fn clean_reading_hides_statement_pages_keeps_reading_and_files_invoice() {
    let Some((db, fake)) = db_with_fake().await else {
        return;
    };
    let vid = vendor(&db.state, &person("robert"), "Sun Container Co").await;
    let added = commit(
        &db.state,
        &person("robert"),
        "vendor.page_rule_add",
        json!({ "vendor_id": vid, "page_kind": "statement" }),
    )
    .await
    .unwrap();
    let rule_id = added["result"]["id"].as_str().unwrap().to_owned();

    let doc_id = upload_pdf(&db, 3, "inv-3896099.pdf").await;
    fake.answer(openai_says(&clean_reading(
        "Sun Container Co",
        "3896099",
        json!([
            { "page": 1, "kind": "statement" },
            { "page": 2, "kind": "statement" },
            { "page": 3, "kind": "invoice" }
        ]),
    )));

    let res = commit(
        &db.state,
        &person("robert"),
        "document.extract",
        json!({ "document_id": doc_id }),
    )
    .await
    .unwrap();
    assert_eq!(res["result"]["page_rules"]["hidden_pages"], json!([1, 2]));
    assert_eq!(res["result"]["page_rules"]["reading_kept"], json!(true));
    assert_eq!(res["result"]["page_rules"]["reread_needed"], json!(false));

    let doc = doc_get(&db, &doc_id).await;
    assert_eq!(doc["pages"]["version"], json!(1));
    assert_eq!(doc["pages"]["arrangement"][0]["hidden"], json!(true));
    assert_eq!(doc["pages"]["arrangement"][1]["hidden"], json!(true));
    assert_eq!(doc["pages"]["arrangement"][2]["hidden"], json!(false));
    assert_eq!(doc["extractions"][0]["out_of_date"], json!(false));
    assert_eq!(
        doc["pages"]["rule_hidden"],
        json!([
            { "page": 1, "page_kind": "statement", "rule_id": rule_id },
            { "page": 2, "page_kind": "statement", "rule_id": rule_id }
        ])
    );

    // The document.arranged event names workflow, the rule, and that the reading predates hiding.
    let arranged = doc["history"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["kind"] == "document.arranged")
        .expect("document.arranged event");
    assert_eq!(arranged["actor"], "workflow");
    assert_eq!(arranged["payload"]["reading_predates_hiding"], json!(true));
    assert_eq!(arranged["payload"]["page_rules"][0]["rule_id"], rule_id);
    assert_eq!(arranged["payload"]["page_rules"][0]["pages"], json!([1, 2]));

    // bill.create files the arrangement with only page 3 visible.
    let bill = commit(
        &db.state,
        &person("robert"),
        "bill.create",
        json!({
            "vendor_id": vid,
            "invoice_number": "3896099",
            "invoice_date": "2026-11-25",
            "amount_cents": 9900,
            "document_id": doc_id,
            "extraction_id": doc["extractions"][0]["extraction"]["id"],
        }),
    )
    .await
    .unwrap();
    let bill_id = bill["result"]["bill"]["id"].as_str().unwrap();
    let detail = commit(
        &db.state,
        &person("robert"),
        "bill.get",
        json!({ "bill_id": bill_id }),
    )
    .await
    .unwrap();
    assert_eq!(detail["result"]["arrangement"]["version"], json!(1));
    let visible: Vec<u64> = detail["result"]["arrangement"]["pages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|p| p["hidden"] == false)
        .map(|p| p["page"].as_u64().unwrap())
        .collect();
    assert_eq!(visible, vec![3]);
}

#[tokio::test]
async fn failed_check_hides_pages_marks_out_of_date_and_worker_rereads_once_then_stops() {
    let Some((db, fake)) = db_with_fake().await else {
        return;
    };
    let vid = vendor(&db.state, &person("robert"), "Desert Storage").await;
    commit(
        &db.state,
        &person("robert"),
        "vendor.page_rule_add",
        json!({ "vendor_id": vid, "page_kind": "statement" }),
    )
    .await
    .unwrap();

    let doc_id = upload_pdf(&db, 3, "contaminated.pdf").await;

    // First reading: contaminated by statement pages (total doesn't match lines -> check fails).
    let mut bad = clean_reading(
        "Desert Storage",
        "DS-100",
        json!([
            { "page": 1, "kind": "statement" },
            { "page": 2, "kind": "statement" },
            { "page": 3, "kind": "invoice" }
        ]),
    );
    bad["total"] = json!("1222.25");
    fake.answer(openai_says(&bad));

    // Second reading (after hiding pages 1 & 2): clean read of page 3 only.
    let good = clean_reading(
        "Desert Storage",
        "DS-100",
        json!([{ "page": 3, "kind": "invoice" }]),
    );
    fake.answer(openai_says(&good));

    // One worker tick reads the document, hides pages 1-2, leaves the bad reading
    // out of date, re-reads once on page 3, and stops.
    let n1 = payvy_server::extract_worker::tick(&db.state).await.unwrap();
    assert_eq!(n1, 2, "initial read plus one clean re-read");
    assert_eq!(fake.call_count(), 2);

    // Subsequent tick must not loop.
    let n2 = payvy_server::extract_worker::tick(&db.state).await.unwrap();
    assert_eq!(n2, 0);
    assert_eq!(fake.call_count(), 2);

    let doc = doc_get(&db, &doc_id).await;
    assert_eq!(doc["pages"]["version"], json!(1));
    let extractions = doc["extractions"].as_array().unwrap();
    assert_eq!(extractions.len(), 2);
    // Extraction at version 1 is up-to-date and ready; earlier contaminated one at version 0 stayed out of date.
    let v1 = extractions
        .iter()
        .find(|e| e["extraction"]["arrangement_version"] == json!(1))
        .expect("version 1 extraction");
    let v0 = extractions
        .iter()
        .find(|e| e["extraction"]["arrangement_version"] == json!(0))
        .expect("version 0 extraction");
    assert_eq!(v1["out_of_date"], json!(false));
    assert_eq!(v1["ready"], json!(true));
    assert_eq!(v0["out_of_date"], json!(true));
    assert_eq!(v0["ready"], json!(false));

    // The document.arranged event recorded reading_predates_hiding: false.
    let arranged = doc["history"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["kind"] == "document.arranged")
        .unwrap();
    assert_eq!(arranged["payload"]["reading_predates_hiding"], json!(false));

    // Offer's effective page_kinds still remembers pages 1 and 2 were statements
    // even though the latest reading only covered page 3!
    assert_eq!(
        doc["pages"]["page_kinds"],
        json!([
            { "page": 1, "kind": "statement" },
            { "page": 2, "kind": "statement" },
            { "page": 3, "kind": "invoice" }
        ])
    );
}

#[tokio::test]
async fn statement_listed_in_invoices_is_dropped_rule_applies_and_no_split_is_made() {
    let Some((db, fake)) = db_with_fake().await else {
        return;
    };
    let vid = vendor(&db.state, &person("robert"), "Mesa Containers").await;
    commit(
        &db.state,
        &person("robert"),
        "vendor.page_rule_add",
        json!({ "vendor_id": vid, "page_kind": "statement" }),
    )
    .await
    .unwrap();

    let doc_id = upload_pdf(&db, 3, "mesa.pdf").await;
    let mut reading = clean_reading(
        "Mesa Containers",
        "MC-200",
        json!([
            { "page": 1, "kind": "statement" },
            { "page": 2, "kind": "statement" },
            { "page": 3, "kind": "invoice" }
        ]),
    );
    // Model mistakenly listed the statement pages as a second invoice.
    reading["invoices"] = json!([
        { "pages": [1, 2], "invoice_number": null, "total": "1,222.25" },
        { "pages": [3], "invoice_number": "MC-200", "total": "99.00" }
    ]);
    fake.answer(openai_says(&reading));

    // Run as an agent (where auto_split would fire if two invoices remained).
    let res = commit(
        &db.state,
        &agent("extractor"),
        "document.extract",
        json!({ "document_id": doc_id }),
    )
    .await
    .unwrap();
    assert_eq!(res["result"]["ready"], json!(true));
    assert_eq!(res["result"]["invoices"], json!([]));
    assert!(res["result"].get("split").is_none());
    assert_eq!(res["result"]["page_rules"]["hidden_pages"], json!([1, 2]));

    let doc = doc_get(&db, &doc_id).await;
    assert_eq!(doc["document"]["status"], "inbox");
    assert_eq!(doc["split_into"], json!([]));
    assert_eq!(doc["pages"]["arrangement"][0]["hidden"], json!(true));
    assert_eq!(doc["pages"]["arrangement"][1]["hidden"], json!(true));
    assert_eq!(doc["pages"]["arrangement"][2]["hidden"], json!(false));
}

#[tokio::test]
async fn restored_page_is_not_rehidden_while_other_rules_still_apply() {
    let Some((db, fake)) = db_with_fake().await else {
        return;
    };
    let vid = vendor(&db.state, &person("robert"), "Canyon Rentals").await;
    commit(
        &db.state,
        &person("robert"),
        "vendor.page_rule_add",
        json!({ "vendor_id": vid, "page_kind": "terms" }),
    )
    .await
    .unwrap();

    let doc_id = upload_pdf(&db, 3, "canyon.pdf").await;
    let kinds = json!([
        { "page": 1, "kind": "statement" },
        { "page": 2, "kind": "invoice" },
        { "page": 3, "kind": "terms" }
    ]);
    fake.answer(openai_says(&clean_reading(
        "Canyon Rentals",
        "CR-10",
        kinds.clone(),
    )));

    // First read: terms rule hides page 3.
    commit(
        &db.state,
        &person("robert"),
        "document.extract",
        json!({ "document_id": doc_id }),
    )
    .await
    .unwrap();
    let doc = doc_get(&db, &doc_id).await;
    assert_eq!(doc["pages"]["arrangement"][2]["hidden"], json!(true));

    // Person restores page 3.
    commit(
        &db.state,
        &person("robert"),
        "document.arrange",
        json!({
            "document_id": doc_id,
            "expected_version": 1,
            "pages": [
                { "page": 1, "hidden": false },
                { "page": 2, "hidden": false },
                { "page": 3, "hidden": false }
            ]
        }),
    )
    .await
    .unwrap();

    // Add a second rule for statement pages, then read again.
    commit(
        &db.state,
        &person("robert"),
        "vendor.page_rule_add",
        json!({ "vendor_id": vid, "page_kind": "statement" }),
    )
    .await
    .unwrap();
    fake.answer(openai_says(&clean_reading(
        "Canyon Rentals",
        "CR-10",
        kinds.clone(),
    )));
    commit(
        &db.state,
        &person("robert"),
        "document.extract",
        json!({ "document_id": doc_id, "again": true }),
    )
    .await
    .unwrap();

    let doc = doc_get(&db, &doc_id).await;
    // Statement page 1 is hidden, invoice page 2 stays visible, and person-restored
    // terms page 3 stays visible!
    assert_eq!(doc["pages"]["arrangement"][0]["hidden"], json!(true));
    assert_eq!(doc["pages"]["arrangement"][1]["hidden"], json!(false));
    assert_eq!(doc["pages"]["arrangement"][2]["hidden"], json!(false));

    // Reading a third time with only page 3 restored does not re-hide page 3.
    fake.answer(openai_says(&clean_reading(
        "Canyon Rentals",
        "CR-10",
        kinds,
    )));
    let third = commit(
        &db.state,
        &person("robert"),
        "document.extract",
        json!({ "document_id": doc_id, "again": true }),
    )
    .await
    .unwrap();
    assert!(third["result"].get("page_rules").is_none());
    let doc = doc_get(&db, &doc_id).await;
    assert_eq!(doc["pages"]["arrangement"][2]["hidden"], json!(false));
}

#[tokio::test]
async fn page_kinds_for_offer_survive_hide_then_read_again() {
    let Some((db, fake)) = db_with_fake().await else {
        return;
    };
    let _vid = vendor(&db.state, &person("robert"), "Palo Verde Supply").await;
    let doc_id = upload_pdf(&db, 3, "palo.pdf").await;

    // First reading sees all 3 pages.
    fake.answer(openai_says(&clean_reading(
        "Palo Verde Supply",
        "PV-1",
        json!([
            { "page": 1, "kind": "statement" },
            { "page": 2, "kind": "statement" },
            { "page": 3, "kind": "invoice" }
        ]),
    )));
    commit(
        &db.state,
        &person("robert"),
        "document.extract",
        json!({ "document_id": doc_id }),
    )
    .await
    .unwrap();

    // Person hides pages 1 and 2 manually.
    commit(
        &db.state,
        &person("robert"),
        "document.arrange",
        json!({
            "document_id": doc_id,
            "expected_version": 0,
            "pages": [
                { "page": 1, "hidden": true },
                { "page": 2, "hidden": true },
                { "page": 3, "hidden": false }
            ]
        }),
    )
    .await
    .unwrap();

    // Person clicks Read again: second reading only sees page 3!
    db.advance(1);
    fake.answer(openai_says(&clean_reading(
        "Palo Verde Supply",
        "PV-1",
        json!([{ "page": 3, "kind": "invoice" }]),
    )));
    commit(
        &db.state,
        &person("robert"),
        "document.extract",
        json!({ "document_id": doc_id, "again": true }),
    )
    .await
    .unwrap();

    let doc = doc_get(&db, &doc_id).await;
    // Latest extraction only has page 3, while pages.page_kinds retains pages 1 and 2.
    assert_eq!(
        doc["extractions"][0]["page_kinds"],
        json!([{ "page": 3, "kind": "invoice" }])
    );
    assert_eq!(
        doc["pages"]["page_kinds"],
        json!([
            { "page": 1, "kind": "statement" },
            { "page": 2, "kind": "statement" },
            { "page": 3, "kind": "invoice" }
        ])
    );
}

#[tokio::test]
async fn guards_prevent_hiding_when_no_rule_unmatched_only_statements_or_no_kinds() {
    let Some((db, fake)) = db_with_fake().await else {
        return;
    };
    let vid_no_rule = vendor(&db.state, &person("robert"), "Plain Vendor").await;
    let vid_with_rule = vendor(&db.state, &person("robert"), "Ruled Vendor").await;
    commit(
        &db.state,
        &person("robert"),
        "vendor.page_rule_add",
        json!({ "vendor_id": vid_with_rule, "page_kind": "statement" }),
    )
    .await
    .unwrap();

    // 1. Vendor with no rule -> nothing hidden.
    let d1 = upload_pdf(&db, 2, "no-rule.pdf").await;
    fake.answer(openai_says(&clean_reading(
        "Plain Vendor",
        "PL-1",
        json!([
            { "page": 1, "kind": "statement" },
            { "page": 2, "kind": "invoice" }
        ]),
    )));
    let r1 = commit(
        &db.state,
        &person("robert"),
        "document.extract",
        json!({ "document_id": d1 }),
    )
    .await
    .unwrap();
    assert!(r1["result"].get("page_rules").is_none());
    assert_eq!(doc_get(&db, &d1).await["pages"]["version"], json!(0));
    let _ = vid_no_rule;

    // 2. Unmatched vendor -> nothing hidden.
    let d2 = upload_pdf(&db, 2, "unmatched.pdf").await;
    fake.answer(openai_says(&clean_reading(
        "Unknown Vendor LLC",
        "UN-1",
        json!([
            { "page": 1, "kind": "statement" },
            { "page": 2, "kind": "invoice" }
        ]),
    )));
    commit(
        &db.state,
        &person("robert"),
        "document.extract",
        json!({ "document_id": d2 }),
    )
    .await
    .unwrap();
    assert_eq!(doc_get(&db, &d2).await["pages"]["version"], json!(0));

    // 3. Reading without page_kinds -> nothing hidden.
    let d3 = upload_pdf(&db, 2, "no-kinds.pdf").await;
    let mut no_kinds = clean_reading("Ruled Vendor", "RV-1", json!([]));
    no_kinds.as_object_mut().unwrap().remove("page_kinds");
    fake.answer(openai_says(&no_kinds));
    commit(
        &db.state,
        &person("robert"),
        "document.extract",
        json!({ "document_id": d3 }),
    )
    .await
    .unwrap();
    assert_eq!(doc_get(&db, &d3).await["pages"]["version"], json!(0));

    // 4. File that is only statement pages (no invoice page) -> nothing hidden.
    let d4 = upload_pdf(&db, 2, "statement-only.pdf").await;
    let mut only_stmt = clean_reading(
        "Ruled Vendor",
        "RV-2",
        json!([
            { "page": 1, "kind": "statement" },
            { "page": 2, "kind": "statement" }
        ]),
    );
    only_stmt["kind"] = json!("statement");
    fake.answer(openai_says(&only_stmt));
    commit(
        &db.state,
        &person("robert"),
        "document.extract",
        json!({ "document_id": d4 }),
    )
    .await
    .unwrap();
    assert_eq!(doc_get(&db, &d4).await["pages"]["version"], json!(0));

    // 5. Filed / locked document cannot be extracted or modified by a rule.
    let d5 = upload_pdf(&db, 2, "filed.pdf").await;
    commit(
        &db.state,
        &person("robert"),
        "bill.create",
        json!({
            "vendor_id": vid_with_rule,
            "invoice_number": "RV-FILED",
            "invoice_date": "2026-11-25",
            "amount_cents": 5000,
            "document_id": d5,
        }),
    )
    .await
    .unwrap();
    let err = commit(
        &db.state,
        &person("robert"),
        "document.submit_reading",
        json!({
            "document_id": d5,
            "reading": clean_reading(
                "Ruled Vendor",
                "RV-FILED",
                json!([
                    { "page": 1, "kind": "statement" },
                    { "page": 2, "kind": "invoice" }
                ]),
            )
        }),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, CommandError::Conflict(_)));
    assert_eq!(doc_get(&db, &d5).await["pages"]["version"], json!(0));
}

#[tokio::test]
async fn command_db_constraints_permissions_and_rls() {
    let Some((db, _fake)) = db_with_fake().await else {
        return;
    };
    let vid = vendor(&db.state, &person("robert"), "Rule Guard Vendor").await;

    // invoice, credit_memo and other are refused at the command.
    for bad in ["invoice", "credit_memo", "other", "unknown"] {
        let err = commit(
            &db.state,
            &person("robert"),
            "vendor.page_rule_add",
            json!({ "vendor_id": vid, "page_kind": bad }),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, CommandError::Invalid(_)), "{bad}: {err:?}");
    }

    // invoice, credit_memo and other are also refused at the database CHECK constraint.
    for bad in ["invoice", "credit_memo", "other"] {
        let mut tx = db.state.store.begin(DEFAULT_ORG).await.unwrap();
        let db_res = sqlx::query(
            "INSERT INTO vendor_page_rules (id, org_id, vendor_id, page_kind, status, created_by, created_at)
             VALUES ($1, $2, $3, $4, 'active', 'robert', now())",
        )
        .bind(Uuid::new_v4())
        .bind(DEFAULT_ORG)
        .bind(Uuid::parse_str(&vid).unwrap())
        .bind(bad)
        .execute(&mut *tx)
        .await;
        assert!(db_res.is_err(), "DB CHECK must reject {bad}");
        let _ = tx.rollback().await;
    }

    // Agent keys are refused on add and retire, but can read vendor.get.
    let err = commit(
        &db.state,
        &agent("claude-ap"),
        "vendor.page_rule_add",
        json!({ "vendor_id": vid, "page_kind": "statement" }),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, CommandError::PersonOnly(_)), "{err:?}");

    let added = commit(
        &db.state,
        &person("robert"),
        "vendor.page_rule_add",
        json!({ "vendor_id": vid, "page_kind": "statement" }),
    )
    .await
    .unwrap();
    let rule_id = added["result"]["id"].as_str().unwrap().to_owned();

    // Duplicate active rule is refused.
    let dup = commit(
        &db.state,
        &person("robert"),
        "vendor.page_rule_add",
        json!({ "vendor_id": vid, "page_kind": "statement" }),
    )
    .await
    .unwrap_err();
    assert!(matches!(dup, CommandError::Conflict(_)));

    // Agent can read page_rules on vendor.get, but cannot retire.
    let got = commit(
        &db.state,
        &agent("claude-ap"),
        "vendor.get",
        json!({ "vendor_id": vid }),
    )
    .await
    .unwrap();
    assert_eq!(got["result"]["page_rules"].as_array().unwrap().len(), 1);
    assert_eq!(got["result"]["page_rules"][0]["page_kind"], "statement");

    let err = commit(
        &db.state,
        &agent("claude-ap"),
        "vendor.page_rule_retire",
        json!({ "rule_id": rule_id }),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, CommandError::PersonOnly(_)), "{err:?}");

    // RLS: another organization cannot see or retire this company's rule.
    let other_org = db.add_org().await;
    let other_person = payvy_server::Actor::administrator(other_org, "alice");
    let mut other_tx = db.state.store.begin(other_org).await.unwrap();
    let other_rules =
        payvy_store::active_vendor_page_rules(&mut other_tx, Uuid::parse_str(&vid).unwrap())
            .await
            .unwrap();
    assert!(other_rules.is_empty(), "RLS must hide rules across orgs");
    other_tx.rollback().await.unwrap();
    let rls_err = commit(
        &db.state,
        &other_person,
        "vendor.page_rule_retire",
        json!({ "rule_id": rule_id }),
    )
    .await
    .unwrap_err();
    assert!(matches!(rls_err, CommandError::NotFound(_)), "{rls_err:?}");

    // Retiring succeeds, double-retiring fails, and re-adding succeeds afterwards.
    commit(
        &db.state,
        &person("robert"),
        "vendor.page_rule_retire",
        json!({ "rule_id": rule_id }),
    )
    .await
    .unwrap();
    let again = commit(
        &db.state,
        &person("robert"),
        "vendor.page_rule_retire",
        json!({ "rule_id": rule_id }),
    )
    .await
    .unwrap_err();
    assert!(matches!(again, CommandError::Conflict(_)));

    let readded = commit(
        &db.state,
        &person("robert"),
        "vendor.page_rule_add",
        json!({ "vendor_id": vid, "page_kind": "statement" }),
    )
    .await
    .unwrap();
    assert_ne!(readded["result"]["id"], added["result"]["id"]);
}

#[tokio::test]
async fn background_reader_applies_rule_on_clean_reading_without_extra_call() {
    let Some((db, fake)) = db_with_fake().await else {
        return;
    };
    let vid = vendor(&db.state, &person("robert"), "Sonora Storage").await;
    commit(
        &db.state,
        &person("robert"),
        "vendor.page_rule_add",
        json!({ "vendor_id": vid, "page_kind": "statement" }),
    )
    .await
    .unwrap();

    let doc_id = upload_pdf(&db, 3, "sonora.pdf").await;
    fake.answer(openai_says(&clean_reading(
        "Sonora Storage",
        "SS-900",
        json!([
            { "page": 1, "kind": "statement" },
            { "page": 2, "kind": "statement" },
            { "page": 3, "kind": "invoice" }
        ]),
    )));

    let n = payvy_server::extract_worker::tick(&db.state).await.unwrap();
    assert_eq!(n, 1);
    assert_eq!(fake.call_count(), 1);

    let doc = doc_get(&db, &doc_id).await;
    assert_eq!(doc["pages"]["version"], json!(1));
    assert_eq!(doc["pages"]["arrangement"][0]["hidden"], json!(true));
    assert_eq!(doc["pages"]["arrangement"][1]["hidden"], json!(true));
    assert_eq!(doc["pages"]["arrangement"][2]["hidden"], json!(false));
    assert_eq!(doc["extractions"][0]["out_of_date"], json!(false));
    assert_eq!(
        payvy_server::extract_worker::tick(&db.state).await.unwrap(),
        0
    );
    assert_eq!(fake.call_count(), 1);
}

#[tokio::test]
async fn v2_reading_keeps_clean_evidence_and_rejects_evidence_on_hidden_page() {
    let Some((db, fake)) = db_with_fake().await else {
        return;
    };
    commit(
        &db.state,
        &person("robert"),
        "invoice_review.configure",
        json!({ "enabled": true, "extraction_v2_enabled": true }),
    )
    .await
    .unwrap();
    let vid = vendor(&db.state, &person("robert"), "V2 Storage").await;
    commit(
        &db.state,
        &person("robert"),
        "vendor.page_rule_add",
        json!({ "vendor_id": vid, "page_kind": "statement" }),
    )
    .await
    .unwrap();

    let v2_reading = |evidence_page: u32, inv: &str| {
        let mut r = clean_reading(
            "V2 Storage",
            inv,
            json!([
                { "page": 1, "kind": "statement" },
                { "page": 2, "kind": "invoice" }
            ]),
        );
        r["coverage"] = json!({ "pages_read": [1, 2], "complete": true, "reason": null });
        r["lines"] = json!([{
            "description": "Monthly rental",
            "amount": "99.00",
            "details": {
                "quantity": null,
                "unit": null,
                "unit_price": null,
                "tax_amount": null,
                "tax_rate": null,
                "item_code": null,
                "service_start": null,
                "service_end": null,
                "states": {
                    "description": "present",
                    "amount": "present",
                    "quantity": "absent",
                    "unit": "absent",
                    "unit_price": "absent",
                    "tax_amount": "absent",
                    "tax_rate": "absent",
                    "item_code": "absent",
                    "service_start": "absent",
                    "service_end": "absent"
                },
                "evidence": [
                    { "field": "description", "page": evidence_page, "quote": "Monthly rental 99.00" },
                    { "field": "amount", "page": evidence_page, "quote": "Monthly rental 99.00" }
                ]
            }
        }]);
        r
    };

    // Evidence on page 2 (visible invoice page) -> clean, stamped up to date.
    let d_clean = upload_pdf(&db, 2, "v2-clean.pdf").await;
    fake.answer(openai_says(&v2_reading(2, "V2-1")));
    let res_clean = commit(
        &db.state,
        &person("robert"),
        "document.extract",
        json!({ "document_id": d_clean }),
    )
    .await
    .unwrap();
    assert_eq!(
        res_clean["result"]["page_rules"]["reading_kept"],
        json!(true)
    );
    assert_eq!(
        doc_get(&db, &d_clean).await["extractions"][0]["out_of_date"],
        json!(false)
    );

    // Evidence pointing at page 1 (hidden statement page) -> hides page 1, leaves reading out of date!
    let d_dirty = upload_pdf(&db, 2, "v2-dirty.pdf").await;
    fake.answer(openai_says(&v2_reading(1, "V2-2")));
    let res_dirty = commit(
        &db.state,
        &person("robert"),
        "document.extract",
        json!({ "document_id": d_dirty }),
    )
    .await
    .unwrap();
    assert_eq!(
        res_dirty["result"]["page_rules"]["reading_kept"],
        json!(false)
    );
    assert_eq!(
        res_dirty["result"]["page_rules"]["reread_needed"],
        json!(true)
    );
    let doc_dirty = doc_get(&db, &d_dirty).await;
    assert_eq!(doc_dirty["pages"]["arrangement"][0]["hidden"], json!(true));
    assert_eq!(doc_dirty["extractions"][0]["out_of_date"], json!(true));
}
