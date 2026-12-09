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

/// The fake converter's PDF: unique per original, so different files do not
/// collide on the PDF hash.
fn converted_pdf(original: &[u8]) -> Vec<u8> {
    format!("%PDF-1.4\n% converted {}\n%%EOF\n", original.len()).into_bytes()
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
