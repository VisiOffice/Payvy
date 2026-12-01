//! Server tests for the carried-balance notice derived on read from stored
//! readings (both on the draft and on the created bill), including RLS
//! isolation across organizations.

use payvy_server::Actor;
use payvy_store::{self as store, NewDocument};
use serde_json::{Value, json};
use uuid::Uuid;

mod common;
use common::{TestDb, agent, commit, person, vendor};

async fn document(db: &TestDb, org: Uuid, filename: &str) -> String {
    let now = *db.clock.lock().unwrap();
    let mut tx = db.state.store.begin(org).await.unwrap();
    let sha = Uuid::new_v4().simple().to_string();
    let doc = store::insert_document(
        &mut tx,
        org,
        &NewDocument {
            sha256: &sha,
            content_type: "application/pdf",
            size_bytes: 64,
            filename,
            storage_key: &format!("{org}/{sha}.pdf"),
            source: "upload",
            email_id: None,
            received_at: now,
            created_by: "robert",
            page_count: Some(1),
        },
    )
    .await
    .unwrap()
    .unwrap();
    tx.commit().await.unwrap();
    doc.id.to_string()
}

fn carried_reading(
    invoice_number: &str,
    invoice_date: &str,
    previous_balance: Option<&str>,
    payments_received: Option<&str>,
    total: &str,
    amount_due: Option<&str>,
) -> Value {
    json!({
        "kind": "invoice",
        "vendor_name": "Acme Supply",
        "vendor_email": "ar@acmesupply.example",
        "vendor_address": "400 Industrial Way, Mesa, AZ 85201",
        "account_number": "A-7781",
        "invoice_number": invoice_number,
        "invoice_date": invoice_date,
        "due_date": "2026-12-31",
        "terms": "Net 30",
        "currency": "USD",
        "po_number": null,
        "service_address": null,
        "subtotal": null,
        "tax": null,
        "total": total,
        "previous_balance": previous_balance,
        "payments_received": payments_received,
        "amount_due": amount_due,
        "lines": [{ "description": "Monthly service", "amount": total }],
        "notes": null,
        "invoices": []
    })
}

#[tokio::test]
async fn carried_balance_notice_explained_by_one_open_bill_on_draft_and_bill() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let robert = person("robert");
    let ap = agent("ap-reader");
    let v = vendor(&db.state, &robert, "Acme Supply").await;
    let earlier = commit(
        &db.state,
        &robert,
        "bill.create",
        json!({
            "vendor_id": v,
            "invoice_number": "189900",
            "invoice_date": "2026-11-01",
            "amount_cents": 11_109
        }),
    )
    .await
    .unwrap();
    assert!(earlier["result"]["bill"]["id"].is_string());

    let doc = document(&db, store::DEFAULT_ORG, "acme-190412.pdf").await;
    let submitted = commit(
        &db.state,
        &ap,
        "document.submit_reading",
        json!({
            "document_id": doc,
            "reading": carried_reading("190412", "2026-12-01", Some("$111.09"), None, "$111.09", Some("$222.18")),
            "model": "test"
        }),
    )
    .await
    .unwrap();
    let res = &submitted["result"];
    assert_eq!(res["ready"], true, "{res:#}");
    assert_eq!(res["bill_input"]["amount_cents"], 11_109);
    assert_eq!(res["carried_balance"]["explained"], true);
    assert_eq!(
        res["carried_balance"]["detail"],
        "The $111.09 carried forward is bill 189900"
    );

    // Creating the bill from the draft preserves the notice on bill.get,
    // derived on read from the stored reading (and never counting the bill itself).
    let created = commit(&db.state, &robert, "bill.create", res["bill_input"].clone())
        .await
        .unwrap();
    let bill_id = created["result"]["bill"]["id"].as_str().unwrap();
    let fetched = commit(
        &db.state,
        &robert,
        "bill.get",
        json!({ "bill_id": bill_id }),
    )
    .await
    .unwrap();
    assert_eq!(fetched["result"]["bill"]["amount_cents"], 11_109);
    assert_eq!(fetched["result"]["carried_balance"]["explained"], true);
    assert_eq!(
        fetched["result"]["carried_balance"]["detail"],
        "The $111.09 carried forward is bill 189900"
    );

    db.drop().await;
}

#[tokio::test]
async fn carried_balance_notice_flags_unexplained_balance() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let robert = person("robert");
    let ap = agent("ap-reader");
    let v = vendor(&db.state, &robert, "Acme Supply").await;
    commit(
        &db.state,
        &robert,
        "bill.create",
        json!({
            "vendor_id": v,
            "invoice_number": "189900",
            "invoice_date": "2026-11-01",
            "amount_cents": 11_109
        }),
    )
    .await
    .unwrap();

    let doc = document(&db, store::DEFAULT_ORG, "acme-190413.pdf").await;
    let submitted = commit(
        &db.state,
        &ap,
        "document.submit_reading",
        json!({
            "document_id": doc,
            "reading": carried_reading("190413", "2026-12-01", Some("$333.27"), None, "$111.09", Some("$444.36")),
            "model": "test"
        }),
    )
    .await
    .unwrap();
    let res = &submitted["result"];
    assert_eq!(res["ready"], true, "{res:#}");
    assert_eq!(res["carried_balance"]["explained"], false);
    assert_eq!(res["carried_balance"]["carried_cents"], 33_327);
    assert_eq!(res["carried_balance"]["open_before_cents"], 11_109);
    assert_eq!(
        res["carried_balance"]["detail"],
        "This invoice carries $333.27 from earlier invoices; Payvy has $111.09 open for this vendor before this date."
    );

    db.drop().await;
}

#[tokio::test]
async fn carried_balance_notice_is_absent_when_nothing_is_carried() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let robert = person("robert");
    let ap = agent("ap-reader");
    let _v = vendor(&db.state, &robert, "Acme Supply").await;

    let doc = document(&db, store::DEFAULT_ORG, "acme-191005.pdf").await;
    let submitted = commit(
        &db.state,
        &ap,
        "document.submit_reading",
        json!({
            "document_id": doc,
            "reading": carried_reading("191005", "2026-12-01", Some("$444.36"), Some("444.36-"), "$111.09", Some("$111.09")),
            "model": "test"
        }),
    )
    .await
    .unwrap();
    let res = &submitted["result"];
    assert_eq!(res["ready"], true, "{res:#}");
    assert_eq!(res["carried_balance"], Value::Null);

    db.drop().await;
}

#[tokio::test]
async fn carried_balance_notice_never_counts_another_companys_bills() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let robert = person("robert");
    let ap = agent("ap-reader");
    let _v = vendor(&db.state, &robert, "Acme Supply").await;

    // A second company has an open $111.09 bill for its own Acme Supply before this date.
    let other_org = db.add_org().await;
    let other_admin = Actor::administrator(other_org, "other");
    let other_vendor = vendor(&db.state, &other_admin, "Acme Supply").await;
    commit(
        &db.state,
        &other_admin,
        "bill.create",
        json!({
            "vendor_id": other_vendor,
            "invoice_number": "OTHER-1",
            "invoice_date": "2026-11-01",
            "amount_cents": 11_109
        }),
    )
    .await
    .unwrap();

    let doc = document(&db, store::DEFAULT_ORG, "acme-190412.pdf").await;
    let submitted = commit(
        &db.state,
        &ap,
        "document.submit_reading",
        json!({
            "document_id": doc,
            "reading": carried_reading("190412", "2026-12-01", Some("$111.09"), None, "$111.09", Some("$222.18")),
            "model": "test"
        }),
    )
    .await
    .unwrap();
    let res = &submitted["result"];
    assert_eq!(res["carried_balance"]["explained"], false);
    assert_eq!(res["carried_balance"]["open_before_cents"], 0);
    assert_eq!(
        res["carried_balance"]["detail"],
        "This invoice carries $111.09 from earlier invoices; Payvy has $0.00 open for this vendor before this date."
    );

    db.drop().await;
}

#[tokio::test]
async fn bill_whose_document_reading_is_of_a_different_invoice_shows_no_notice() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let robert = person("robert");
    let ap = agent("ap-reader");
    let v = vendor(&db.state, &robert, "Acme Supply").await;
    commit(
        &db.state,
        &robert,
        "bill.create",
        json!({
            "vendor_id": v,
            "invoice_number": "189900",
            "invoice_date": "2026-11-01",
            "amount_cents": 11_109
        }),
    )
    .await
    .unwrap();

    // Document has a reading of invoice 190412 ($111.09 with $111.09 carried),
    // but the bill linked to it is for a different invoice (190499).
    let doc = document(&db, store::DEFAULT_ORG, "acme-bundle.pdf").await;
    commit(
        &db.state,
        &ap,
        "document.submit_reading",
        json!({
            "document_id": doc,
            "reading": carried_reading("190412", "2026-12-01", Some("$111.09"), None, "$111.09", Some("$222.18")),
            "model": "test"
        }),
    )
    .await
    .unwrap();

    let created = commit(
        &db.state,
        &robert,
        "bill.create",
        json!({
            "vendor_id": v,
            "invoice_number": "190499",
            "invoice_date": "2026-12-01",
            "amount_cents": 11_109,
            "document_id": doc
        }),
    )
    .await
    .unwrap();
    let bill_id = created["result"]["bill"]["id"].as_str().unwrap();
    let fetched = commit(
        &db.state,
        &robert,
        "bill.get",
        json!({ "bill_id": bill_id }),
    )
    .await
    .unwrap();
    assert_eq!(fetched["result"]["carried_balance"], Value::Null);

    db.drop().await;
}
