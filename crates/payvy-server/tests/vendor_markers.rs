//! Vendor markers: person-selected invoice quotes and unmatched printed names
//! that teach Payvy how a vendor's invoices identify it.

use base64::{Engine, engine::general_purpose::STANDARD};
use payvy_server::commands::CommandError;
use serde_json::{Value, json};

mod common;
use common::{TestDb, agent, commit, person, vendor};

/// Builds a real one-page PDF containing `lines` so `pdftotext` locates them.
fn make_pdf(lines: &[&str]) -> Vec<u8> {
    let text = lines
        .iter()
        .enumerate()
        .map(|(i, l)| {
            let escaped = l
                .replace('\\', "\\\\")
                .replace('(', "\\(")
                .replace(')', "\\)");
            format!("BT /F1 12 Tf 72 {} Td ({escaped}) Tj ET", 720 - i * 18)
        })
        .collect::<Vec<_>>()
        .join("\n");
    let objects = [
        "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_string(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 4 0 R /Resources << /Font << /F1 5 0 R >> >> >>".to_string(),
        format!("<< /Length {} >>\nstream\n{text}\nendstream", text.len()),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_string(),
    ];
    let mut out = String::from("%PDF-1.4\n");
    let mut offsets = Vec::new();
    for (i, obj) in objects.iter().enumerate() {
        offsets.push(out.len());
        out.push_str(&format!("{} 0 obj\n{obj}\nendobj\n", i + 1));
    }
    let xref = out.len();
    out.push_str(&format!(
        "xref\n0 {}\n0000000000 65535 f \n",
        objects.len() + 1
    ));
    for off in offsets {
        out.push_str(&format!("{off:010} 00000 n \n"));
    }
    out.push_str(&format!(
        "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
        objects.len() + 1
    ));
    out.into_bytes()
}

async fn upload_pdf(
    db: &TestDb,
    who: &payvy_server::Actor,
    filename: &str,
    lines: &[&str],
) -> String {
    let bytes = make_pdf(lines);
    let doc = commit(
        &db.state,
        who,
        "document.upload",
        json!({
            "filename": filename,
            "content_base64": STANDARD.encode(&bytes),
        }),
    )
    .await
    .unwrap();
    doc["result"]["id"].as_str().unwrap().to_owned()
}

async fn submit_invoice(
    db: &TestDb,
    doc_id: &str,
    vendor_name: Option<&str>,
    account_number: Option<&str>,
    invoice_number: &str,
) -> Value {
    commit(
        &db.state,
        &agent("reader"),
        "document.submit_reading",
        json!({
            "document_id": doc_id,
            "reading": {
                "kind": "invoice",
                "vendor_name": vendor_name,
                "account_number": account_number,
                "invoice_number": invoice_number,
                "invoice_date": "2027-01-12",
                "currency": "USD",
                "total": "240.00",
                "lines": [{"description": "Monthly roll-off service", "amount": "240.00"}]
            }
        }),
    )
    .await
    .unwrap()["result"]
        .clone()
}

#[tokio::test]
async fn person_selected_marker_on_bill_create_matches_next_document_and_rechecks_inbox() {
    let Some(db) = TestDb::with_storage().await else {
        return;
    };
    let clerk = person("clerk");
    let nw = vendor(&db.state, &clerk, "Northwind Dumpsters").await;

    // Two invoices with the same layout, no account number, and no vendor_name read.
    let doc1 = upload_pdf(
        &db,
        &clerk,
        "nw-001.pdf",
        &[
            "NORTHWIND WASTE DISPATCH",
            "Invoice #: NW-1001",
            "Date: 2027-01-12",
            "Total: $240.00",
        ],
    )
    .await;
    let doc_waiting = upload_pdf(
        &db,
        &clerk,
        "nw-waiting.pdf",
        &[
            "NORTHWIND WASTE DISPATCH",
            "Invoice #: NW-1002",
            "Date: 2027-01-12",
            "Total: $240.00",
        ],
    )
    .await;

    let read1 = submit_invoice(&db, &doc1, None, None, "NW-1001").await;
    assert_eq!(read1["extraction"]["vendor_match"]["result"], "no_match");
    let read_waiting = submit_invoice(&db, &doc_waiting, None, None, "NW-1002").await;
    assert_eq!(
        read_waiting["extraction"]["vendor_match"]["result"],
        "no_match"
    );

    // Person creates the bill from doc1, remembering the selected quote.
    let created = commit(
        &db.state,
        &clerk,
        "bill.create",
        json!({
            "vendor_id": nw,
            "document_id": doc1,
            "extraction_id": read1["extraction"]["id"],
            "invoice_number": "NW-1001",
            "invoice_date": "2027-01-12",
            "amount_cents": 24000,
            "remember_marker": {
                "quote": "NORTHWIND WASTE DISPATCH",
                "page": 1,
                "source": "person_selected"
            }
        }),
    )
    .await
    .unwrap();
    assert_eq!(
        created["result"]["marker_remembered"]["quote"],
        "NORTHWIND WASTE DISPATCH"
    );
    assert_eq!(created["result"]["marker_remembered"]["page"], 1);
    assert_eq!(
        created["result"]["marker_remembered"]["source"],
        "person_selected"
    );
    // The waiting inbox document was re-checked without a new model call!
    assert_eq!(
        created["result"]["rematched_documents"],
        json!([doc_waiting])
    );

    let waiting_after = commit(
        &db.state,
        &clerk,
        "document.get",
        json!({ "document_id": doc_waiting }),
    )
    .await
    .unwrap();
    let vm = &waiting_after["result"]["extractions"][0]["extraction"]["vendor_match"];
    assert_eq!(vm["result"], "matched");
    assert_eq!(vm["vendor_id"], nw);
    assert_eq!(vm["confidence"], "high");
    assert_eq!(
        vm["reasons"],
        json!(["printed 'NORTHWIND WASTE DISPATCH', remembered for Northwind Dumpsters"])
    );

    // A brand new document with the same layout also matches automatically on reading.
    let doc2 = upload_pdf(
        &db,
        &clerk,
        "nw-003.pdf",
        &[
            "Remit to: Northwind Waste Dispatch",
            "Invoice #: NW-1003",
            "Date: 2027-01-12",
            "Total: $240.00",
        ],
    )
    .await;
    let read2 = submit_invoice(&db, &doc2, None, None, "NW-1003").await;
    assert_eq!(read2["extraction"]["vendor_match"]["result"], "matched");
    assert_eq!(read2["extraction"]["vendor_match"]["vendor_id"], nw);
    assert_eq!(read2["extraction"]["vendor_match"]["confidence"], "high");

    // Vendor page returns live markers; agents may list markers too.
    let got_vendor = commit(&db.state, &clerk, "vendor.get", json!({ "vendor_id": nw }))
        .await
        .unwrap();
    assert_eq!(got_vendor["result"]["markers"].as_array().unwrap().len(), 1);
    let marker_id = got_vendor["result"]["markers"][0]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    let agent_list = commit(
        &db.state,
        &agent("helper"),
        "vendor.marker_list",
        json!({ "vendor_id": nw }),
    )
    .await
    .unwrap();
    assert_eq!(agent_list["result"]["markers"].as_array().unwrap().len(), 1);

    // Retiring the marker stops future documents from matching.
    commit(
        &db.state,
        &clerk,
        "vendor.marker_retire",
        json!({ "marker_id": marker_id, "reason": "vendor rebranded" }),
    )
    .await
    .unwrap();

    let doc3 = upload_pdf(
        &db,
        &clerk,
        "nw-004.pdf",
        &[
            "NORTHWIND WASTE DISPATCH",
            "Invoice #: NW-1004",
            "Date: 2027-01-12",
            "Total: $240.00",
        ],
    )
    .await;
    let read3 = submit_invoice(&db, &doc3, None, None, "NW-1004").await;
    assert_eq!(read3["extraction"]["vendor_match"]["result"], "no_match");

    db.drop().await;
}

#[tokio::test]
async fn printed_name_marker_matches_without_selection() {
    let Some(db) = TestDb::with_storage().await else {
        return;
    };
    let clerk = person("clerk");
    let nw = vendor(&db.state, &clerk, "Northwind Dumpsters").await;

    let doc1 = upload_pdf(
        &db,
        &clerk,
        "nw-alias-1.pdf",
        &[
            "NW Dumpsters LLC",
            "Invoice #: NWA-101",
            "Date: 2027-01-12",
            "Total: $240.00",
        ],
    )
    .await;
    let read1 = submit_invoice(&db, &doc1, Some("NW Dumpsters LLC"), None, "NWA-101").await;
    assert_eq!(read1["extraction"]["vendor_match"]["result"], "no_match");

    // document.get offers printed_name_marker when unmatched.
    let detail = commit(
        &db.state,
        &clerk,
        "document.get",
        json!({ "document_id": doc1 }),
    )
    .await
    .unwrap();
    assert_eq!(
        detail["result"]["extractions"][0]["printed_name_marker"],
        json!({
            "quote": "NW Dumpsters LLC",
            "valid": true,
            "owner": null
        })
    );

    // Create bill remembering printed_name.
    commit(
        &db.state,
        &clerk,
        "bill.create",
        json!({
            "vendor_id": nw,
            "document_id": doc1,
            "extraction_id": read1["extraction"]["id"],
            "invoice_number": "NWA-101",
            "invoice_date": "2027-01-12",
            "amount_cents": 24000,
            "remember_marker": {
                "quote": "NW Dumpsters LLC",
                "source": "printed_name"
            }
        }),
    )
    .await
    .unwrap();

    // Next document with the same printed vendor_name matches at High confidence.
    let doc2 = upload_pdf(
        &db,
        &clerk,
        "nw-alias-2.pdf",
        &[
            "NW Dumpsters LLC",
            "Invoice #: NWA-102",
            "Date: 2027-01-12",
            "Total: $240.00",
        ],
    )
    .await;
    let read2 = submit_invoice(&db, &doc2, Some("NW Dumpsters LLC"), None, "NWA-102").await;
    assert_eq!(read2["extraction"]["vendor_match"]["result"], "matched");
    assert_eq!(read2["extraction"]["vendor_match"]["vendor_id"], nw);
    assert_eq!(read2["extraction"]["vendor_match"]["confidence"], "high");

    db.drop().await;
}

#[tokio::test]
async fn marker_guards_refuse_ungrounded_quotes_agents_duplicates_and_bad_keys() {
    let Some(db) = TestDb::with_storage().await else {
        return;
    };
    let clerk = person("clerk");
    let bot = agent("bot");
    let v1 = vendor(&db.state, &clerk, "Northwind Dumpsters").await;
    let v2 = vendor(&db.state, &clerk, "Desert Hauling").await;

    let doc = upload_pdf(
        &db,
        &clerk,
        "guards.pdf",
        &[
            "NORTHWIND WASTE DISPATCH",
            "Invoice",
            "Total",
            "123456",
            "Service dates",
            "Default Company",
            "Invoice #: G-1",
        ],
    )
    .await;

    // Agent is refused on vendor.marker_add and vendor.marker_retire.
    let err = commit(
        &db.state,
        &bot,
        "vendor.marker_add",
        json!({
            "vendor_id": v1,
            "document_id": doc,
            "quote": "NORTHWIND WASTE DISPATCH",
            "page": 1
        }),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, CommandError::PersonOnly(_)), "{err:?}");

    // Quote not on the page is refused.
    let err = commit(
        &db.state,
        &clerk,
        "vendor.marker_add",
        json!({
            "vendor_id": v1,
            "document_id": doc,
            "quote": "NOT PRINTED ANYWHERE",
            "page": 1
        }),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, CommandError::Invalid(_)), "{err:?}");

    // Short, numeric, generic, and company's own name quotes are refused even when printed.
    for bad in ["NW", "123456", "Invoice", "Total", "Service dates"] {
        let err = commit(
            &db.state,
            &clerk,
            "vendor.marker_add",
            json!({
                "vendor_id": v1,
                "document_id": doc,
                "quote": bad,
                "page": 1
            }),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(err, CommandError::Invalid(_)),
            "expected {bad:?} refused, got {err:?}"
        );
    }

    // Rename org and verify own company name is refused even when printed on the page.
    let org_doc = upload_pdf(
        &db,
        &clerk,
        "own-name.pdf",
        &["Harbor Builders LLC", "Invoice #: O-1"],
    )
    .await;
    commit(
        &db.state,
        &clerk,
        "org.update",
        json!({ "name": "Harbor Builders" }),
    )
    .await
    .unwrap();
    let err = commit(
        &db.state,
        &clerk,
        "vendor.marker_add",
        json!({
            "vendor_id": v1,
            "document_id": org_doc,
            "quote": "Harbor Builders LLC",
            "page": 1
        }),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, CommandError::Invalid(_)), "{err:?}");

    // Add valid marker to v1; adding same key to v2 is refused naming v1.
    let added = commit(
        &db.state,
        &clerk,
        "vendor.marker_add",
        json!({
            "vendor_id": v1,
            "document_id": doc,
            "quote": "NORTHWIND WASTE DISPATCH",
            "page": 1
        }),
    )
    .await
    .unwrap();
    let marker_id = added["result"]["id"].as_str().unwrap().to_owned();

    let err = commit(
        &db.state,
        &clerk,
        "vendor.marker_add",
        json!({
            "vendor_id": v2,
            "document_id": doc,
            "quote": "northwind waste dispatch",
            "page": 1
        }),
    )
    .await
    .unwrap_err();
    assert!(
        matches!(err, CommandError::Conflict(ref s) if s.contains("Northwind Dumpsters")),
        "{err:?}"
    );

    // Agent is also refused on vendor.marker_retire.
    let err = commit(
        &db.state,
        &bot,
        "vendor.marker_retire",
        json!({ "marker_id": marker_id, "reason": "nope" }),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, CommandError::PersonOnly(_)), "{err:?}");

    // RLS: another org cannot see or retire this marker, and can use the same key.
    let other_org = db.add_org().await;
    let other_clerk = payvy_server::Actor::administrator(other_org, "other-clerk");
    let other_list = commit(&db.state, &other_clerk, "vendor.marker_list", json!({}))
        .await
        .unwrap();
    assert_eq!(other_list["result"]["markers"], json!([]));
    let err = commit(
        &db.state,
        &other_clerk,
        "vendor.marker_retire",
        json!({ "marker_id": marker_id, "reason": "cross-org" }),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, CommandError::NotFound(_)), "{err:?}");

    let other_vendor = vendor(&db.state, &other_clerk, "Other Northwind").await;
    let other_doc = upload_pdf(
        &db,
        &other_clerk,
        "other-nw.pdf",
        &["NORTHWIND WASTE DISPATCH", "Invoice #: X-1"],
    )
    .await;
    commit(
        &db.state,
        &other_clerk,
        "vendor.marker_add",
        json!({
            "vendor_id": other_vendor,
            "document_id": other_doc,
            "quote": "NORTHWIND WASTE DISPATCH",
            "page": 1
        }),
    )
    .await
    .unwrap();

    // Agent cannot use remember_marker on bill.create either.
    let err = commit(
        &db.state,
        &bot,
        "bill.create",
        json!({
            "vendor_id": v1,
            "document_id": doc,
            "invoice_number": "G-1",
            "invoice_date": "2027-01-12",
            "amount_cents": 1000,
            "remember_marker": { "quote": "NORTHWIND WASTE DISPATCH", "page": 1 }
        }),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, CommandError::Invalid(_)), "{err:?}");

    db.drop().await;
}

#[tokio::test]
async fn marker_conflicts_with_other_marker_or_account_return_no_match() {
    let Some(db) = TestDb::with_storage().await else {
        return;
    };
    let clerk = person("clerk");
    let v1 = vendor(&db.state, &clerk, "Northwind Dumpsters").await;
    let v2 = vendor(&db.state, &clerk, "Desert Hauling").await;
    commit(
        &db.state,
        &clerk,
        "vendor.add_account",
        json!({ "vendor_id": v2, "account_number": "DH-9001" }),
    )
    .await
    .unwrap();

    let doc_seed = upload_pdf(
        &db,
        &clerk,
        "seed.pdf",
        &["NORTHWIND WASTE DISPATCH", "DESERT HAULING DEPOT"],
    )
    .await;
    commit(
        &db.state,
        &clerk,
        "vendor.marker_add",
        json!({
            "vendor_id": v1,
            "document_id": doc_seed,
            "quote": "NORTHWIND WASTE DISPATCH",
            "page": 1
        }),
    )
    .await
    .unwrap();

    // Marker for v1 + account number for v2 -> conflict -> no_match naming both.
    let doc_acct_conflict = upload_pdf(
        &db,
        &clerk,
        "acct-conflict.pdf",
        &[
            "NORTHWIND WASTE DISPATCH",
            "Account: DH-9001",
            "Invoice #: C-1",
        ],
    )
    .await;
    let read_acct = submit_invoice(&db, &doc_acct_conflict, None, Some("DH-9001"), "C-1").await;
    assert_eq!(
        read_acct["extraction"]["vendor_match"]["result"],
        "no_match"
    );
    let vendor_check = read_acct["extraction"]["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["check"] == "vendor")
        .unwrap();
    assert_eq!(vendor_check["ok"], false);
    let detail = vendor_check["detail"].as_str().unwrap();
    assert!(detail.contains("Desert Hauling"), "{detail}");
    assert!(detail.contains("Northwind Dumpsters"), "{detail}");

    // Add marker for v2 as well; a document containing both markers -> no_match naming both.
    commit(
        &db.state,
        &clerk,
        "vendor.marker_add",
        json!({
            "vendor_id": v2,
            "document_id": doc_seed,
            "quote": "DESERT HAULING DEPOT",
            "page": 1
        }),
    )
    .await
    .unwrap();
    let doc_two_markers = upload_pdf(
        &db,
        &clerk,
        "two-markers.pdf",
        &[
            "NORTHWIND WASTE DISPATCH",
            "DESERT HAULING DEPOT",
            "Invoice #: C-2",
        ],
    )
    .await;
    let read_two = submit_invoice(&db, &doc_two_markers, None, None, "C-2").await;
    assert_eq!(read_two["extraction"]["vendor_match"]["result"], "no_match");
    let vendor_check = read_two["extraction"]["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["check"] == "vendor")
        .unwrap();
    let detail = vendor_check["detail"].as_str().unwrap();
    assert!(detail.contains("Northwind Dumpsters"), "{detail}");
    assert!(detail.contains("Desert Hauling"), "{detail}");

    db.drop().await;
}
