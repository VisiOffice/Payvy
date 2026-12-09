//! Messages with a vendor, and the note a dispute shows them (issue #186).
//!
//! What a person writes on reject, void, or a dispute reason stays inside
//! the company. A message and a vendor note are the text written for the
//! vendor. A vendor's words are stored as text.

use std::sync::{Arc, Mutex};

use base64::Engine;
use payvy_server::auth::Auth;
use payvy_server::commands::{self, CommandError, Mode};
use payvy_server::mailer::{Mail, Mailer};
use payvy_server::notification_worker;
use payvy_server::portal::Portal;
use payvy_server::{Actor, AppState};
use serde_json::{Value, json};
use uuid::Uuid;

mod common;
use common::{TestDb, agent, bill, commit, person, vendor};

const PORTAL: &str = "https://vendors.example.com";

fn with_portal(state: AppState, sent: Arc<Mutex<Vec<Mail>>>) -> AppState {
    state
        .with_auth(Auth::new("https://app.example.com", Mailer::Memory(sent)))
        .with_portal(Portal::new(PORTAL).unwrap())
}

async fn db() -> Option<(TestDb, Arc<Mutex<Vec<Mail>>>)> {
    let db = TestDb::new().await?;
    let sent = Arc::new(Mutex::new(Vec::new()));
    let mut db = db;
    db.state = with_portal(db.state.clone(), sent.clone());
    portal(db.state.clone(), true).await;
    Some((db, sent))
}

async fn db_stored() -> Option<(TestDb, Arc<Mutex<Vec<Mail>>>)> {
    let db = TestDb::with_storage().await?;
    let sent = Arc::new(Mutex::new(Vec::new()));
    let mut db = db;
    db.state = with_portal(db.state.clone(), sent.clone());
    portal(db.state.clone(), true).await;
    Some((db, sent))
}

async fn portal(state: AppState, enabled: bool) {
    commit(
        &state,
        &person("robert"),
        "vendor_portal.configure",
        json!({ "enabled": enabled }),
    )
    .await
    .unwrap();
}

/// A vendor and one contact who can sign in.
async fn contact(state: &AppState, who: &Actor, name: &str, email: &str) -> (String, Actor) {
    let v = vendor(state, who, name).await;
    let c = commit(
        state,
        who,
        "vendor.contact_add",
        json!({ "vendor_id": v, "email": email, "name": "Pat" }),
    )
    .await
    .unwrap()["result"]["contact"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let actor = Actor::vendor_contact(who.org_id, v.parse().unwrap(), c.parse().unwrap());
    (v, actor)
}

fn message_mails(sent: &Arc<Mutex<Vec<Mail>>>) -> Vec<Mail> {
    sent.lock()
        .unwrap()
        .iter()
        .filter(|mail| mail.subject.contains("sent you a message"))
        .cloned()
        .collect()
}

async fn thread(state: &AppState, who: &Actor, bill_id: &str) -> Value {
    commit(state, who, "bill.messages", json!({ "bill_id": bill_id }))
        .await
        .unwrap()["result"]
        .clone()
}

async fn portal_thread(state: &AppState, who: &Actor, id: &str) -> Result<Value, CommandError> {
    commit(state, who, "portal.messages", json!({ "id": id }))
        .await
        .map(|out| out["result"].clone())
}

async fn invoice(state: &AppState, who: &Actor, id: &str) -> Value {
    commit(state, who, "portal.invoice", json!({ "id": id }))
        .await
        .unwrap()["result"]["invoice"]
        .clone()
}

async fn visible(state: &AppState, bill_id: &str) -> Value {
    commit(
        state,
        &person("robert"),
        "bill.get",
        json!({ "bill_id": bill_id }),
    )
    .await
    .unwrap()["result"]["visible_to_vendor"]
        .clone()
}

fn not_found(err: CommandError, what: &str) {
    match err {
        CommandError::NotFound(got) => assert_eq!(got, what),
        other => panic!("expected {what} not found, got {other}"),
    }
}

#[tokio::test]
async fn a_question_needs_attention_and_other_vendors_see_nothing() {
    let Some((db, _)) = db().await else { return };
    let (vendor_id, pat) = contact(
        &db.state,
        &person("robert"),
        "Quarry Supply",
        "pat@quarry.example",
    )
    .await;
    let (_, lee) = contact(
        &db.state,
        &person("robert"),
        "Granite Co",
        "lee@granite.example",
    )
    .await;
    let id = bill(&db.state, &person("robert"), &vendor_id, "Q-1", 10_000).await;

    let drafted = commit(
        &db.state,
        &agent("clerk"),
        "bill.message_draft",
        json!({ "bill_id": id, "body": "  hello vendor  " }),
    )
    .await
    .unwrap();
    assert_eq!(drafted["result"]["draft"]["body"], "hello vendor");
    let again = commit(
        &db.state,
        &agent("clerk"),
        "bill.message_draft",
        json!({ "bill_id": id, "body": "hello vendor" }),
    )
    .await
    .unwrap_err();
    assert!(matches!(again, CommandError::Conflict(_)), "{again}");
    for body in ["   ", "a\0b"] {
        let err = commit(
            &db.state,
            &person("robert"),
            "bill.message_draft",
            json!({ "bill_id": id, "body": body }),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, CommandError::Invalid(_)), "{err}");
    }
    let send = commit(
        &db.state,
        &agent("clerk"),
        "bill.message_send",
        json!({ "bill_id": id, "body": "hello vendor" }),
    )
    .await
    .unwrap_err();
    assert!(matches!(send, CommandError::PersonOnly(_)), "{send}");

    for who in [person("robert"), agent("clerk")] {
        for command in ["portal.messages", "portal.reply", "portal.attachment"] {
            let input = if command == "portal.attachment" {
                json!({ "document_id": Uuid::new_v4() })
            } else if command == "portal.reply" {
                json!({ "id": id, "body": "no" })
            } else {
                json!({ "id": id })
            };
            let err = commit(&db.state, &who, command, input).await.unwrap_err();
            assert!(
                matches!(err, CommandError::Forbidden(_)),
                "{who:?} {command}: {err}"
            );
        }
    }
    for command in ["bill.message_send", "bill.messages", "bill.message_draft"] {
        let err = commit(
            &db.state,
            &pat,
            command,
            json!({ "bill_id": id, "body": "no" }),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(err, CommandError::Forbidden(_)),
            "{command}: {err}"
        );
    }

    let before = invoice(&db.state, &pat, &id).await;
    assert_ne!(before["status"], "needs_attention");
    let preview = commands::run(
        &db.state,
        &person("robert"),
        "bill.message_send",
        json!({ "bill_id": id, "body": "PREVIEW-ONLY" }),
        Mode::Preview,
    )
    .await
    .unwrap();
    assert_eq!(preview["result"]["message"]["body"], "PREVIEW-ONLY");
    assert!(
        thread(&db.state, &person("robert"), &id).await["messages"]
            .as_array()
            .unwrap()
            .is_empty()
    );

    let words = "<script>alert(1)</script>";
    commit(
        &db.state,
        &person("robert"),
        "bill.message_send",
        json!({ "bill_id": id, "body": words }),
    )
    .await
    .unwrap();
    let company = thread(&db.state, &person("robert"), &id).await;
    assert!(company["draft"].is_null());
    assert_eq!(company["messages"].as_array().unwrap().len(), 1);
    let shown = portal_thread(&db.state, &pat, &id).await.unwrap();
    assert_eq!(shown["messages"][0]["body"], words);
    assert!(shown["messages"][0].get("author_actor").is_none());
    assert!(!shown.to_string().contains("robert"));
    let status = invoice(&db.state, &pat, &id).await;
    assert_eq!(status["status"], "needs_attention");
    assert_eq!(status["label"], "Needs your attention");
    assert_eq!(visible(&db.state, &id).await["status"], "needs_attention");

    let foreign = portal_thread(&db.state, &lee, &id).await.unwrap_err();
    let missing = portal_thread(&db.state, &pat, &Uuid::new_v4().to_string())
        .await
        .unwrap_err();
    assert_eq!(foreign.to_string(), missing.to_string());
    not_found(foreign, "invoice");

    let other_org = db.add_org().await;
    let them = Actor::administrator(other_org, "admin");
    let (their_vendor, _) = contact(&db.state, &them, "Elsewhere", "pat@elsewhere.example").await;
    let their_bill = bill(&db.state, &them, &their_vendor, "OTHER-1", 500).await;
    let crossed = portal_thread(&db.state, &pat, &their_bill)
        .await
        .unwrap_err();
    assert_eq!(crossed.to_string(), missing.to_string());
    let forged = Actor::vendor_contact(other_org, their_vendor.parse().unwrap(), Uuid::new_v4());
    let err = commit(
        &db.state,
        &forged,
        "portal.messages",
        json!({ "id": their_bill }),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, CommandError::Forbidden(_)), "{err}");

    let reply = commit(
        &db.state,
        &pat,
        "portal.reply",
        json!({ "id": id, "body": words }),
    )
    .await
    .unwrap();
    assert_eq!(reply["result"]["message"]["body"], words);
    assert_eq!(reply["result"]["message"]["yours"], true);
    let after = invoice(&db.state, &pat, &id).await;
    assert_ne!(after["status"], "needs_attention");
    commit(
        &db.state,
        &person("robert"),
        "bill.message_send",
        json!({ "bill_id": id, "body": words }),
    )
    .await
    .unwrap();
    let again_sent = thread(&db.state, &person("robert"), &id).await;
    let to_vendor = again_sent["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|row| row["direction"] == "to_vendor")
        .count();
    assert_eq!(to_vendor, 2);
    assert_eq!(
        invoice(&db.state, &pat, &id).await["status"],
        "needs_attention"
    );
    db.drop().await;
}

#[tokio::test]
async fn internal_reasons_stay_hidden_and_a_vendor_note_is_shown() {
    let Some((db, _)) = db().await else { return };
    let (vendor_id, contact) = contact(
        &db.state,
        &person("robert"),
        "Quarry Supply",
        "pat@quarry.example",
    )
    .await;
    let disputed = bill(&db.state, &person("robert"), &vendor_id, "D-1", 10_000).await;
    let rejected = bill(&db.state, &person("robert"), &vendor_id, "R-1", 4_000).await;
    commit(
        &db.state,
        &person("robert"),
        "bill.dispute",
        json!({
            "bill_id": disputed,
            "disputed_cents": 2_500,
            "reason": "SECRET-DISPUTE-REASON",
            "vendor_note": "please resend the count <b>today</b>"
        }),
    )
    .await
    .unwrap();
    commit(
        &db.state,
        &person("robert"),
        "bill.reject",
        json!({ "bill_id": rejected, "reason": "SECRET-REJECT-REASON" }),
    )
    .await
    .unwrap();

    let shown = invoice(&db.state, &contact, &disputed).await;
    assert_eq!(shown["status"], "needs_attention");
    assert_eq!(shown["withheld_cents"], 2_500);
    assert_eq!(shown["vendor_note"], "please resend the count <b>today</b>");
    let text = shown.to_string();
    assert!(!text.contains("SECRET-DISPUTE-REASON"), "{text}");
    assert!(shown.get("reason").is_none());
    let messages = portal_thread(&db.state, &contact, &disputed).await.unwrap();
    assert_eq!(messages["dispute"]["withheld_cents"], 2_500);
    assert_eq!(
        messages["dispute"]["vendor_note"],
        "please resend the count <b>today</b>"
    );
    assert!(!messages.to_string().contains("SECRET-DISPUTE-REASON"));
    assert!(messages["dispute"].get("reason").is_none());

    commit(
        &db.state,
        &contact,
        "portal.reply",
        json!({ "id": disputed, "body": "the count is 12" }),
    )
    .await
    .unwrap();
    assert_eq!(
        invoice(&db.state, &contact, &disputed).await["status"],
        "needs_attention"
    );

    let refused = invoice(&db.state, &contact, &rejected).await;
    assert_eq!(refused["status"], "not_payable");
    assert!(!refused.to_string().contains("SECRET-REJECT-REASON"));
    assert!(refused.get("vendor_note").is_none());
    db.drop().await;
}

#[tokio::test]
async fn a_notice_omits_the_words_and_a_cancelled_one_is_not_resent() {
    let Some((db, sent)) = db().await else { return };
    let (vendor_id, _) = contact(
        &db.state,
        &person("robert"),
        "Quarry Supply",
        "pat@quarry.example",
    )
    .await;
    let id = bill(&db.state, &person("robert"), &vendor_id, "N-1", 10_000).await;
    let words = "LINER-WORDS-SECRET <script>";
    let sent_message = commit(
        &db.state,
        &person("robert"),
        "bill.message_send",
        json!({ "bill_id": id, "body": words }),
    )
    .await
    .unwrap();
    let notice_id = sent_message["result"]["notices"][0].as_str().unwrap();
    let preview = commands::run(
        &db.state,
        &agent("notifications"),
        "bill.message_deliver",
        json!({ "notice_id": notice_id }),
        Mode::Preview,
    )
    .await
    .unwrap();
    assert_eq!(preview["result"]["would_send"], true);
    assert!(!preview.to_string().contains(words));
    assert!(message_mails(&sent).is_empty());
    assert_eq!(
        thread(&db.state, &person("robert"), &id).await["notices"][0]["status"],
        "queued"
    );

    notification_worker::tick(&db.state).await.unwrap();
    let mails = message_mails(&sent);
    assert_eq!(mails.len(), 1, "{mails:?}");
    let mail = &mails[0];
    assert!(mail.text.contains("Default"), "{}", mail.text);
    assert!(mail.text.contains("N-1"), "{}", mail.text);
    assert!(
        mail.text
            .contains("https://vendors.example.com/portal/sign-in"),
        "{}",
        mail.text
    );
    assert!(!mail.text.contains(words), "{}", mail.text);
    assert!(!mail.text.contains("#token="), "{}", mail.text);
    let html = mail.html.clone().unwrap_or_default();
    assert!(!html.contains(words), "{html}");
    assert!(!html.contains("#token="), "{html}");
    assert_eq!(
        thread(&db.state, &person("robert"), &id).await["notices"][0]["status"],
        "sent"
    );

    let second = bill(&db.state, &person("robert"), &vendor_id, "N-2", 2_000).await;
    let queued = commit(
        &db.state,
        &person("robert"),
        "bill.message_send",
        json!({ "bill_id": second, "body": "cancel this notice" }),
    )
    .await
    .unwrap();
    portal(db.state.clone(), false).await;
    notification_worker::tick(&db.state).await.unwrap();
    assert_eq!(message_mails(&sent).len(), 1);
    let notices = thread(&db.state, &person("robert"), &second).await;
    assert_eq!(notices["messages"][0]["body"], "cancel this notice");
    assert_eq!(notices["notices"][0]["status"], "cancelled");
    assert_eq!(notices["notices"][0]["reason"], "portal_off");
    let off = commit(
        &db.state,
        &person("robert"),
        "bill.message_send",
        json!({ "bill_id": second, "body": "WHILE-OFF" }),
    )
    .await
    .unwrap_err();
    assert!(matches!(off, CommandError::Conflict(_)), "{off}");
    assert!(
        !thread(&db.state, &person("robert"), &second)
            .await
            .to_string()
            .contains("WHILE-OFF")
    );
    let drafted = commit(
        &db.state,
        &agent("clerk"),
        "bill.message_draft",
        json!({ "bill_id": second, "body": "a draft while off" }),
    )
    .await
    .unwrap();
    assert_eq!(drafted["result"]["draft"]["body"], "a draft while off");

    portal(db.state.clone(), true).await;
    notification_worker::tick(&db.state).await.unwrap();
    assert_eq!(
        message_mails(&sent).len(),
        1,
        "a cancelled notice is not sent later"
    );
    assert_eq!(
        thread(&db.state, &person("robert"), &second).await["notices"][0]["status"],
        "cancelled"
    );
    let _ = queued;
    db.drop().await;
}

#[tokio::test]
async fn a_reply_files_a_credit_memo_and_sends_a_corrected_invoice_to_the_inbox() {
    let Some((db, _)) = db_stored().await else {
        return;
    };
    let (_, other) = contact(
        &db.state,
        &person("robert"),
        "Granite Co",
        "lee@granite.example",
    )
    .await;
    let (vendor_id, contact) = contact(
        &db.state,
        &person("robert"),
        "Quarry Supply",
        "pat@quarry.example",
    )
    .await;
    let memo_bill = bill(&db.state, &person("robert"), &vendor_id, "MEMO-1", 10_000).await;
    let revised = bill(&db.state, &person("robert"), &vendor_id, "REV-1", 10_000).await;

    // A file on a reply is an upload: refused until the company takes them.
    let refused = commit(
        &db.state,
        &contact,
        "portal.reply",
        json!({ "id": memo_bill, "body": "attached", "attachments": [{
            "filename": "memo.pdf",
            "content_base64": base64::engine::general_purpose::STANDARD.encode(b"%PDF-1.4\n% early\n%%EOF\n"),
            "kind": "file",
        }] }),
    )
    .await
    .unwrap_err();
    assert!(matches!(refused, CommandError::Forbidden(_)), "{refused}");
    let none = portal_thread(&db.state, &contact, &memo_bill)
        .await
        .unwrap();
    assert!(none["messages"].as_array().unwrap().is_empty());
    commit(
        &db.state,
        &person("robert"),
        "vendor_portal.configure_uploads",
        json!({ "accept_uploads": true, "files_per_day": 4 }),
    )
    .await
    .unwrap();

    let memo = reply_file(
        &db,
        &contact,
        &memo_bill,
        "credit-memo.pdf",
        "memo-a",
        "credit_memo",
    )
    .await;
    assert!(memo.get("arrival").is_none());
    let got = commit(
        &db.state,
        &person("robert"),
        "bill.get",
        json!({ "bill_id": memo_bill }),
    )
    .await
    .unwrap();
    assert!(got["result"]["pending_revision"].is_null());
    assert!(got["result"].to_string().contains("credit-memo.pdf"));
    let credits = commit(
        &db.state,
        &person("robert"),
        "credit.list",
        json!({ "vendor_id": vendor_id }),
    )
    .await
    .unwrap();
    assert!(credits["result"]["credits"].as_array().unwrap().is_empty());

    // A corrected invoice is read like any invoice that arrives: it goes
    // to the inbox, and nothing on the bill changes until a person files it.
    let corrected = reply_file(
        &db,
        &contact,
        &revised,
        "revised.pdf",
        "revised-b",
        "corrected_invoice",
    )
    .await;
    assert_eq!(corrected["corrected_invoice_received"], true);
    assert!(corrected.get("arrival").is_none());
    assert_eq!(
        corrected["message"]["attachments"][0]["kind"],
        "corrected_invoice"
    );
    let unchanged = commit(
        &db.state,
        &person("robert"),
        "bill.get",
        json!({ "bill_id": revised }),
    )
    .await
    .unwrap();
    assert!(unchanged["result"]["pending_revision"].is_null());
    assert!(!unchanged["result"].to_string().contains("revised.pdf"));
    assert_eq!(
        invoice(&db.state, &contact, &revised).await["amount_cents"],
        10_000
    );
    let typed = commit(
        &db.state,
        &contact,
        "portal.reply",
        json!({ "id": revised, "body": "attached", "attachments": [{
            "filename": "typed.pdf",
            "content_base64": base64::engine::general_purpose::STANDARD.encode(b"%PDF-1.4\n% typed\n%%EOF\n"),
            "kind": "corrected_invoice",
            "amount_cents": 1,
        }] }),
    )
    .await
    .unwrap_err();
    assert!(matches!(typed, CommandError::Invalid(_)), "{typed}");

    // The same file again is not filed twice; the reply still goes and
    // links the copy this vendor sent before.
    let again = reply_file(
        &db,
        &contact,
        &memo_bill,
        "credit-memo.pdf",
        "memo-a",
        "credit_memo",
    )
    .await;
    assert_eq!(again["message"]["attachments"].as_array().unwrap().len(), 1);
    let got = commit(
        &db.state,
        &person("robert"),
        "bill.get",
        json!({ "bill_id": memo_bill }),
    )
    .await
    .unwrap();
    assert_eq!(
        got["result"]["supporting_documents"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let history = got["result"]["history"].to_string();
    assert!(history.contains("bill.document_attached"), "{history}");

    // Three files are used; the limit is four, so two more are too many.
    let pdf = |tag: &str| {
        json!({
            "filename": format!("{tag}.pdf"),
            "content_base64": base64::engine::general_purpose::STANDARD
                .encode(format!("%PDF-1.4\n% {tag}\n%%EOF\n").as_bytes()),
            "kind": "file",
        })
    };
    let over = commit(
        &db.state,
        &contact,
        "portal.reply",
        json!({ "id": memo_bill, "body": "more", "attachments": [pdf("x1"), pdf("x2")] }),
    )
    .await
    .unwrap_err();
    assert!(matches!(over, CommandError::RateLimited(_)), "{over}");

    // A rejected invoice takes words, not files.
    let closed = bill(&db.state, &person("robert"), &vendor_id, "CLOSED-1", 700).await;
    commit(
        &db.state,
        &person("robert"),
        "bill.reject",
        json!({ "bill_id": closed, "reason": "SECRET-REJECT-REASON" }),
    )
    .await
    .unwrap();
    let refused = commit(
        &db.state,
        &contact,
        "portal.reply",
        json!({ "id": closed, "body": "see this", "attachments": [pdf("x3")] }),
    )
    .await
    .unwrap_err();
    assert!(matches!(refused, CommandError::Conflict(_)), "{refused}");
    commit(
        &db.state,
        &contact,
        "portal.reply",
        json!({ "id": closed, "body": "why was this rejected?" }),
    )
    .await
    .unwrap();

    let company_file = upload(&db, "%PDF-1.4\n% company\n%%EOF\n").await;
    let loose = upload(&db, "%PDF-1.4\n% loose\n%%EOF\n").await;
    // Only a file on this bill can go to the vendor.
    let stray = commit(
        &db.state,
        &person("robert"),
        "bill.message_send",
        json!({ "bill_id": memo_bill, "body": "see the file", "document_ids": [company_file] }),
    )
    .await
    .unwrap_err();
    assert!(matches!(stray, CommandError::Invalid(_)), "{stray}");
    commit(
        &db.state,
        &person("robert"),
        "bill.attach_document",
        json!({ "bill_id": memo_bill, "document_id": company_file }),
    )
    .await
    .unwrap();
    commit(
        &db.state,
        &person("robert"),
        "bill.message_send",
        json!({ "bill_id": memo_bill, "body": "see the file", "document_ids": [company_file] }),
    )
    .await
    .unwrap();
    let shown = portal_thread(&db.state, &contact, &memo_bill)
        .await
        .unwrap();
    let last = shown["messages"].as_array().unwrap().last().unwrap();
    assert_eq!(last["body"], "see the file");
    let document_id = last["attachments"][0]["document_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let link = commit(
        &db.state,
        &contact,
        "portal.attachment",
        json!({ "document_id": document_id }),
    )
    .await
    .unwrap();
    assert!(
        link["result"]["download_url"]
            .as_str()
            .unwrap()
            .starts_with("http")
    );
    assert!(link["result"].get("storage_key").is_none());
    let hidden = commit(
        &db.state,
        &contact,
        "portal.attachment",
        json!({ "document_id": loose }),
    )
    .await
    .unwrap_err();
    let stranger = commit(
        &db.state,
        &other,
        "portal.attachment",
        json!({ "document_id": document_id }),
    )
    .await
    .unwrap_err();
    assert_eq!(hidden.to_string(), stranger.to_string());
    not_found(hidden, "document");
    db.drop().await;
}

async fn reply_file(
    db: &TestDb,
    who: &Actor,
    bill_id: &str,
    filename: &str,
    tag: &str,
    kind: &str,
) -> Value {
    let bytes = format!("%PDF-1.4\n% {tag}\n%%EOF\n");
    let file = json!({
        "filename": filename,
        "content_base64": base64::engine::general_purpose::STANDARD.encode(bytes.as_bytes()),
        "kind": kind,
    });
    commit(
        &db.state,
        who,
        "portal.reply",
        json!({ "id": bill_id, "body": "attached", "attachments": [file] }),
    )
    .await
    .unwrap()["result"]
        .clone()
}

async fn upload(db: &TestDb, bytes: &str) -> String {
    commit(
        &db.state,
        &person("robert"),
        "document.upload",
        json!({
            "filename": "note.pdf",
            "content_base64": base64::engine::general_purpose::STANDARD.encode(bytes.as_bytes()),
        }),
    )
    .await
    .unwrap()["result"]["id"]
        .as_str()
        .unwrap()
        .to_owned()
}

fn eicar(bytes: &[u8]) -> payvy_server::scan::Verdict {
    if bytes.windows(5).any(|w| w == b"EICAR") {
        payvy_server::scan::Verdict::Infected("Eicar-Test-Signature".into())
    } else {
        payvy_server::scan::Verdict::Clean
    }
}

#[tokio::test]
async fn a_file_the_scan_refuses_is_recorded_and_the_words_still_go() {
    let Some((mut db, _)) = db_stored().await else {
        return;
    };
    db.state = db
        .state
        .clone()
        .with_scanner(payvy_server::scan::Scanner::Rule(eicar));
    let (vendor_id, contact) = contact(
        &db.state,
        &person("robert"),
        "Quarry Supply",
        "pat@quarry.example",
    )
    .await;
    let id = bill(&db.state, &person("robert"), &vendor_id, "SCAN-1", 900).await;
    commit(
        &db.state,
        &person("robert"),
        "vendor_portal.configure_uploads",
        json!({ "accept_uploads": true, "files_per_day": 1 }),
    )
    .await
    .unwrap();
    let bad = json!({
        "filename": "bad.pdf",
        "content_base64": base64::engine::general_purpose::STANDARD.encode(b"%PDF-1.4\n% EICAR\n%%EOF\n"),
        "kind": "file",
    });
    let sent = commit(
        &db.state,
        &contact,
        "portal.reply",
        json!({ "id": id, "body": "here it is", "attachments": [bad.clone()] }),
    )
    .await
    .unwrap();
    assert_eq!(sent["result"]["not_accepted"], json!(["bad.pdf"]));
    assert!(!sent.to_string().contains("Eicar"));
    assert!(
        sent["result"]["message"]["attachments"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    let shown = portal_thread(&db.state, &contact, &id).await.unwrap();
    assert_eq!(shown["messages"][0]["body"], "here it is");
    let got = commit(
        &db.state,
        &person("robert"),
        "bill.get",
        json!({ "bill_id": id }),
    )
    .await
    .unwrap();
    assert!(
        got["result"]["supporting_documents"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    // The refused file counted: the day's one file is used up.
    let over = commit(
        &db.state,
        &contact,
        "portal.reply",
        json!({ "id": id, "body": "again", "attachments": [bad] }),
    )
    .await
    .unwrap_err();
    assert!(matches!(over, CommandError::RateLimited(_)), "{over}");
    db.drop().await;
}
