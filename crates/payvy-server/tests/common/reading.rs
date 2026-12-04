use super::TestDb;
use payvy_store::{self as store, DEFAULT_ORG, ExtractionRead, NewExtraction};
use serde_json::{Value, json};
use uuid::Uuid;

/// Attaches a document row and a stored extraction directly to an existing bill,
/// simulating a bill created before hints were copied (or whose reading ran later).
pub async fn attach_reading(db: &TestDb, bill_id: &str, draft: Value, source_pages: Value) -> Uuid {
    let now = *db.clock.lock().unwrap();
    let bill_uuid = Uuid::parse_str(bill_id).unwrap();
    let mut tx = db.state.store.begin(DEFAULT_ORG).await.unwrap();
    let doc_id = Uuid::new_v4();
    let hash = format!("hash-{doc_id}");
    sqlx::query(
        "INSERT INTO documents (id, org_id, sha256, content_type, size_bytes, filename, storage_key, source, status, bill_id, received_at, created_by, page_count) \
         VALUES ($1, $2, $3, 'application/pdf', 100, 'invoice.pdf', $3, 'upload', 'filed', $4, $5, 'robert', 1)",
    )
    .bind(doc_id)
    .bind(DEFAULT_ORG)
    .bind(&hash)
    .bind(bill_uuid)
    .bind(now)
    .execute(&mut *tx)
    .await
    .unwrap();
    let ex = store::insert_extraction(
        &mut tx,
        DEFAULT_ORG,
        &NewExtraction {
            document_id: doc_id,
            provider: "fake",
            model: "fake-model",
            outcome: Ok(ExtractionRead {
                answer: &draft,
                draft: &draft,
                checks: &json!([]),
                vendor_match: &json!({}),
                invoices: None,
                page_kinds: None,
            }),
            created_at: now,
            created_by: "reader",
            arrangement_version: 0,
        },
    )
    .await
    .unwrap();
    sqlx::query("UPDATE extractions SET analysis = $2 WHERE id = $1")
        .bind(ex.id)
        .bind(json!({ "source_pages": source_pages }))
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    doc_id
}
