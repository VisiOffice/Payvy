//! Capture the visible file/page mapping under the arrangement lock. Storage,
//! OCR and the provider run after the caller releases the business locks.
use super::{CommandError, Cx};
use payvy_domain::{
    documents::{self, Kind},
    invoice_evidence::SourcePage,
};
use payvy_store::{self as store, Arrangement, Document};
use serde::Serialize;
use serde_json::{Value, json};
use uuid::Uuid;

#[derive(Serialize)]
struct ReadPage {
    page: u32,
    document_id: Uuid,
    source_page: u32,
    rotation: u16,
}

pub(super) struct ReadingFiles {
    files: Vec<Document>,
    // Ordinary single-file views keep the reader's existing original-page prompt.
    manifest: Option<Vec<ReadPage>>,
}

impl ReadingFiles {
    pub async fn capture(
        cx: &mut Cx<'_>,
        doc: &Document,
        arrangement: Option<&Arrangement>,
    ) -> Result<Self, CommandError> {
        let Some(arrangement) = arrangement.filter(|a| a.pages.iter().any(|p| p.source.is_some()))
        else {
            return Ok(Self {
                files: vec![doc.clone()],
                manifest: None,
            });
        };
        let pages: Vec<_> = arrangement
            .pages
            .iter()
            .filter(|p| !p.hidden)
            .map(|p| ReadPage {
                page: p.page,
                document_id: p.source.map_or(doc.id, |s| s.document_id),
                source_page: p.source.map_or(p.page, |s| s.page),
                rotation: p.rotation,
            })
            .collect();
        let mut ids: Vec<_> = pages.iter().map(|p| p.document_id).collect();
        ids.sort_unstable();
        ids.dedup();
        let files = store::page_sources(&mut cx.tx, &ids).await?;
        if files.is_empty() || files.len() != ids.len() {
            return Err(anyhow::anyhow!("Missing original file for a merged reading").into());
        }
        Ok(Self {
            files,
            manifest: Some(pages),
        })
    }

    pub async fn fetch(
        &self,
        storage: &payvy_storage::Storage,
    ) -> Result<Vec<(Vec<u8>, Kind)>, String> {
        if self.manifest.is_some()
            && self.files.iter().map(|f| f.size_bytes).sum::<i64>()
                > (payvy_extract::MAX_ENCODED / 4 * 3) as i64
        {
            return Err("The files together are too large for an automatic reading".into());
        }
        let mut files = Vec::new();
        for doc in &self.files {
            let bytes = storage
                .get(&doc.storage_key)
                .await
                .map_err(|e| format!("couldn't fetch the file: {e:#}"))?;
            let kind = documents::check(&bytes).map_err(|e| e.to_string())?;
            files.push((bytes, kind));
        }
        Ok(files)
    }

    pub fn manifest(&self) -> Option<String> {
        let pages = self.manifest.as_ref()?;
        let file_numbers: std::collections::HashMap<_, _> = self
            .files
            .iter()
            .enumerate()
            .map(|(i, f)| (f.id, i + 1))
            .collect();
        let lines = pages
            .iter()
            .map(|p| {
                format!(
                    "Page {} = file {} page {}, rotated {} degrees clockwise",
                    p.page, file_numbers[&p.document_id], p.source_page, p.rotation
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        Some(format!(
            "Read these pages as one document in the listed order. Files are numbered in attachment order, starting at 1. Ignore every unlisted page. Report the page numbers to the left of '=' for all classifications, evidence and invoice groups.\n{lines}"
        ))
    }

    pub async fn source_text(
        &self,
        files: &[(Vec<u8>, Kind)],
        selected: &[u32],
    ) -> Vec<SourcePage> {
        let Some(pages) = &self.manifest else {
            let (bytes, kind) = &files[0];
            return crate::source_text::read(bytes, *kind, selected).await;
        };
        let mut out = Vec::new();
        for (doc, (bytes, kind)) in self.files.iter().zip(files) {
            let relevant: Vec<_> = pages.iter().filter(|p| p.document_id == doc.id).collect();
            let physical: Vec<_> = relevant.iter().map(|p| p.source_page).collect();
            let text = crate::source_text::read(bytes, *kind, &physical).await;
            out.extend(text.into_iter().zip(relevant).map(|(mut t, p)| {
                t.page = p.page;
                t
            }));
        }
        out
    }

    pub fn provenance(&self) -> Option<Value> {
        Some(
            json!({"files":self.files.iter().map(|f|json!({"document_id":f.id,"sha256":f.sha256})).collect::<Vec<_>>(),
                    "pages":self.manifest.as_ref()?}),
        )
    }
}
