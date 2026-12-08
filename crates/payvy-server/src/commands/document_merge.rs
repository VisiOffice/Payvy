//! A merge appends pages in a new arrangement. Its two immutable snapshots
//! preserve the correspondence between the receiver's page IDs and the donor's.
use super::{CommandError, Cx, documents};
use payvy_domain::pages::{self, PageRef, PageSource};
use payvy_store::{self as store, Arrangement, Document};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Merge {
    document_id: Uuid,
    expected_version: i32,
    other_document_id: Uuid,
    other_expected_version: i32,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Unmerge {
    document_id: Uuid,
}

fn inbox(doc: &Document) -> Result<(), CommandError> {
    if doc.status != "inbox" || doc.bill_id.is_some() {
        return Err(CommandError::Conflict(format!(
            "{} is {}, so its pages cannot be merged or returned. The document must be in the inbox.",
            doc.filename, doc.status
        )));
    }
    Ok(())
}

async fn locked_pair(
    cx: &mut Cx<'_>,
    a: Uuid,
    b: Uuid,
) -> Result<(Document, Document), CommandError> {
    let first = store::get_document(&mut cx.tx, a.min(b))
        .await?
        .ok_or(CommandError::NotFound("document"))?;
    let second = store::get_document(&mut cx.tx, a.max(b))
        .await?
        .ok_or(CommandError::NotFound("document"))?;
    Ok(if a < b {
        (first, second)
    } else {
        (second, first)
    })
}

async fn versioned_pages(
    cx: &mut Cx<'_>,
    doc: &Document,
    expected: i32,
) -> Result<(Vec<PageRef>, u32), CommandError> {
    inbox(doc)?;
    let rows = store::document_arrangements(&mut cx.tx, doc.id).await?;
    let current = rows.first();
    let version = current.map_or(0, |a| a.version);
    if version != expected {
        return Err(CommandError::Conflict(format!(
            "{} is at version {version}, not {expected}. Get the document again.",
            doc.filename
        )));
    }
    let count = documents::page_count(cx, doc).await?.ok_or_else(|| {
        CommandError::Conflict(format!("The pages of {} cannot be counted", doc.filename))
    })?;
    // Never reuse a page ID from an earlier reading, even after undo and another merge.
    let highest = rows
        .iter()
        .flat_map(|a| &a.pages)
        .map(|p| p.page)
        .max()
        .unwrap_or(0)
        .max(count);
    Ok((
        documents::arranged(current, Some(count)).unwrap_or_default(),
        highest,
    ))
}

async fn save(
    cx: &mut Cx<'_>,
    doc: Uuid,
    version: i32,
    pages: &[PageRef],
) -> Result<(), CommandError> {
    store::insert_arrangement(
        &mut cx.tx,
        cx.org,
        doc,
        version,
        pages,
        cx.now,
        &cx.actor.name,
    )
    .await?;
    Ok(())
}

pub async fn merge(cx: &mut Cx<'_>, input: Merge) -> Result<Value, CommandError> {
    if input.document_id == input.other_document_id {
        return Err(CommandError::Invalid(
            "Choose two different documents".into(),
        ));
    }
    let (doc, other) = locked_pair(cx, input.document_id, input.other_document_id).await?;
    let (mut own, mut next) = versioned_pages(cx, &doc, input.expected_version).await?;
    let (incoming, _) = versioned_pages(cx, &other, input.other_expected_version).await?;
    let numbers: Vec<_> = incoming.iter().map(|p| p.page).collect();
    let summary = format!(
        "merged {} of {} after page {}",
        pages::describe_pages(&numbers),
        other.filename,
        own.len()
    );
    let donor_restored = super::extract::pages_restored_by_person(cx, other.id).await?;
    let donor_history = store::list_events(&mut cx.tx, Some(other.id), 200).await?;
    let mut rule_hidden = documents::rule_hidden_pages(Some(&incoming), &donor_history);
    let mut restored_pages = Vec::new();
    let mut imported_ids = std::collections::HashMap::new();
    for p in incoming {
        next = next
            .checked_add(1)
            .ok_or_else(|| CommandError::Invalid("Too many pages".into()))?;
        if donor_restored.contains(&p.page) {
            restored_pages.push(next);
        }
        imported_ids.insert(p.page, next);
        own.push(PageRef {
            page: next,
            source: p.source.or(Some(PageSource {
                document_id: other.id,
                page: p.page,
            })),
            ..p
        });
    }
    let version = input.expected_version + 1;
    save(cx, doc.id, version, &own).await?;
    save(cx, other.id, input.other_expected_version + 1, &[]).await?;
    store::set_merged_into(&mut cx.tx, other.id, Some((doc.id, version))).await?;
    let payload = json!({"document_id":doc.id,"other_document_id":other.id,"version":version,"other_version":input.other_expected_version+1,"summary":summary});
    let mut receiver_event = payload.clone();
    receiver_event["restored_pages"] = json!(restored_pages);
    for entry in &mut rule_hidden {
        if let Some(id) = entry["page"].as_u64().and_then(|id| u32::try_from(id).ok()) {
            entry["page"] = json!(imported_ids[&id]);
        }
    }
    receiver_event["rule_hidden"] = json!(rule_hidden);
    cx.emit("document.merged", doc.id, receiver_event).await?;
    cx.emit("document.merged", other.id, payload).await?;
    documents::detail(cx, doc).await
}

/// Imported IDs are the suffix in the version made by merge. Split-off
/// imported pages must come back before undo can return the complete file.
fn merge_snapshot(
    versions: &[Arrangement],
    merge_version: i32,
    original_count: Option<u32>,
) -> anyhow::Result<(&[PageRef], &[PageRef])> {
    let joined = versions
        .iter()
        .find(|a| a.version == merge_version)
        .ok_or_else(|| anyhow::anyhow!("Missing arrangement for merge version {merge_version}"))?;
    let own_count = match versions.iter().find(|a| a.version == merge_version - 1) {
        Some(previous) => previous.pages.len(),
        None => {
            original_count.ok_or_else(|| anyhow::anyhow!("Missing original page count"))? as usize
        }
    };
    joined
        .pages
        .split_at_checked(own_count)
        .ok_or_else(|| anyhow::anyhow!("Merge version {merge_version} lost pages"))
}

fn all_imports_present(current: &[PageRef], imported: &[PageRef]) -> bool {
    let present: std::collections::HashSet<_> = current.iter().map(|p| p.page).collect();
    imported.iter().all(|p| present.contains(&p.page))
}

pub(super) async fn can_undo(
    cx: &mut Cx<'_>,
    doc: &Document,
    versions: &[Arrangement],
    count: Option<u32>,
) -> Result<bool, CommandError> {
    if doc.status != "inbox" {
        return Ok(false);
    }
    let Some((_, v)) = store::last_merge(&mut cx.tx, doc.id).await? else {
        return Ok(false);
    };
    let (_, imported) = merge_snapshot(versions, v, count)?;
    Ok(all_imports_present(&versions[0].pages, imported))
}

pub async fn unmerge(cx: &mut Cx<'_>, input: Unmerge) -> Result<Value, CommandError> {
    let (other_id, v) = store::last_merge(&mut cx.tx, input.document_id)
        .await?
        .ok_or_else(|| CommandError::Conflict("This document has no merge to undo".into()))?;
    let (doc, other) = locked_pair(cx, input.document_id, other_id).await?;
    inbox(&doc)?;
    if store::last_merge(&mut cx.tx, doc.id).await? != Some((other_id, v)) {
        return Err(CommandError::Conflict(
            "The latest merge changed. Get the document again.".into(),
        ));
    }
    let versions = store::document_arrangements(&mut cx.tx, doc.id).await?;
    let (own_before, added) = merge_snapshot(&versions, v, documents::page_count(cx, &doc).await?)?;
    let current = &versions[0];
    if !all_imports_present(&current.pages, added) {
        return Err(CommandError::Conflict(
            "Return the split-off pages before undoing this merge".into(),
        ));
    }
    let ids: std::collections::HashSet<_> = added.iter().map(|p| p.page).collect();
    let mut remaining: Vec<_> = current
        .pages
        .iter()
        .filter(|p| !ids.contains(&p.page))
        .copied()
        .collect();
    // If the only visible pages were the donor's, recover the receiver's prior
    // visibility. If its visible pages were split off, use the normal split state.
    if remaining.iter().all(|p| p.hidden) {
        let visible: std::collections::HashSet<_> = own_before
            .iter()
            .filter(|p| !p.hidden)
            .map(|p| p.page)
            .collect();
        for p in &mut remaining {
            p.hidden = !visible.contains(&p.page);
        }
    }
    let prior = store::document_arrangements(&mut cx.tx, other.id).await?;
    let back = documents::arranged(prior.get(1), documents::page_count(cx, &other).await?)
        .ok_or_else(|| anyhow::anyhow!("Missing pre-merge pages"))?;
    save(cx, doc.id, current.version + 1, &remaining).await?;
    save(cx, other.id, prior[0].version + 1, &back).await?;
    store::set_merged_into(&mut cx.tx, other.id, None).await?;
    let mut doc = doc;
    if remaining.iter().all(|p| p.hidden) {
        store::set_split(&mut cx.tx, doc.id, true).await?;
        doc.status = "split".into();
    }
    let event = json!({"document_id":doc.id,"other_document_id":other.id,"summary":format!("returned the merged pages to {}",other.filename)});
    cx.emit("document.unmerged", doc.id, event.clone()).await?;
    cx.emit("document.unmerged", other.id, event).await?;
    documents::detail(cx, doc).await
}
