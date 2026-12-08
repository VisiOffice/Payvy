use super::Tx;
use chrono::{DateTime, Utc};
use serde_json::Value;
use uuid::Uuid;

pub async fn list(tx: &mut Tx, bill: Uuid) -> anyhow::Result<Vec<Value>> {
    Ok(sqlx::query_scalar("SELECT jsonb_build_object(
        'document_id', d.id, 'filename', d.filename, 'page_count',
        COALESCE((SELECT jsonb_array_length(a.pages) FROM document_arrangements a
                  WHERE a.document_id = d.id ORDER BY version DESC LIMIT 1), NULLIF(d.page_count,0)),
        'added_by', s.added_by, 'added_at', s.added_at, 'note', s.note)
        FROM bill_supporting_documents s JOIN documents d ON d.id = s.document_id
        WHERE s.bill_id = $1 AND s.removed_at IS NULL ORDER BY s.id")
        .bind(bill).fetch_all(&mut **tx).await?)
}

pub async fn bill_for(tx: &mut Tx, document: Uuid) -> anyhow::Result<Option<Uuid>> {
    Ok(sqlx::query_scalar(
        "SELECT bill_id FROM bill_supporting_documents
        WHERE document_id = $1 AND removed_at IS NULL",
    )
    .bind(document)
    .fetch_optional(&mut **tx)
    .await?)
}

/// The caller holds both row locks, including the bill lock that serializes hash checks.
pub async fn attach(
    tx: &mut Tx,
    org: Uuid,
    bill: Uuid,
    doc: &super::Document,
    by: &str,
    at: DateTime<Utc>,
    note: Option<&str>,
) -> anyhow::Result<bool> {
    let inserted = sqlx::query(
        "INSERT INTO bill_supporting_documents
        (org_id,bill_id,document_id,added_by,added_at,note)
        SELECT $1,$2,$3,$4,$5,$6 WHERE NOT EXISTS (
            SELECT 1 FROM bill_supporting_documents s JOIN documents d ON d.id = s.document_id
            WHERE s.bill_id = $2 AND s.removed_at IS NULL AND d.sha256 = $7)",
    )
    .bind(org)
    .bind(bill)
    .bind(doc.id)
    .bind(by)
    .bind(at)
    .bind(note)
    .bind(&doc.sha256)
    .execute(&mut **tx)
    .await?
    .rows_affected();
    if inserted == 1 {
        sqlx::query("UPDATE documents SET status = 'supporting' WHERE id = $1")
            .bind(doc.id)
            .execute(&mut **tx)
            .await?;
    }
    Ok(inserted == 1)
}

pub async fn detach(
    tx: &mut Tx,
    bill: Uuid,
    document: Uuid,
    by: &str,
    at: DateTime<Utc>,
) -> anyhow::Result<bool> {
    let removed = sqlx::query(
        "UPDATE bill_supporting_documents SET removed_by = $3, removed_at = $4
        WHERE bill_id = $1 AND document_id = $2 AND removed_at IS NULL",
    )
    .bind(bill)
    .bind(document)
    .bind(by)
    .bind(at)
    .execute(&mut **tx)
    .await?
    .rows_affected();
    if removed == 1 {
        sqlx::query("UPDATE documents SET status = 'inbox' WHERE id = $1")
            .bind(document)
            .execute(&mut **tx)
            .await?;
    }
    Ok(removed == 1)
}
