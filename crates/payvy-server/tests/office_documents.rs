//! Word and Excel invoices (issue #239): converted to PDF on the way in,
//! with the original kept. Tests use a fake converter, never LibreOffice.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use base64::Engine;
use http_body_util::BodyExt;
use payvy_domain::documents::OfficeKind;
use payvy_server::commands::{self, CommandError, Mode};
use payvy_server::convert::{ConvertError, Fake};
use serde_json::{Value, json};
use tower::ServiceExt;

mod common;
use common::{TestDb, agent, commit, person};

fn b64(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

/// A minimal stored ZIP holding the given entries (same layout as the
/// domain tests' builder).
fn zip_of(entries: &[(&str, &[u8])]) -> Vec<u8> {
    fn crc32(data: &[u8]) -> u32 {
        let mut crc = 0xFFFF_FFFFu32;
        for b in data {
            crc ^= u32::from(*b);
            for _ in 0..8 {
                crc = if crc & 1 != 0 {
                    (crc >> 1) ^ 0xEDB8_8320
                } else {
                    crc >> 1
                };
            }
        }
        !crc
    }
    let mut out = Vec::new();
    let mut central = Vec::new();
    for (name, data) in entries {
        let offset = out.len() as u32;
        let crc = crc32(data);
        out.extend_from_slice(b"PK\x03\x04");
        for v in [20u16, 0, 0, 0, 0] {
            out.extend_from_slice(&v.to_le_bytes());
        }
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(name.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(data);
        central.extend_from_slice(b"PK\x01\x02");
        for v in [20u16, 20, 0, 0, 0, 0] {
            central.extend_from_slice(&v.to_le_bytes());
        }
        central.extend_from_slice(&crc.to_le_bytes());
        central.extend_from_slice(&(data.len() as u32).to_le_bytes());
        central.extend_from_slice(&(data.len() as u32).to_le_bytes());
        central.extend_from_slice(&(name.len() as u16).to_le_bytes());
        for _ in 0..4 {
            central.extend_from_slice(&0u16.to_le_bytes());
        }
        central.extend_from_slice(&0u32.to_le_bytes());
        central.extend_from_slice(&offset.to_le_bytes());
        central.extend_from_slice(name.as_bytes());
    }
    let cd_offset = out.len() as u32;
    out.extend_from_slice(&central);
    out.extend_from_slice(b"PK\x05\x06");
    for v in [0u16, 0] {
        out.extend_from_slice(&v.to_le_bytes());
    }
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&(central.len() as u32).to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

fn office(main_content_type: &str, marker: &str) -> Vec<u8> {
    let types = format!(
        r#"<Types><Override PartName="/m.xml" ContentType="{main_content_type}"/></Types><!-- {marker} -->"#
    );
    zip_of(&[("[Content_Types].xml", types.as_bytes())])
}

fn docx(marker: &str) -> Vec<u8> {
    office(
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml",
        marker,
    )
}

fn xlsx(marker: &str) -> Vec<u8> {
    office(
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml",
        marker,
    )
}

/// A one-page PDF, countable by the page counter.
fn blank_pdf(marker: &str) -> Vec<u8> {
    let objects = [
        "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] >>".to_owned(),
    ];
    let mut out = format!("%PDF-1.4\n% {marker}\n");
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

/// The fake converter's PDF: unique per original, so different files do not
/// collide on the PDF hash.
fn converted_pdf(original: &[u8]) -> Vec<u8> {
    let sum: u64 = original.iter().map(|b| u64::from(*b)).sum();
    blank_pdf(&format!("converted {} {sum}", original.len()))
}

async fn db_with(converter: Fake) -> Option<TestDb> {
    let mut db = TestDb::with_storage().await?;
    db.state = db.state.clone().with_office_converter(Arc::new(converter));
    Some(db)
}

async fn converting_db() -> Option<TestDb> {
    db_with(Fake::new(|bytes, _| Ok(converted_pdf(bytes)))).await
}

async fn upload(db: &TestDb, name: &str, bytes: &[u8]) -> Result<Value, CommandError> {
    commit(
        &db.state,
        &agent("claude-ap"),
        "document.upload",
        json!({ "filename": name, "content_base64": b64(bytes) }),
    )
    .await
}

#[tokio::test]
async fn a_docx_becomes_a_pdf_with_the_original_kept() {
    let Some(db) = converting_db().await else {
        return;
    };
    let file = docx("one");
    let doc = upload(&db, "Invoice 42.docx", &file).await.unwrap()["result"].clone();
    assert_eq!(doc["content_type"], "application/pdf");
    assert_eq!(doc["filename"], "Invoice 42.pdf");
    assert_eq!(doc["original_kind"], "docx");
    assert_eq!(doc["original_filename"], "Invoice 42.docx");
    assert_eq!(doc["original_size_bytes"], file.len() as i64);
    let id = doc["id"].as_str().unwrap().to_owned();

    let got = commit(
        &db.state,
        &agent("claude-ap"),
        "document.get",
        json!({ "document_id": id }),
    )
    .await
    .unwrap();
    assert_eq!(got["result"]["document"]["converted_from"], "Word");
    assert_eq!(
        got["result"]["document"]["original_download_url"],
        format!("/api/documents/{id}/file?original=1")
    );

    // The original downloads through the document file route, with the
    // same authorization: an agent key works, and the bytes are exact.
    let req = Request::get(format!("/api/documents/{id}/file?original=1"))
        .header(
            header::AUTHORIZATION,
            format!("Bearer {}", common::ADMIN_KEY),
        )
        .body(Body::empty())
        .unwrap();
    let res = payvy_server::router(db.state.clone())
        .oneshot(req)
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(
        res.headers()[header::CONTENT_TYPE],
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document"
    );
    let body = res.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(&body[..], &file[..]);

    // The same file again stacks as a resend: one document, already here.
    let e = upload(&db, "copy.docx", &file).await.unwrap_err();
    assert!(
        matches!(&e, CommandError::Conflict(m) if m.contains(&id)),
        "{e}"
    );
    let list = commit(&db.state, &agent("claude-ap"), "document.list", json!({}))
        .await
        .unwrap();
    assert_eq!(list["result"]["documents"].as_array().unwrap().len(), 1);
    db.drop().await;
}

#[tokio::test]
async fn an_xlsx_becomes_a_pdf_and_refusals_say_why() {
    let Some(db) = converting_db().await else {
        return;
    };
    let doc = upload(&db, "books.xlsx", &xlsx("two")).await.unwrap()["result"].clone();
    assert_eq!(doc["original_kind"], "xlsx");
    let got = commit(
        &db.state,
        &agent("claude-ap"),
        "document.get",
        json!({ "document_id": doc["id"] }),
    )
    .await
    .unwrap();
    assert_eq!(got["result"]["document"]["converted_from"], "Excel");

    // A ZIP that is neither Word nor Excel.
    let other = office("application/vnd.example.other", "x");
    let e = upload(&db, "a.zip", &other).await.unwrap_err();
    assert!(
        matches!(&e, CommandError::Invalid(m) if m.contains("not a PDF")),
        "{e}"
    );
    // Macro-enabled files.
    for (name, bytes) in [
        (
            "a.docm",
            office(
                "application/vnd.ms-word.document.macroEnabled.main+xml",
                "m",
            ),
        ),
        (
            "a.xlsm",
            office("application/vnd.ms-excel.sheet.macroEnabled.main+xml", "m"),
        ),
    ] {
        let e = upload(&db, name, &bytes).await.unwrap_err();
        assert!(
            matches!(&e, CommandError::Invalid(m) if m.contains("macro-enabled") && m.contains("PDF")),
            "{e}"
        );
    }
    // Old binary files.
    let ole = [0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1, 0, 0];
    for name in ["a.doc", "a.xls"] {
        let e = upload(&db, name, &ole).await.unwrap_err();
        assert!(
            matches!(&e, CommandError::Invalid(m) if m.contains("PDF")),
            "{e}"
        );
    }
    db.drop().await;
}

#[tokio::test]
async fn without_a_converter_word_and_excel_are_refused() {
    let Some(db) = TestDb::with_storage().await else {
        return;
    };
    for (name, bytes) in [("a.docx", docx("n")), ("a.xlsx", xlsx("n"))] {
        let e = upload(&db, name, &bytes).await.unwrap_err();
        assert!(
            matches!(&e, CommandError::Invalid(m) if m.contains("not a PDF, PNG, JPEG, GIF, WebP or TIFF")),
            "{e}"
        );
    }
    db.drop().await;
}

#[tokio::test]
async fn a_failed_or_slow_conversion_files_nothing() {
    for error in [
        ConvertError::Failed,
        ConvertError::TimedOut,
        ConvertError::TooManyPages(200),
    ] {
        let Some(db) = db_with(Fake::failing(error.clone())).await else {
            return;
        };
        let e = upload(&db, "a.docx", &docx("f")).await.unwrap_err();
        assert!(matches!(e, CommandError::Invalid(_)), "{e}");
        let list = commit(&db.state, &agent("claude-ap"), "document.list", json!({}))
            .await
            .unwrap();
        assert_eq!(
            list["result"]["documents"],
            json!([]),
            "failed conversion left a row"
        );
        db.drop().await;
    }
}

#[tokio::test]
async fn preview_does_not_convert() {
    // A converter that always fails still previews fine: conversion is an
    // effect outside the database and is skipped in preview.
    let Some(db) = db_with(Fake::failing(ConvertError::Failed)).await else {
        return;
    };
    let input = json!({ "filename": "a.docx", "content_base64": b64(&docx("p")) });
    commands::run(
        &db.state,
        &person("robert"),
        "document.upload",
        input.clone(),
        Mode::Preview,
    )
    .await
    .unwrap();
    // And the preview left no row behind.
    let e = upload(&db, "a.docx", &docx("p")).await.unwrap_err();
    assert!(matches!(e, CommandError::Invalid(_)), "{e}");
    db.drop().await;
}

#[tokio::test]
async fn an_emailed_docx_becomes_a_document() {
    use payvy_server::inbound::Inbound;
    let Some(mut db) = converting_db().await else {
        return;
    };
    db.state = db
        .state
        .clone()
        .with_inbound(Inbound::new("in.example.com", "test-secret-0123456789abcdef0123").unwrap());
    commit(&db.state, &person("robert"), "email.new_address", json!({}))
        .await
        .unwrap();
    let file = docx("emailed");
    let raw = format!(
        "From: V <v@example.com>\r\nTo: x@in.example.com\r\nSubject: Inv\r\n\
         Message-ID: <{}@example.com>\r\nContent-Type: multipart/mixed; boundary=\"b\"\r\n\r\n\
         --b\r\nContent-Type: text/plain\r\n\r\nAttached.\r\n\
         --b\r\nContent-Type: application/octet-stream\r\nContent-Disposition: attachment; filename=\"inv.docx\"\r\n\
         Content-Transfer-Encoding: base64\r\n\r\n{}\r\n--b--\r\n",
        uuid::Uuid::new_v4(),
        b64(&file)
    );
    let out = commit(
        &db.state,
        &agent("email"),
        "email.import",
        json!({ "raw_base64": b64(raw.as_bytes()) }),
    )
    .await
    .unwrap();
    let docs = out["result"]["documents"].as_array().unwrap();
    assert_eq!(docs.len(), 1, "{out}");
    assert_eq!(docs[0]["original_kind"], "docx");
    assert_eq!(docs[0]["content_type"], "application/pdf");
    db.drop().await;
}

#[tokio::test]
async fn a_portal_docx_becomes_a_document() {
    use payvy_server::auth::Auth;
    use payvy_server::mailer::Mailer;
    use payvy_server::portal::Portal;
    use payvy_store::DEFAULT_ORG;

    let Some(mut db) = converting_db().await else {
        return;
    };
    let sent = Arc::new(std::sync::Mutex::new(Vec::new()));
    db.state = db
        .state
        .clone()
        .with_auth(Auth::new("https://app.example.com", Mailer::Memory(sent)))
        .with_portal(Portal::new("https://vendors.example.com").unwrap());
    let robert = person("robert");
    commit(
        &db.state,
        &robert,
        "vendor_portal.configure",
        json!({ "enabled": true }),
    )
    .await
    .unwrap();
    commit(
        &db.state,
        &robert,
        "vendor_portal.configure_uploads",
        json!({ "accept_uploads": true }),
    )
    .await
    .unwrap();
    let v = common::vendor(&db.state, &robert, "Portal Vendor").await;
    let c = commit(
        &db.state,
        &robert,
        "vendor.contact_add",
        json!({ "vendor_id": v, "email": "pat@example.com", "name": "Pat" }),
    )
    .await
    .unwrap()["result"]["contact"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let contact =
        payvy_server::Actor::vendor_contact(DEFAULT_ORG, v.parse().unwrap(), c.parse().unwrap());
    let out = commit(
        &db.state,
        &contact,
        "portal.upload",
        json!({ "filename": "inv.docx", "content_base64": b64(&docx("portal")) }),
    )
    .await
    .unwrap();
    assert_eq!(out["result"]["upload"]["status"], "received", "{out}");
    let docs = commit(
        &db.state,
        &robert,
        "document.list",
        json!({ "source": "portal" }),
    )
    .await
    .unwrap();
    let docs = docs["result"]["documents"].as_array().unwrap();
    assert_eq!(docs.len(), 1);
    assert_eq!(docs[0]["original_kind"], "docx");
    assert_eq!(docs[0]["content_type"], "application/pdf");
    db.drop().await;
}

#[tokio::test]
async fn the_fake_uses_the_office_kind() {
    // Guard against a converter that ignores the kind: the fake records it.
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen2 = seen.clone();
    let Some(db) = db_with(Fake::new(move |bytes, kind: OfficeKind| {
        seen2.lock().unwrap().push(kind);
        Ok(converted_pdf(bytes))
    }))
    .await
    else {
        return;
    };
    upload(&db, "a.xlsx", &xlsx("k")).await.unwrap();
    assert_eq!(*seen.lock().unwrap(), vec![OfficeKind::Xlsx]);
    db.drop().await;
}

/// A ZIP whose central directory claims `declared` uncompressed bytes.
fn zip_claiming(declared: u32) -> Vec<u8> {
    let types = r#"<Types><Override PartName="/m.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/></Types>"#;
    let mut out = zip_of(&[("[Content_Types].xml", types.as_bytes())]);
    let pos = out
        .windows(4)
        .position(|w| w == b"PK\x01\x02")
        .expect("central directory");
    out[pos + 24..pos + 28].copy_from_slice(&declared.to_le_bytes());
    out
}

#[tokio::test]
async fn hostile_archives_are_refused_on_upload() {
    let Some(db) = converting_db().await else {
        return;
    };
    // Zip bomb: a small file claiming gigabytes.
    let e = upload(&db, "bomb.docx", &zip_claiming(u32::MAX))
        .await
        .unwrap_err();
    assert!(
        matches!(&e, CommandError::Invalid(m) if m.contains("safely")),
        "{e}"
    );
    // A macro part under a clean content type.
    let types = r#"<Types><Override PartName="/m.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/></Types>"#;
    let vba = zip_of(&[
        ("[Content_Types].xml", types.as_bytes()),
        ("word/vbaProject.bin", b"MZ fake macros"),
    ]);
    let e = upload(&db, "macro.docx", &vba).await.unwrap_err();
    assert!(
        matches!(&e, CommandError::Invalid(m) if m.contains("safely")),
        "{e}"
    );
    // Malformed ZIP: refused, no panic.
    let e = upload(&db, "bad.docx", b"PK\x03\x04garbage")
        .await
        .unwrap_err();
    assert!(matches!(e, CommandError::Invalid(_)), "{e}");
    let list = commit(&db.state, &agent("claude-ap"), "document.list", json!({}))
        .await
        .unwrap();
    assert_eq!(list["result"]["documents"], json!([]));
    db.drop().await;
}

#[tokio::test]
async fn simultaneous_identical_uploads_are_already_here_not_a_500() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let calls = Arc::new(AtomicUsize::new(0));
    let calls2 = calls.clone();
    let Some(db) = db_with(Fake::new(move |_, _| {
        let n = calls2.fetch_add(1, Ordering::SeqCst);
        std::thread::sleep(std::time::Duration::from_millis(200));
        Ok(blank_pdf(&format!("run {n}")))
    }))
    .await
    else {
        return;
    };
    let file = docx("same");
    let input = json!({ "filename": "inv.docx", "content_base64": b64(&file) });
    let who = agent("claude-ap");
    let (a, b) = tokio::join!(
        commit(&db.state, &who, "document.upload", input.clone()),
        commit(&db.state, &who, "document.upload", input),
    );
    let oks = [&a, &b].iter().filter(|r| r.is_ok()).count();
    let conflicts = [&a, &b]
        .iter()
        .filter(|r| matches!(r, Err(CommandError::Conflict(m)) if m.contains("already here")))
        .count();
    assert_eq!((oks, conflicts), (1, 1), "{a:?} {b:?}");
    let list = commit(&db.state, &agent("claude-ap"), "document.list", json!({}))
        .await
        .unwrap();
    assert_eq!(list["result"]["documents"].as_array().unwrap().len(), 1);
    db.drop().await;
}

#[tokio::test]
async fn an_uncountable_pdf_is_refused() {
    let Some(db) = db_with(Fake::pdf(b"%PDF-1.4\n%%EOF\n".to_vec())).await else {
        return;
    };
    let e = upload(&db, "a.docx", &docx("u")).await.unwrap_err();
    assert!(matches!(e, CommandError::Invalid(_)), "{e}");
    db.drop().await;
}

#[tokio::test]
async fn preview_without_a_converter_is_refused() {
    let Some(db) = TestDb::with_storage().await else {
        return;
    };
    let input = json!({ "filename": "a.docx", "content_base64": b64(&docx("p")) });
    let e = commands::run(
        &db.state,
        &person("robert"),
        "document.upload",
        input,
        Mode::Preview,
    )
    .await
    .unwrap_err();
    assert!(
        matches!(&e, CommandError::Invalid(m) if m.contains("not a PDF, PNG, JPEG, GIF, WebP or TIFF")),
        "{e}"
    );
    db.drop().await;
}

/// A portal vendor signed in as a contact actor: (db, contact).
async fn portal_db(converter: Fake) -> Option<(TestDb, payvy_server::Actor)> {
    use payvy_server::auth::Auth;
    use payvy_server::mailer::Mailer;
    use payvy_server::portal::Portal;
    use payvy_store::DEFAULT_ORG;
    let mut db = db_with(converter).await?;
    let sent = Arc::new(std::sync::Mutex::new(Vec::new()));
    db.state = db
        .state
        .clone()
        .with_auth(Auth::new("https://app.example.com", Mailer::Memory(sent)))
        .with_portal(Portal::new("https://vendors.example.com").unwrap());
    let robert = person("robert");
    commit(
        &db.state,
        &robert,
        "vendor_portal.configure",
        json!({ "enabled": true }),
    )
    .await
    .unwrap();
    commit(
        &db.state,
        &robert,
        "vendor_portal.configure_uploads",
        json!({ "accept_uploads": true }),
    )
    .await
    .unwrap();
    let v = common::vendor(&db.state, &robert, "Portal Vendor").await;
    let c = commit(
        &db.state,
        &robert,
        "vendor.contact_add",
        json!({ "vendor_id": v, "email": "pat@example.com", "name": "Pat" }),
    )
    .await
    .unwrap()["result"]["contact"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let contact =
        payvy_server::Actor::vendor_contact(DEFAULT_ORG, v.parse().unwrap(), c.parse().unwrap());
    Some((db, contact))
}

#[tokio::test]
async fn a_failed_portal_conversion_is_not_accepted_and_counts() {
    let Some((db, contact)) = portal_db(Fake::failing(ConvertError::TimedOut)).await else {
        return;
    };
    let out = commit(
        &db.state,
        &contact,
        "portal.upload",
        json!({ "filename": "inv.docx", "content_base64": b64(&docx("portal-fail")) }),
    )
    .await
    .unwrap();
    assert_eq!(out["result"]["upload"]["status"], "not_accepted", "{out}");
    let uploads = commit(&db.state, &contact, "portal.uploads", json!({}))
        .await
        .unwrap();
    let result = &uploads["result"];
    assert_eq!(result["uploads"].as_array().unwrap().len(), 1);
    assert_eq!(
        result["remaining_today"].as_i64().unwrap(),
        result["files_per_day"].as_i64().unwrap() - 1,
        "{result}"
    );
    // Nothing reached the inbox.
    let docs = commit(
        &db.state,
        &person("robert"),
        "document.list",
        json!({ "source": "portal" }),
    )
    .await
    .unwrap();
    assert_eq!(docs["result"]["documents"], json!([]));
    db.drop().await;
}

#[tokio::test]
async fn at_most_five_office_attachments_are_converted_per_email() {
    use payvy_server::inbound::Inbound;
    let Some(mut db) = converting_db().await else {
        return;
    };
    db.state = db
        .state
        .clone()
        .with_inbound(Inbound::new("in.example.com", "test-secret-0123456789abcdef0123").unwrap());
    commit(&db.state, &person("robert"), "email.new_address", json!({}))
        .await
        .unwrap();
    let mut raw = format!(
        "From: V <v@example.com>\r\nTo: x@in.example.com\r\nSubject: Inv\r\n\
         Message-ID: <{}@example.com>\r\nContent-Type: multipart/mixed; boundary=\"b\"\r\n\r\n",
        uuid::Uuid::new_v4()
    );
    for i in 0..7 {
        raw += &format!(
            "--b\r\nContent-Type: application/octet-stream\r\nContent-Disposition: attachment; filename=\"inv{i}.docx\"\r\n\
             Content-Transfer-Encoding: base64\r\n\r\n{}\r\n",
            b64(&docx(&format!("m{i}")))
        );
    }
    raw += "--b--\r\n";
    let out = commit(
        &db.state,
        &agent("email"),
        "email.import",
        json!({ "raw_base64": b64(raw.as_bytes()) }),
    )
    .await
    .unwrap();
    assert_eq!(
        out["result"]["documents"].as_array().unwrap().len(),
        5,
        "{out}"
    );
    let skipped = out["result"]["email"]["skipped"].as_array().unwrap();
    assert_eq!(skipped.len(), 2, "{out}");
    assert!(
        skipped
            .iter()
            .all(|s| s["reason"].as_str().is_some_and(|r| r.contains("first 5"))),
        "{skipped:?}"
    );
    db.drop().await;
}

#[tokio::test]
async fn the_original_route_refuses_vendor_owner_vendor_key_and_portal_cookie() {
    use payvy_server::auth::Auth;
    use payvy_server::mailer::{Mail, Mailer};
    use payvy_server::portal::Portal;
    use payvy_store::{ActorKind, DEFAULT_ORG};
    let Some(mut db) = converting_db().await else {
        return;
    };
    let sent = Arc::new(std::sync::Mutex::new(Vec::<Mail>::new()));
    db.state = db
        .state
        .clone()
        .with_auth(Auth::new(
            "https://app.example.com",
            Mailer::Memory(sent.clone()),
        ))
        .with_portal(Portal::new("https://vendors.example.com").unwrap());
    let robert = person("robert");
    let doc = upload(&db, "Invoice 42.docx", &docx("route"))
        .await
        .unwrap()["result"]
        .clone();
    let id = doc["id"].as_str().unwrap().to_owned();
    let url = format!("/api/documents/{id}/file?original=1");
    let get = |headers: &[(&str, String)]| {
        let mut req = Request::get(&url);
        for (k, v) in headers {
            req = req.header(*k, v);
        }
        req.body(Body::empty()).unwrap()
    };
    let call = |req: Request<Body>| {
        let state = db.state.clone();
        async move {
            payvy_server::router(state)
                .oneshot(req)
                .await
                .unwrap()
                .status()
        }
    };

    // A person with only the Vendor owner role: not found, as for a
    // missing document.
    commit(
        &db.state,
        &robert,
        "person.add",
        json!({ "name": "Owner", "actor": "owner", "email": "owner@example.com", "roles": ["vendor_owner"] }),
    )
    .await
    .unwrap();
    let (owner_key, owner_hash) = payvy_server::new_api_key().unwrap();
    db.state
        .store
        .insert_api_key(DEFAULT_ORG, "owner", ActorKind::Person, &owner_hash)
        .await
        .unwrap();
    assert_eq!(
        call(get(&[("authorization", format!("Bearer {owner_key}"))])).await,
        StatusCode::NOT_FOUND
    );

    // A vendor contact and its read-only API key.
    commit(
        &db.state,
        &robert,
        "vendor_portal.configure",
        json!({ "enabled": true }),
    )
    .await
    .unwrap();
    let v = common::vendor(&db.state, &robert, "Route Vendor").await;
    let c = commit(
        &db.state,
        &robert,
        "vendor.contact_add",
        json!({ "vendor_id": v, "email": "pat@example.com", "name": "Pat" }),
    )
    .await
    .unwrap()["result"]["contact"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let contact =
        payvy_server::Actor::vendor_contact(DEFAULT_ORG, v.parse().unwrap(), c.parse().unwrap());
    let made = commit(
        &db.state,
        &contact,
        "portal.key_create",
        json!({ "name": "ar" }),
    )
    .await
    .unwrap();
    let secret = made["result"]["key"].as_str().unwrap().to_owned();
    assert_eq!(
        call(get(&[("authorization", format!("Bearer {secret}"))])).await,
        StatusCode::UNAUTHORIZED
    );

    // A portal session cookie, from a real sign-in.
    commit(
        &db.state,
        &robert,
        "vendor.portal_invite",
        json!({ "contact_id": c }),
    )
    .await
    .unwrap();
    let mail = {
        let mut found = None;
        for _ in 0..100 {
            if let Some(m) = sent.lock().unwrap().first().cloned() {
                found = Some(m);
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        found.unwrap()
    };
    let at = mail.text.find("#token=").unwrap() + "#token=".len();
    let token = mail.text[at..at + 64].to_owned();
    let res = payvy_server::router(db.state.clone())
        .oneshot(
            Request::post("/portal/auth/session")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(json!({ "token": token }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let cookie = res
        .headers()
        .get(header::SET_COOKIE)
        .unwrap()
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    assert_eq!(
        call(get(&[("cookie", cookie)])).await,
        StatusCode::UNAUTHORIZED
    );
    db.drop().await;
}

// ── The remote backend, against a fake service and a fake S3 ────

/// A fake S3 (path-style) plus a fake converter service with a fixed
/// verdict mode. Returns the state, the stored objects and how many
/// times the service was called.
type FakeObjects = Arc<std::sync::Mutex<std::collections::HashMap<String, Vec<u8>>>>;

async fn remote_db(
    mode: &'static str,
) -> Option<(TestDb, FakeObjects, Arc<std::sync::atomic::AtomicUsize>)> {
    use axum::response::IntoResponse;
    use axum::routing::get;
    use sha2::{Digest, Sha256};
    struct Objects(FakeObjects);
    let objects = Arc::new(Objects(Arc::new(std::sync::Mutex::new(
        std::collections::HashMap::new(),
    ))));
    let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let s3 = {
        let objects = objects.clone();
        async fn handle(
            axum::extract::State(s): axum::extract::State<FakeObjects>,
            axum::extract::OriginalUri(uri): axum::extract::OriginalUri,
            req: axum::extract::Request,
        ) -> axum::response::Response {
            let key = uri.path().trim_start_matches("/test-bucket/").to_owned();
            match *req.method() {
                axum::http::Method::PUT => {
                    let body = axum::body::to_bytes(req.into_body(), usize::MAX)
                        .await
                        .unwrap();
                    s.lock().unwrap().insert(key, body.to_vec());
                    StatusCode::OK.into_response()
                }
                axum::http::Method::DELETE => {
                    s.lock().unwrap().remove(&key);
                    StatusCode::NO_CONTENT.into_response()
                }
                _ => match s.lock().unwrap().get(&key).cloned() {
                    Some(bytes) => (StatusCode::OK, bytes).into_response(),
                    None => StatusCode::NOT_FOUND.into_response(),
                },
            }
        }
        let shared = objects.0.clone();
        // Share the one map between the handler and the test.
        let app = axum::Router::new()
            .fallback(get(handle).put(handle).delete(handle))
            .with_state(shared);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        addr
    };
    let storage = payvy_storage::Storage::new(&payvy_storage::Config {
        endpoint: format!("http://{s3}"),
        bucket: "test-bucket".into(),
        region: "us-east-1".into(),
        access_key: "test".into(),
        secret_key: "test-secret".into(),
        path_style: true,
    })
    .unwrap();
    let service = {
        let hits = hits.clone();
        let pdf = blank_pdf("remote-converted");
        let app = axum::Router::new().route(
            "/convert",
            axum::routing::post(
                move |headers: axum::http::HeaderMap, axum::Json(call): axum::Json<Value>| {
                    let pdf = pdf.clone();
                    let hits = hits.clone();
                    async move {
                        hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        if headers
                            .get(axum::http::header::AUTHORIZATION)
                            .and_then(|v| v.to_str().ok())
                            != Some("Bearer test-token")
                        {
                            return StatusCode::UNAUTHORIZED.into_response();
                        }
                        if mode == "infected" || mode == "busy" || mode == "unavailable" {
                            let code = if mode == "infected" {
                                StatusCode::OK
                            } else {
                                StatusCode::SERVICE_UNAVAILABLE
                            };
                            return (code, axum::Json(json!({ "status": mode }))).into_response();
                        }
                        let client = reqwest::Client::new();
                        let _ = client.get(call["input_url"].as_str().unwrap()).send().await;
                        let _ = client
                            .put(call["output_url"].as_str().unwrap())
                            .header("Content-Type", "application/pdf")
                            .body(pdf.clone())
                            .send()
                            .await;
                        axum::Json(json!({
                            "status": "converted", "page_count": 1,
                            "size_bytes": pdf.len(),
                            "sha256": hex::encode(Sha256::digest(&pdf)),
                        }))
                        .into_response()
                    }
                },
            ),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        addr
    };
    let mut db = TestDb::new().await?;
    let converter =
        payvy_server::convert::RemoteConverter::new(&format!("http://{service}"), "test-token")
            .unwrap();
    db.state = db
        .state
        .clone()
        .with_storage(storage)
        .with_office_converter(Arc::new(converter));
    Some((db, objects.0.clone(), hits))
}

#[tokio::test]
async fn remote_infected_is_a_scan_refusal_and_nothing_is_stored() {
    let Some((db, objects, _hits)) = remote_db("infected").await else {
        return;
    };
    let e = upload(&db, "inv.docx", &docx("remote-infected"))
        .await
        .unwrap_err();
    assert!(
        matches!(&e, CommandError::Invalid(m) if m.contains("malware scan")),
        "{e}"
    );
    let list = commit(&db.state, &agent("claude-ap"), "document.list", json!({}))
        .await
        .unwrap();
    assert_eq!(list["result"]["documents"], json!([]));
    assert!(
        objects.lock().unwrap().is_empty(),
        "infected left objects behind: {:?}",
        objects.lock().unwrap().keys().collect::<Vec<_>>()
    );
    db.drop().await;
}

#[tokio::test]
async fn remote_unavailable_and_busy_leave_no_document_row_or_object() {
    for mode in ["unavailable", "busy"] {
        let Some((db, objects, _hits)) = remote_db(mode).await else {
            return;
        };
        let e = upload(&db, "inv.docx", &docx("remote-down"))
            .await
            .unwrap_err();
        assert!(
            matches!(&e, CommandError::Invalid(m) if m.contains("try again")),
            "{mode}: {e}"
        );
        let list = commit(&db.state, &agent("claude-ap"), "document.list", json!({}))
            .await
            .unwrap();
        assert_eq!(list["result"]["documents"], json!([]), "{mode}");
        assert!(
            objects.lock().unwrap().is_empty(),
            "{mode} left objects behind"
        );
        db.drop().await;
    }
}

#[tokio::test]
async fn remote_preview_makes_no_call() {
    let Some((db, _objects, hits)) = remote_db("good").await else {
        return;
    };
    let input = json!({ "filename": "a.docx", "content_base64": b64(&docx("remote-preview")) });
    commands::run(
        &db.state,
        &person("robert"),
        "document.upload",
        input,
        Mode::Preview,
    )
    .await
    .unwrap();
    assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 0);
    db.drop().await;
}

#[tokio::test]
async fn an_unavailable_converter_email_attachment_was_not_read() {
    use payvy_server::inbound::Inbound;
    let Some(mut db) = db_with(Fake::failing(ConvertError::Unavailable)).await else {
        return;
    };
    db.state = db
        .state
        .clone()
        .with_inbound(Inbound::new("in.example.com", "test-secret-0123456789abcdef0123").unwrap());
    commit(&db.state, &person("robert"), "email.new_address", json!({}))
        .await
        .unwrap();
    let raw = format!(
        "From: V <v@example.com>\r\nTo: x@in.example.com\r\nSubject: Inv\r\n\
         Message-ID: <{}@example.com>\r\nContent-Type: multipart/mixed; boundary=\"b\"\r\n\r\n\
         --b\r\nContent-Type: text/plain\r\n\r\nAttached.\r\n\
         --b\r\nContent-Type: application/octet-stream\r\nContent-Disposition: attachment; filename=\"inv.docx\"\r\n\
         Content-Transfer-Encoding: base64\r\n\r\n{}\r\n--b--\r\n",
        uuid::Uuid::new_v4(),
        b64(&docx("email-down"))
    );
    let out = commit(
        &db.state,
        &agent("email"),
        "email.import",
        json!({ "raw_base64": b64(raw.as_bytes()) }),
    )
    .await
    .unwrap();
    assert_eq!(out["result"]["documents"].as_array().unwrap().len(), 0);
    let skipped = out["result"]["email"]["skipped"].as_array().unwrap();
    assert_eq!(skipped.len(), 1, "{out}");
    let reason = skipped[0]["reason"].as_str().unwrap();
    assert!(reason.contains("was not read"), "{reason}");
    assert!(reason.contains("upload it again"), "{reason}");
    db.drop().await;
}

#[tokio::test]
async fn a_portal_upload_when_the_converter_is_down_files_and_counts_nothing() {
    for error in [ConvertError::Unavailable, ConvertError::Busy] {
        let Some((db, contact)) = portal_db(Fake::failing(error)).await else {
            return;
        };
        let e = commit(
            &db.state,
            &contact,
            "portal.upload",
            json!({ "filename": "inv.docx", "content_base64": b64(&docx("portal-down")) }),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(&e, CommandError::Invalid(m) if m.contains("try again")),
            "{e}"
        );
        let uploads = commit(&db.state, &contact, "portal.uploads", json!({}))
            .await
            .unwrap();
        assert_eq!(uploads["result"]["uploads"], json!([]));
        assert_eq!(
            uploads["result"]["remaining_today"],
            uploads["result"]["files_per_day"]
        );
        db.drop().await;
    }
}
