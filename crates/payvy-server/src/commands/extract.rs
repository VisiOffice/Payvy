//! Reading a bill from an inbox document. The model only reads; everything
//! it says is checked here (`payvy_domain::extraction`), matched against the
//! vendors on file, and kept as a draft. Nothing becomes a bill until a
//! person or agent calls `bill.create`, quoting the extraction.

use payvy_domain::bills::invoice_key;
use payvy_domain::extraction::{self as rules, Check, Draft, VendorMatch};
use payvy_domain::invoice_evidence as evidence;
use payvy_domain::portal_upload;
use payvy_store::{self as store, ActorKind, Extraction, ExtractionRead, NewExtraction};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::{CommandError, Cx};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Extract {
    document_id: Uuid,
    #[serde(default)]
    again: bool,
}

pub async fn extract(cx: &mut Cx<'_>, input: Extract) -> Result<Value, CommandError> {
    // Before anything else: on a plan without the built-in reader, Payvy
    // makes no model calls for this company, retries and split parts included.
    cx.require(crate::entitlements::Need::Reader).await?;
    let extractor = cx.reader().await?;
    let storage = cx.storage()?;
    store::lock_invoice_settings(&mut cx.tx, cx.org).await?;
    let doc = store::get_document(&mut cx.tx, input.document_id)
        .await?
        .ok_or(CommandError::NotFound("document"))?;
    if doc.status != "inbox" {
        return Err(CommandError::Conflict(format!(
            "this document is {}, not in the inbox",
            doc.status
        )));
    }
    let previous = store::document_extractions(&mut cx.tx, doc.id).await?;
    if !input.again
        && let Some(done) = previous.iter().find(|e| e.status == "read")
    {
        return Err(CommandError::Conflict(format!(
            "this document was already read by {} (extraction {}); pass again: true to read it once more",
            done.model, done.id
        )));
    }
    let provider = extractor.label();
    // The model reads the original file, told which of its pages are this
    // document's when that isn't all of them (docs/document-pages.md). The
    // reading records the arrangement it was made under, so a later change
    // marks it out of date.
    let arrangement = super::documents::current_arrangement(cx, doc.id).await?;
    let arrangement_version = arrangement.as_ref().map_or(0, |a| a.version);
    let originals =
        super::reading_files::ReadingFiles::capture(cx, &doc, arrangement.as_ref()).await?;
    let (doc_pages, hint) = super::documents::pages_to_read(cx, &doc).await?;
    let selected_pages: Vec<u32> = hint.clone().unwrap_or_else(|| doc_pages.clone());
    if cx.preview {
        // Reading costs money and takes a while, so a preview says what
        // would happen instead.
        return Ok(
            json!({ "would_read": doc.id, "provider": provider, "model": extractor.model() }),
        );
    }

    let read_token = Uuid::new_v4();
    if !store::claim_extraction_read(&mut cx.tx, doc.id, read_token, cx.now).await? {
        return Err(CommandError::Conflict("This document is already being read. If the reader stopped unexpectedly, retry after ten minutes.".into()));
    }
    cx.extraction_claim = Some((doc.id, read_token));
    let v2 = store::extraction_v2_enabled(&mut cx.tx).await?
        || store::extraction_v2_enrolled(&mut cx.tx, doc.id).await?;
    if v2 && store::enroll_extraction_v2(&mut cx.tx, doc.id).await? {
        cx.emit(
            "document.extraction_v2_enrolled",
            doc.id,
            json!({"schema_version":2}),
        )
        .await?;
    }
    let started_at = (cx.clock)();
    let timer = std::time::Instant::now();
    // Release document/business locks before the provider or local OCR runs.
    // The new transaction has no business locks. Re-authorize and re-read below.
    let next = cx.store.begin(cx.org).await?;
    let previous = std::mem::replace(&mut cx.tx, next);
    previous.commit().await.map_err(anyhow::Error::from)?;
    let mut source_pages = Vec::new();
    let mut vendor_reference_page = None;
    let actor_kind = cx.actor.kind;
    let read: Result<_, String> = async {
        if v2 && (selected_pages.is_empty() || selected_pages.len() > 24) {
            return Err(
                "Extraction v2 supports at most 24 selected pages. Split only at verified invoice boundaries; keep a single longer invoice intact for manual review. Automatic page batching is not available yet.".into(),
            );
        }

        let files = originals.fetch(storage).await?;
        let (bytes, kind) = &files[0];
        let text_pages: Vec<u32> = if selected_pages.is_empty() {
            vec![1]
        } else {
            selected_pages.clone()
        };
        let text = || originals.source_text(&files, &text_pages);

        // Write a durable attempt row before calling the provider so usage and
        // cost survive parse/validation failures or downstream DB failures.
        let attempt_id = {
            let mut utx = cx
                .store
                .begin(cx.org)
                .await
                .map_err(|e| format!("couldn't record usage attempt: {e:#}"))?;
            let id = store::start_ai_usage_attempt(
                &mut utx,
                cx.org,
                &store::NewAiUsageAttempt {
                    document_id: doc.id,
                    actor_kind,
                    actor_name: &cx.actor.name,
                    provider: &provider,
                    requested_model: extractor.model(),
                    started_at: (cx.clock)(),
                },
            )
            .await
            .map_err(|e| format!("couldn't record usage attempt: {e:#}"))?;
            utx.commit()
                .await
                .map_err(|e| format!("couldn't record usage attempt: {e:#}"))?;
            id
        };

        let read = async {
            if let Some(manifest) = originals.manifest() {
                extractor.read_files_tracked(&files, &manifest, v2).await
            } else if v2 {
                extractor.read_pages_v2_tracked(bytes, *kind, &selected_pages).await
            } else {
                extractor.read_pages_tracked(bytes, *kind, hint.as_deref()).await
            }
        };
        let (attempt, pages) = tokio::join!(read, text());
        source_pages = pages;

        let err_msg = attempt.outcome.fixed_error_message();
        let priced_model = attempt
            .telemetry
            .actual_model
            .as_deref()
            .unwrap_or_else(|| extractor.model());
        let priced = payvy_domain::ai_usage::compute_cost_microcents(
            priced_model,
            &attempt.telemetry.usage,
        );
        let (pricing_version, cost_microcents) = match priced {
            Some((v, c)) => (Some(v), Some(c)),
            None => (None, None),
        };
        if let Ok(mut utx) = cx.store.begin(cx.org).await {
            if let Err(e) = store::complete_ai_usage_attempt(
                &mut utx,
                attempt_id,
                &store::CompleteAiUsageAttempt {
                    outcome: attempt.outcome.as_str(),
                    actual_model: attempt.telemetry.actual_model.as_deref(),
                    provider_request_id: attempt.telemetry.provider_request_id.as_deref(),
                    error: err_msg,
                    usage: attempt.telemetry.usage,
                    pricing_version,
                    cost_microcents,
                    completed_at: (cx.clock)(),
                },
            )
            .await
            {
                tracing::warn!(attempt = %attempt_id, "couldn't complete usage attempt: {e:#}");
            } else if let Err(e) = utx.commit().await {
                tracing::warn!(attempt = %attempt_id, "couldn't commit usage attempt: {e:#}");
            }
        }

        let out = attempt.result.map_err(|e| e.to_string())?;
        // The regular reader does not collect line evidence. If it identified a
        // location number, keep just its corroborating page for the site offer.
        if !v2
            && let Some(quote) = out.read.vendor_reference.as_deref().filter(|s| !s.trim().is_empty())
        {
            vendor_reference_page = source_pages
                .iter()
                .find(|p| evidence::quote_located(quote, Some(p.page), std::slice::from_ref(p)))
                .cloned();
        }
        Ok(out)
    }
    .await;

    cx.roles = crate::permissions::roles(&mut cx.tx, cx.actor).await?;
    if !cx.can("document.extract") {
        return Err(CommandError::Forbidden(
            "Document extraction permission changed while reading".into(),
        ));
    }
    let current = store::get_document(&mut cx.tx, doc.id)
        .await?
        .ok_or(CommandError::NotFound("document"))?;
    let current_version = super::documents::current_arrangement(cx, doc.id)
        .await?
        .map_or(0, |a| a.version);
    let current_read = store::extraction_read_is_current(&mut cx.tx, doc.id, read_token).await?;
    let stale =
        !current_read || current_version != arrangement_version || current.status != "inbox";
    store::finish_extraction_read(&mut cx.tx, doc.id, read_token).await?;
    let mut analysis = json!({"schema_version":if v2 {2}else{1},"prompt_version":if v2 {evidence::PROMPT_VERSION}else{rules::PROMPT_VERSION},
        "prompt_hash":hex::encode(Sha256::digest(if v2 {evidence::INSTRUCTIONS}else{rules::INSTRUCTIONS})),
        "schema_hash":hex::encode(Sha256::digest(serde_json::to_vec(&if v2 {rules::schema_v2()}else{rules::schema()}).unwrap())),
        "source_sha256":doc.sha256,"selected_pages":selected_pages,"arrangement_version":arrangement_version,
        "started_at":started_at,"completed_at":(cx.clock)(),"duration_ms":timer.elapsed().as_millis(),"stale":stale});
    if let Some(files) = originals.provenance() {
        analysis["source_files"] = files;
    }
    if let Some(page) = vendor_reference_page {
        analysis["vendor_reference_page"] = json!(page);
    }
    let mut found = Vec::new();
    struct RuleContext {
        read: rules::Read,
        checks: Vec<Check>,
        matched: VendorMatch<Uuid>,
        page_kinds: Vec<rules::PageClassification>,
    }
    let mut rule_ctx: Option<RuleContext> = None;
    let mut row = match read {
        Err(error) => {
            let row = store::insert_extraction(
                &mut cx.tx,
                cx.org,
                &NewExtraction {
                    document_id: doc.id,
                    provider: &provider,
                    model: extractor.model(),
                    outcome: Err(&error),
                    created_at: cx.now,
                    created_by: &cx.actor.name,
                    arrangement_version,
                },
            )
            .await?;
            cx.emit(
                "document.extraction_failed",
                doc.id,
                json!({ "document_id": doc.id, "extraction_id": row.id, "error": error }),
            )
            .await?;
            row
        }
        Ok(out) => {
            let mut extra = Vec::new();
            if stale {
                extra.push(Check{check:"stale_review".into(),ok:false,detail:"Pages or document status changed while reading; this result is history only. Read the current pages again.".into()});
            }
            if v2 {
                let coverage_ok = out.read.coverage.as_ref().is_some_and(|c| {
                    let mut actual = c.pages_read.clone();
                    actual.sort_unstable();
                    let mut expected = selected_pages.clone();
                    expected.sort_unstable();
                    c.complete && actual == expected
                });
                extra.push(Check {
                    check: "page_coverage_incomplete".into(),
                    ok: coverage_ok,
                    detail: if coverage_ok {
                        "Reader reports all selected pages inspected"
                    } else {
                        "Reader did not inspect every selected page completely; check missing pages"
                    }
                    .into(),
                });
                let rows: Vec<_> = out
                    .read
                    .lines
                    .iter()
                    .map(|l| {
                        let d = l.details.clone().unwrap_or_default();
                        let mut fields = vec![
                            ("description", Some(l.description.as_str())),
                            ("amount", Some(l.amount.as_str())),
                        ];
                        fields.extend(d.fields());
                        fields
                            .into_iter()
                            .filter_map(|(field, value)| {
                                value.map(|v| {
                                    evidence::ground(field, v, &l.description, &d, &source_pages)
                                })
                            })
                            .flatten()
                            .collect::<Vec<_>>()
                    })
                    .collect();
                analysis["coverage"] = json!(out.read.coverage);
                analysis["coverage_ok"] = json!(coverage_ok);
                analysis["rows"] = json!(rows);
            }
            if !source_pages.is_empty() {
                analysis["source_pages"] = json!(source_pages);
            }
            let Checked {
                draft,
                checks,
                matched,
                invoices,
                page_kinds,
            } = check_reading(
                cx,
                &doc,
                &out.read,
                &doc_pages,
                &selected_pages,
                &source_pages,
                extra,
            )
            .await?;
            found = invoices;
            let invoices_json = (!found.is_empty()).then(|| json!(found));
            let page_kinds_json = (!page_kinds.is_empty()).then(|| json!(page_kinds));
            let row = store::insert_extraction(
                &mut cx.tx,
                cx.org,
                &NewExtraction {
                    document_id: doc.id,
                    provider: &provider,
                    model: &out.model,
                    outcome: Ok(ExtractionRead {
                        answer: &out.raw,
                        draft: &json!(draft),
                        checks: &json!(checks),
                        vendor_match: &json!(matched),
                        invoices: invoices_json.as_ref(),
                        page_kinds: page_kinds_json.as_ref(),
                    }),
                    created_at: cx.now,
                    created_by: &cx.actor.name,
                    arrangement_version,
                },
            )
            .await?;
            let ready = checks.iter().all(|c| c.ok);
            cx.emit(
                "document.extracted",
                doc.id,
                json!({ "document_id": doc.id, "extraction_id": row.id, "model": row.model, "ready": ready,
                        "invoices": found.len().max(1) }),
            )
            .await?;
            rule_ctx = Some(RuleContext {
                read: out.read,
                checks,
                matched,
                page_kinds,
            });
            row
        }
    };
    store::set_extraction_analysis(&mut cx.tx, row.id, &analysis).await?;
    row.analysis = Some(analysis);
    let mut effective_version = arrangement_version;
    let mut applied_rules: Option<Value> = None;
    if let Some(rc) = rule_ctx {
        let (next_version, applied) = apply_page_rules(
            cx,
            &current,
            &mut row,
            &rc.read,
            &rc.checks,
            &rc.matched,
            &rc.page_kinds,
            &found,
            v2,
            stale,
        )
        .await?;
        effective_version = next_version;
        applied_rules = applied;
    }
    let mut out = summary(&row);
    out["carried_balance"] = json!(extraction_carried_balance(cx, &row, doc.bill_id).await?);
    if let Some(applied) = applied_rules {
        out["page_rules"] = applied;
    }
    // An agent's reading (the background reader's too) splits a file of
    // several invoices straight away, one document per invoice, under the
    // agent's name; it can be undone. A person on the page gets the
    // suggestion instead. Only a file that arrived is split this way: a
    // document already split from one never is, so this can't loop.
    // The groups come from the model, and an emailed file is untrusted: a
    // file claiming hundreds of invoices would become hundreds of documents,
    // each read again at a model call apiece. Past MAX_AUTO_SPLIT it stays
    // a suggestion for a person.
    auto_split(cx, &current, effective_version, &found, stale, &mut out).await?;
    if let Some(charge_id) =
        super::cards::auto_file_receipt_from_extraction(cx, current.id, &row, stale).await?
    {
        out["receipt_for_charge_id"] = json!(charge_id);
    }
    Ok(out)
}

/// The most documents an agent's reading splits a file into on its own.
pub const MAX_AUTO_SPLIT: usize = 20;

/// Payvy's checks on a reading, whoever made it (the configured model, or an
/// outside agent through `document.submit_reading`): the reading's own
/// arithmetic and dates, `extra` (checks only the caller knows), the vendor
/// on file and duplicates, and where each invoice is when the file has
/// several.
pub(super) struct Checked {
    pub draft: Draft,
    pub checks: Vec<Check>,
    pub matched: VendorMatch<Uuid>,
    pub invoices: Vec<rules::Suggested>,
    pub page_kinds: Vec<rules::PageClassification>,
}

pub(super) async fn live_domain_markers(
    cx: &mut Cx<'_>,
) -> Result<Vec<payvy_domain::vendor_markers::Marker<Uuid>>, CommandError> {
    let rows = store::list_vendor_markers(&mut cx.tx, None, false).await?;
    Ok(rows
        .into_iter()
        .map(|m| payvy_domain::vendor_markers::Marker {
            vendor_id: m.vendor_id,
            quote: m.quote,
            key: m.key,
        })
        .collect())
}

pub(super) async fn check_reading(
    cx: &mut Cx<'_>,
    doc: &store::Document,
    read: &rules::Read,
    doc_pages: &[u32],
    // Credit drafts are kept only for pages a person can see: a hidden or
    // nonexistent page never leaves a stored credit.
    visible_pages: &[u32],
    source_pages: &[evidence::SourcePage],
    extra: Vec<Check>,
) -> Result<Checked, CommandError> {
    let (draft, mut checks) = rules::interpret(read, visible_pages);
    checks.extend(extra);
    let sender = match doc.email_id {
        Some(id) => store::get_email(&mut cx.tx, id)
            .await?
            .and_then(|e| e.from_address),
        None => None,
    };
    let candidates = store::vendor_candidates(&mut cx.tx).await?;
    let markers = live_domain_markers(cx).await?;
    let page_text = payvy_domain::vendor_markers::normalized_page_text(source_pages);
    let mut matched = rules::match_vendor(
        &draft,
        sender.as_deref(),
        &candidates,
        &markers,
        (!page_text.is_empty()).then_some(page_text.as_str()),
    );
    // Uploaded through the vendor portal: the signed-in vendor is a hint.
    // It settles a reading that names no other vendor on file, and is
    // flagged for a person, never silently taken, when the reading points
    // to another (`payvy_domain::portal_upload`).
    if let Some(hint) = doc.portal_vendor_id {
        let vendor = candidates.iter().find(|c| c.id == hint);
        let (hinted, check) = portal_upload::hinted_match(matched, &hint, vendor);
        matched = hinted;
        checks.push(check);
    }
    vendor_checks(cx, &draft, &matched, &mut checks).await?;
    let page_kinds = if doc_pages.is_empty() {
        Vec::new()
    } else {
        rules::page_kinds(read, doc_pages).unwrap_or_default()
    };
    // Several invoices in one file: where each is, if the pages the reader
    // named are this document's, distinct and real.
    let invoices = if doc_pages.is_empty() {
        match read.invoices.as_deref() {
            Some(list) if list.len() > 1 => Err("this file can't be read page by page".to_owned()),
            _ => Ok(Vec::new()),
        }
    } else {
        rules::invoices(read, doc_pages)
    };
    checks.extend(rules::invoices_check(&invoices));
    Ok(Checked {
        draft,
        checks,
        matched,
        invoices: invoices.unwrap_or_default(),
        page_kinds,
    })
}

/// The actor recorded when Payvy hides pages under a vendor page rule.
pub(super) const PAGE_RULE_ACTOR: &str = "workflow";

/// Applies a vendor's active page rules after a reading is recorded, in the
/// same transaction. Returns the document's arrangement version after the
/// check (unchanged when nothing was hidden) plus summary metadata for the
/// command response when pages were hidden.
#[allow(clippy::too_many_arguments)]
pub(super) async fn apply_page_rules(
    cx: &mut Cx<'_>,
    doc: &store::Document,
    row: &mut Extraction,
    read: &rules::Read,
    checks: &[Check],
    matched: &VendorMatch<Uuid>,
    page_kinds: &[rules::PageClassification],
    found: &[rules::Suggested],
    v2: bool,
    stale: bool,
) -> Result<(i32, Option<Value>), CommandError> {
    let current_arr = super::documents::current_arrangement(cx, doc.id).await?;
    let current_version = current_arr.as_ref().map_or(0, |a| a.version);
    if stale || doc.status != "inbox" || page_kinds.is_empty() {
        return Ok((current_version, None));
    }
    if super::documents::lock(cx, doc).await?.is_some() {
        return Ok((current_version, None));
    }
    let VendorMatch::Matched { vendor_id, .. } = matched else {
        return Ok((current_version, None));
    };
    let active_rules = store::active_vendor_page_rules(&mut cx.tx, *vendor_id).await?;
    if active_rules.is_empty() {
        return Ok((current_version, None));
    }
    let Some(count) = super::documents::page_count(cx, doc).await? else {
        return Ok((current_version, None));
    };
    let Some(current_pages) = super::documents::arranged(current_arr.as_ref(), Some(count)) else {
        return Ok((current_version, None));
    };

    let restored = pages_restored_by_person(cx, doc.id).await?;
    let rule_kinds: Vec<rules::PageKind> = active_rules
        .iter()
        .filter_map(|r| rules::PageKind::parse_rule_kind(&r.page_kind).ok())
        .collect();
    let Some(decision) =
        rules::pages_to_hide_by_rules(&current_pages, page_kinds, &rule_kinds, found, &restored)
    else {
        return Ok((current_version, None));
    };

    let mut next_pages = current_pages.clone();
    for p in &mut next_pages {
        if decision.pages.contains(&p.page) {
            p.hidden = true;
        }
    }
    if payvy_domain::pages::validate_within(&next_pages, &current_pages, count).is_err() {
        return Ok((current_version, None));
    }
    let changes = payvy_domain::pages::changes(&current_pages, &next_pages);
    if changes.is_empty() {
        return Ok((current_version, None));
    }

    let arr = store::insert_arrangement_with_rule(
        &mut cx.tx,
        cx.org,
        doc.id,
        current_version + 1,
        &next_pages,
        cx.now,
        PAGE_RULE_ACTOR,
        true,
    )
    .await?;

    let checks_clean = checks.iter().all(|c| c.ok);
    let v2_clean = !v2 || v2_evidence_avoids_hidden(read, row.analysis.as_ref(), &decision.pages);
    let keep_reading = checks_clean && v2_clean;
    if keep_reading {
        store::stamp_extraction_arrangement_version(&mut cx.tx, row.id, arr.version).await?;
        row.arrangement_version = arr.version;
    }

    let mut rule_payload = Vec::new();
    let mut rule_names = Vec::new();
    for rule in &active_rules {
        let pages: Vec<u32> = decision
            .by_page
            .iter()
            .filter(|c| c.kind.as_str() == rule.page_kind)
            .map(|c| c.page)
            .collect();
        if !pages.is_empty() {
            rule_names.push(rule.page_kind.clone());
            rule_payload.push(json!({
                "rule_id": rule.id,
                "page_kind": rule.page_kind,
                "pages": pages,
            }));
        }
    }
    let summary = format!(
        "{} by vendor page rule ({})",
        payvy_domain::pages::describe(&changes),
        rule_names.join(", ")
    );
    let triggered_by = cx.actor.name.clone();
    cx.emit_as(
        PAGE_RULE_ACTOR,
        "document.arranged",
        doc.id,
        json!({
            "document_id": doc.id,
            "arrangement_id": arr.id,
            "version": arr.version,
            "previous_version": current_version,
            "changes": changes,
            "summary": summary,
            "actor_kind": "agent",
            "triggered_by": triggered_by,
            "vendor_id": vendor_id,
            "extraction_id": row.id,
            "page_rules": rule_payload,
            "reading_predates_hiding": keep_reading,
        }),
    )
    .await?;

    Ok((
        arr.version,
        Some(json!({
            "hidden_pages": decision.pages,
            "rules": rule_payload,
            "reading_kept": keep_reading,
            "reread_needed": !keep_reading,
        })),
    ))
}

/// Pages a person previously restored on this document, from its
/// `document.arranged` history.
pub(super) async fn pages_restored_by_person(
    cx: &mut Cx<'_>,
    document_id: Uuid,
) -> Result<Vec<u32>, CommandError> {
    let events = store::list_events_filtered(
        &mut cx.tx,
        Some(document_id),
        &[
            "document.arranged",
            "document.merged",
            "document.split_from",
            "document.unsplit",
        ]
        .map(str::to_owned),
        500,
    )
    .await?;
    let mut restored = Vec::new();
    for ev in events {
        if ev.kind != "document.arranged" {
            if let Some(pages) = ev.payload["restored_pages"].as_array() {
                restored.extend(pages.iter().filter_map(|p| u32::try_from(p.as_u64()?).ok()));
            }
            continue;
        }
        let is_person = match ev.payload["actor_kind"].as_str() {
            Some("person") => true,
            Some(_) => false,
            // Legacy arrangements before actor_kind was recorded: treat any
            // non-workflow arrangement without page_rules as a person's.
            None => ev.actor != PAGE_RULE_ACTOR && ev.payload.get("page_rules").is_none(),
        };
        if !is_person {
            continue;
        }
        if let Some(list) = ev.payload["changes"].as_array() {
            for item in list {
                if item["change"].as_str() == Some("restored")
                    && let Some(p) = item["page"].as_u64().and_then(|n| u32::try_from(n).ok())
                    && !restored.contains(&p)
                {
                    restored.push(p);
                }
            }
        }
    }
    Ok(restored)
}

/// True when no v2 line evidence (raw or grounded in analysis) points at any
/// page that was just hidden.
fn v2_evidence_avoids_hidden(read: &rules::Read, analysis: Option<&Value>, hidden: &[u32]) -> bool {
    for line in &read.lines {
        if let Some(details) = &line.details
            && details.evidence.iter().any(|ev| hidden.contains(&ev.page))
        {
            return false;
        }
    }
    if let Some(rows) = analysis.and_then(|a| a["rows"].as_array()) {
        for row in rows {
            if let Some(items) = row.as_array() {
                for item in items {
                    if let Some(page) = item["page"].as_u64().and_then(|n| u32::try_from(n).ok())
                        && hidden.contains(&page)
                    {
                        return false;
                    }
                }
            }
        }
    }
    true
}

/// An agent's reading (the background reader's too) splits a file of
/// several invoices straight away, one document per invoice, under the
/// agent's name; it can be undone. A person on the page gets the suggestion
/// instead. Only a file that arrived is split this way: a document already
/// split from one never is, so this can't loop. The groups come from the
/// reader, and an emailed file is untrusted: a file claiming hundreds of
/// invoices would become hundreds of documents, each read again. Past
/// MAX_AUTO_SPLIT it stays a suggestion for a person.
pub(super) async fn auto_split(
    cx: &mut Cx<'_>,
    doc: &store::Document,
    arrangement_version: i32,
    found: &[rules::Suggested],
    stale: bool,
    out: &mut Value,
) -> Result<(), CommandError> {
    let automatic = !stale && cx.actor.kind != ActorKind::Person && doc.derived_from.is_none();
    if found.len() > MAX_AUTO_SPLIT && automatic {
        out["split"] = json!({ "error": format!(
            "the reader found {} invoices; more than {MAX_AUTO_SPLIT} are left for a person to split",
            found.len()
        ) });
    } else if found.len() > 1 && automatic {
        let groups: Vec<Vec<u32>> = found.iter().map(|f| f.pages.clone()).collect();
        // The split checks everything before it writes, so a refusal
        // leaves the reading as it is, with the reason.
        match super::documents::split_pages(cx, doc, Some(arrangement_version), &groups).await {
            Ok(parts) => {
                let ids: Vec<Uuid> = parts.iter().map(|d| d.id).collect();
                out["split"] = json!({
                    "documents": parts,
                    "note": "Each new document is read on its own: the background reader picks them up, or call document.extract (or document.submit_reading) on each.",
                    "to_read": ids,
                });
            }
            Err(CommandError::Invalid(e) | CommandError::Conflict(e)) => {
                out["split"] = json!({ "error": e });
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Re-checks every unmatched inbox document using its stored reading and
/// stored page text, with no new model call. Returns the document ids that now
/// match a vendor.
pub(super) async fn recheck_unmatched_inbox(
    cx: &mut Cx<'_>,
    exclude_document: Option<Uuid>,
) -> Result<Vec<Uuid>, CommandError> {
    let extractions = store::unmatched_inbox_extractions(&mut cx.tx).await?;
    if extractions.is_empty() {
        return Ok(Vec::new());
    }
    let candidates = store::vendor_candidates(&mut cx.tx).await?;
    let markers = live_domain_markers(cx).await?;
    let mut rematched = Vec::new();
    for row in extractions {
        if Some(row.document_id) == exclude_document {
            continue;
        }
        let Some(doc) = store::get_document(&mut cx.tx, row.document_id).await? else {
            continue;
        };
        if doc.status != "inbox" {
            continue;
        }
        let current_version = super::documents::current_arrangement(cx, doc.id)
            .await?
            .map_or(0, |a| a.version);
        if row.arrangement_version != current_version {
            continue;
        }
        let Some(draft) = row
            .draft
            .clone()
            .and_then(|d| serde_json::from_value::<Draft>(d).ok())
        else {
            continue;
        };
        let old_match: Option<VendorMatch<Uuid>> = row
            .vendor_match
            .clone()
            .and_then(|m| serde_json::from_value(m).ok());
        let source_pages: Vec<evidence::SourcePage> = row
            .analysis
            .as_ref()
            .and_then(|a| serde_json::from_value(a["source_pages"].clone()).ok())
            .unwrap_or_default();
        let page_text = payvy_domain::vendor_markers::normalized_page_text(&source_pages);
        let sender = match doc.email_id {
            Some(id) => store::get_email(&mut cx.tx, id)
                .await?
                .and_then(|e| e.from_address),
            None => None,
        };
        let mut matched = rules::match_vendor(
            &draft,
            sender.as_deref(),
            &candidates,
            &markers,
            (!page_text.is_empty()).then_some(page_text.as_str()),
        );
        let mut portal_check = None;
        if let Some(hint) = doc.portal_vendor_id {
            let vendor = candidates.iter().find(|c| c.id == hint);
            let (hinted, check) = portal_upload::hinted_match(matched, &hint, vendor);
            matched = hinted;
            portal_check = Some(check);
        }
        if old_match.as_ref() == Some(&matched) {
            continue;
        }
        let mut checks: Vec<Check> = row
            .checks
            .clone()
            .and_then(|c| serde_json::from_value(c).ok())
            .unwrap_or_default();
        checks.retain(|c| {
            !matches!(
                c.check.as_str(),
                "vendor" | "not_a_duplicate" | "portal_vendor"
            )
        });
        if let Some(pc) = portal_check {
            checks.push(pc);
        }
        vendor_checks(cx, &draft, &matched, &mut checks).await?;
        store::update_extraction_vendor_match(&mut cx.tx, row.id, &json!(matched), &json!(checks))
            .await?;
        let ready = checks.iter().all(|c| c.ok);
        cx.emit(
            "document.vendor_rematched",
            doc.id,
            json!({
                "document_id": doc.id,
                "extraction_id": row.id,
                "vendor_match": matched,
                "ready": ready,
            }),
        )
        .await?;
        if matches!(matched, VendorMatch::Matched { .. }) {
            rematched.push(doc.id);
        }
    }
    Ok(rematched)
}

/// Adds the vendor and duplicate checks, which need the database.
async fn vendor_checks(
    cx: &mut Cx<'_>,
    draft: &Draft,
    matched: &VendorMatch<Uuid>,
    checks: &mut Vec<Check>,
) -> Result<(), CommandError> {
    checks.push(rules::vendor_check(draft.vendor_name.as_deref(), matched));
    if let (VendorMatch::Matched { vendor_id, .. }, Some(number)) =
        (matched, draft.invoice_number.as_deref())
        && let Some(existing) =
            store::bill_with_invoice_key(&mut cx.tx, *vendor_id, &invoice_key(number)).await?
    {
        checks.push(Check {
            check: "not_a_duplicate".into(),
            ok: false,
            detail: format!("bill {existing} from this vendor already has invoice number {number}"),
        });
    }
    Ok(())
}

/// An extraction as callers see it: the record, whether it can become a
/// bill as it stands, and the `bill.create` input that would do it.
pub(super) fn summary(row: &Extraction) -> Value {
    let draft: Option<Draft> = row
        .draft
        .clone()
        .and_then(|d| serde_json::from_value(d).ok());
    let checks: Vec<Check> = row
        .checks
        .clone()
        .and_then(|c| serde_json::from_value(c).ok())
        .unwrap_or_default();
    let matched: Option<VendorMatch<Uuid>> = row
        .vendor_match
        .clone()
        .and_then(|m| serde_json::from_value(m).ok());
    let failed: Vec<&str> = checks
        .iter()
        .filter(|c| !c.ok)
        .map(|c| c.check.as_str())
        .collect();
    let review_required = row
        .analysis
        .as_ref()
        .is_some_and(|a| a["schema_version"] == 2);
    let ready = row.status == "read" && failed.is_empty() && !review_required;
    let bill_input = draft
        .as_ref()
        .and_then(|d| bill_input(row, d, matched.as_ref()));
    let new_vendor = match (&matched, &draft) {
        (Some(VendorMatch::NoMatch { reason: None }), Some(d)) if d.vendor_name.is_some() => {
            Some(json!({ "name": d.vendor_name, "email": d.vendor_email }))
        }
        _ => None,
    };
    json!({
        "extraction": row,
        "invoices": row.invoices.clone().unwrap_or_else(|| json!([])),
        "page_kinds": row.page_kinds.clone().unwrap_or_else(|| json!([])),
        "ready": ready,
        "review_required": review_required,
        "failed_checks": failed,
        "bill_input": bill_input,
        "new_vendor": new_vendor,
    })
}

/// Derives the advisory carried-balance notice on read by comparing the
/// draft's carried balance against the vendor's other open bills dated before
/// this invoice. Returns `None` when nothing is carried.
pub(super) async fn carried_balance_notice(
    cx: &mut Cx<'_>,
    draft: &Draft,
    vendor_id: Uuid,
    invoice_date: chrono::NaiveDate,
    exclude_bill_id: Option<Uuid>,
) -> Result<Option<rules::CarriedBalanceNotice>, CommandError> {
    if !rules::carried_balance_cents(draft).is_some_and(|c| c > 0) {
        return Ok(None);
    }
    let open =
        store::open_vendor_bills_before(&mut cx.tx, vendor_id, invoice_date, exclude_bill_id)
            .await?
            .into_iter()
            .map(
                |(id, invoice_number, amount_cents, currency)| rules::OpenBillRef {
                    id: id.to_string(),
                    invoice_number,
                    amount_cents,
                    currency,
                },
            )
            .collect();
    Ok(rules::carried_balance_notice(draft, open))
}

/// Derives the carried-balance notice for an extraction row when its vendor
/// matched and it has an invoice date.
pub(super) async fn extraction_carried_balance(
    cx: &mut Cx<'_>,
    row: &Extraction,
    exclude_bill_id: Option<Uuid>,
) -> Result<Option<rules::CarriedBalanceNotice>, CommandError> {
    if row.status != "read" {
        return Ok(None);
    }
    let Some(draft) = row
        .draft
        .clone()
        .and_then(|d| serde_json::from_value::<Draft>(d).ok())
    else {
        return Ok(None);
    };
    let Some(invoice_date) = draft.invoice_date else {
        return Ok(None);
    };
    let Some(VendorMatch::Matched { vendor_id, .. }) = row
        .vendor_match
        .clone()
        .and_then(|m| serde_json::from_value::<VendorMatch<Uuid>>(m).ok())
    else {
        return Ok(None);
    };
    carried_balance_notice(cx, &draft, vendor_id, invoice_date, exclude_bill_id).await
}

/// Returns the stored reading that belongs to `bill`, along with its document id.
/// Prefers the extraction linked through `invoice_reviews`. Without an invoice
/// review, falls back to the bill's first filed document's latest `read`
/// extraction only when:
/// - its normalized invoice number equals the bill's and its total equals the
///   bill's amount; or
/// - it prints no invoice number, its total equals the bill's amount, it
///   describes a single invoice (`invoices` empty or one entry), and no other
///   bill shares the document.
///
/// A reading that prints a different invoice number is always refused.
pub(super) async fn bill_reading(
    cx: &mut Cx<'_>,
    bill: &store::Bill,
) -> Result<Option<(Uuid, Extraction)>, CommandError> {
    if let Some(rev) = store::bill_invoice_review(&mut cx.tx, bill.id).await?
        && let Some(eid) = rev.extraction_id
        && let Some(ex) = store::get_extraction(&mut cx.tx, eid).await?
        && ex.status == "read"
    {
        return Ok(Some((rev.document_id, ex)));
    }
    let docs = store::bill_documents(&mut cx.tx, bill.id).await?;
    let Some(doc) = docs.first() else {
        return Ok(None);
    };
    let Some(ex) = store::document_extractions(&mut cx.tx, doc.id)
        .await?
        .into_iter()
        .find(|e| e.status == "read" && (e.draft.is_some() || e.answer.is_some()))
    else {
        return Ok(None);
    };
    let reading_cents = ex
        .draft
        .as_ref()
        .and_then(|d| d["total_cents"].as_i64())
        .or_else(|| {
            ex.answer
                .as_ref()
                .and_then(|a| a["total"].as_str())
                .and_then(|s| rules::parse_money(s).ok())
        });
    if reading_cents != Some(bill.amount_cents) {
        return Ok(None);
    }
    let reading_inv = ex
        .draft
        .as_ref()
        .and_then(|d| d["invoice_number"].as_str())
        .or_else(|| {
            ex.answer
                .as_ref()
                .and_then(|a| a["invoice_number"].as_str())
        })
        .map(invoice_key)
        .filter(|k| !k.is_empty());
    let allowed = match reading_inv {
        Some(inv_key) => {
            let bill_key = invoice_key(&bill.invoice_number);
            !bill_key.is_empty() && inv_key == bill_key
        }
        None => {
            let multi_extracted = ex
                .invoices
                .as_ref()
                .and_then(Value::as_array)
                .is_some_and(|a| a.len() > 1);
            let multi_answer = ex
                .answer
                .as_ref()
                .and_then(|a| a["invoices"].as_array())
                .is_some_and(|a| a.len() > 1);
            !multi_extracted
                && !multi_answer
                && !store::document_shared_with_other_bill(&mut cx.tx, doc.id, bill.id).await?
        }
    };
    Ok(allowed.then_some((doc.id, ex)))
}

/// What a reading found, compact enough for one row of a list: who it is
/// from, how many invoices and for how much, and what still needs a person.
pub(super) fn glance(row: &Extraction) -> Value {
    let full = summary(row);
    let draft: Option<Draft> = row
        .draft
        .clone()
        .and_then(|d| serde_json::from_value(d).ok());
    let matched: Option<VendorMatch<Uuid>> = row
        .vendor_match
        .clone()
        .and_then(|m| serde_json::from_value(m).ok());
    let found: Vec<Value> = row
        .invoices
        .as_ref()
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let (vendor_name, vendor_id, vendor_match) = match &matched {
        Some(VendorMatch::Matched {
            vendor_id,
            name,
            confidence,
            ..
        }) => (
            Some(name.clone()),
            Some(*vendor_id),
            json!({ "result": "matched", "confidence": confidence }),
        ),
        Some(VendorMatch::Ambiguous { .. }) => (None, None, json!({ "result": "ambiguous" })),
        Some(VendorMatch::NoMatch { reason: Some(_) }) => {
            (None, None, json!({ "result": "conflict" }))
        }
        Some(VendorMatch::NoMatch { reason: None }) => (None, None, json!({ "result": "new" })),
        None => (None, None, Value::Null),
    };
    let printed = draft.as_ref().and_then(|d| d.vendor_name.clone());
    // Several invoices: their own numbers and the sum of their totals. One:
    // what the reading drafted.
    let (numbers, total_cents): (Vec<Value>, Option<i64>) = if found.len() > 1 {
        let totals: Option<i64> = found.iter().map(|i| i["total_cents"].as_i64()).sum();
        (
            found.iter().map(|i| i["invoice_number"].clone()).collect(),
            totals,
        )
    } else {
        (
            draft
                .as_ref()
                .and_then(|d| d.invoice_number.clone())
                .map(Value::from)
                .into_iter()
                .collect(),
            draft.as_ref().and_then(|d| d.total_cents),
        )
    };
    json!({
        "status": row.status,
        "kind": draft.as_ref().map(|d| d.kind),
        "vendor": {
            "id": vendor_id,
            "name": vendor_name.clone().or(printed.clone()),
            "printed": printed,
            "match": vendor_match,
        },
        "invoice_count": if found.len() > 1 { found.len() } else { usize::from(!numbers.is_empty()) },
        "invoice_numbers": numbers,
        "total_cents": total_cents,
        "currency": draft.as_ref().and_then(|d| d.currency.clone()),
        "invoice_date": draft.as_ref().and_then(|d| d.invoice_date),
        "due_date": draft.as_ref().and_then(|d| d.due_date),
        "failed_checks": full["failed_checks"],
        "ready": full["ready"],
        "review_required": full["review_required"],
        "read_at": row.created_at,
    })
}

/// The `bill.create` input this extraction suggests, once a vendor is known
/// and the essentials were read.
fn bill_input(row: &Extraction, d: &Draft, matched: Option<&VendorMatch<Uuid>>) -> Option<Value> {
    let Some(VendorMatch::Matched { vendor_id, .. }) = matched else {
        return None;
    };
    let invoice_date = d.invoice_date?;
    let mut input = json!({
        "vendor_id": vendor_id,
        "invoice_number": d.invoice_number.as_ref()?,
        "invoice_date": invoice_date,
        "amount_cents": d.total_cents.filter(|t| *t > 0)?,
        "currency": d.currency.clone().and_then(|c| payvy_domain::currency::normalize(&c)).unwrap_or_else(|| "USD".into()),
        "document_id": row.document_id,
        "extraction_id": row.id,
    });
    if let Some(due) = d.due_date.filter(|due| *due >= invoice_date) {
        input["due_date"] = json!(due);
    }
    if let Some(lines) = rules::bill_lines(d) {
        input["lines"] = json!(lines);
    }
    if let Some(po) = &d.po_number {
        input["memo"] = json!(format!("PO {po}"));
    }
    Some(input)
}

/// Invalid group boundaries can fail one_invoice without producing any groups.
pub(super) fn multiple_invoices(row: &Extraction) -> bool {
    row.invoices
        .as_ref()
        .and_then(Value::as_array)
        .is_some_and(|groups| groups.len() > 1)
        || row
            .checks
            .as_ref()
            .and_then(Value::as_array)
            .is_some_and(|checks| {
                checks
                    .iter()
                    .any(|c| c["check"] == "one_invoice" && c["ok"] == false)
            })
}

/// Which fields of a new bill differ from what the extraction suggested:
/// the record of what a reviewer corrected.
pub(super) fn corrections(
    row: &Extraction,
    document_id: Option<Uuid>,
    entered: &Value,
) -> Result<Vec<String>, CommandError> {
    if document_id != Some(row.document_id) {
        return Err(CommandError::Invalid(format!(
            "extraction {} is of document {}; pass that as document_id",
            row.id, row.document_id
        )));
    }
    if row.status != "read" {
        return Err(CommandError::Invalid(format!(
            "extraction {} failed and has nothing to enter",
            row.id
        )));
    }
    let suggested = summary(row)["bill_input"].clone();
    Ok([
        "vendor_id",
        "invoice_number",
        "invoice_date",
        "due_date",
        "amount_cents",
        "currency",
        "lines",
    ]
    .into_iter()
    .filter(|f| {
        let (a, b) = (&entered[*f], &suggested[*f]);
        // Leaving out an optional field isn't correcting it.
        !(a.is_null() && *f != "vendor_id") && a != b
    })
    .map(str::to_owned)
    .collect())
}
