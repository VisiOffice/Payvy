//! Request workflows and requests (docs/requests.md): the new- and
//! existing-vendor lifecycles, send-back and resubmission, version pinning,
//! and strict Vendor owner isolation.

mod common;
use base64::Engine;
use common::*;
use payvy_server::{
    Actor,
    commands::{self, CommandError, Mode},
};
use payvy_store::DEFAULT_ORG;
use serde_json::{Value, json};
use uuid::Uuid;

fn member(name: &str) -> Actor {
    Actor::person(DEFAULT_ORG, name)
}

async fn add(db: &TestDb, name: &str, roles: Value) {
    commit(
        &db.state,
        &person("operator"),
        "person.add",
        json!({"name": name, "actor": name, "email": format!("{name}@example.com"), "roles": roles}),
    )
    .await
    .unwrap();
}

/// frank (Admin), pat (Payment releaser), cora (Approver), and three
/// Vendor owners: olive and otto (requesters), ivan (IT reviewer).
async fn company(db: &TestDb) {
    add(db, "frank", json!(["admin"])).await;
    add(db, "pat", json!(["payment_releaser"])).await;
    add(db, "cora", json!(["approver"])).await;
    add(db, "olive", json!(["vendor_owner"])).await;
    add(db, "otto", json!(["vendor_owner"])).await;
    add(db, "ivan", json!(["vendor_owner"])).await;
}

fn new_vendor_def(require_w9: bool) -> Value {
    let mut sections = vec![json!({
        "id": "data", "title": "Data and security",
        "fields": [
            {"id": "confidential", "label": "Confidential data?", "type": "yes_no", "required": true},
            {"id": "nda", "label": "NDA", "type": "notice", "text": "Attach a signed NDA.",
             "show_when": {"field": "confidential", "op": "eq", "value": true}}
        ]
    })];
    if require_w9 {
        sections.insert(0, json!({
            "id": "docs", "title": "Documents",
            "fields": [{"id": "w9", "label": "W-9", "type": "file", "doc_kind": "w9", "required": true}]
        }));
    }
    json!({
        "require_amount": true,
        "sections": sections,
        "steps": [
            {"id": "security", "label": "Security review", "approvers": ["ivan"],
             "when": {"field": "confidential", "op": "eq", "value": true}},
            {"id": "finance", "label": "Finance"},
            {"id": "cfo", "label": "CFO", "approvers": ["cora"], "min_amount_cents": 1_000_000}
        ],
        "complete": {"mode": "manual", "require_w9": require_w9}
    })
}

async fn save(db: &TestDb, family: Option<&str>, outcome: &str, def: Value) -> Value {
    let mut input = json!({"name": "New vendor", "outcome": outcome, "definition": def});
    if let Some(f) = family {
        input["family_id"] = json!(f);
    }
    commit(&db.state, &member("frank"), "request_workflow.save", input)
        .await
        .unwrap()["result"]["workflow"]
        .clone()
}

fn core(name: &str, cents: i64) -> Value {
    json!({"purpose": "Design agency for the launch", "expected_amount_cents": cents,
           "spend_kind": "one_time", "vendor_name": name, "email": format!("ap@{}.com", name.to_lowercase()),
           "account_number": "C-77", "terms_days": 30, "preferred_method": "ach"})
}

async fn run(db: &TestDb, who: &str, name: &str, input: Value) -> Result<Value, CommandError> {
    commit(&db.state, &member(who), name, input)
        .await
        .map(|v| v["result"].clone())
}

fn pdf(tag: &str) -> String {
    base64::engine::general_purpose::STANDARD
        .encode(format!("%PDF-1.4\n% w9 {tag}\n%%EOF\n").as_bytes())
}

#[tokio::test]
async fn a_new_vendor_request_goes_through_review_and_send_back_to_a_vendor() {
    let Some(db) = TestDb::with_storage().await else {
        return;
    };
    company(&db).await;
    let wf = save(&db, None, "new_vendor", new_vendor_def(true)).await;
    assert_eq!(wf["version"], 1);

    // olive drafts it; a draft can be incomplete.
    let r = run(
        &db,
        "olive",
        "request.create",
        json!({"workflow_id": wf["id"], "core": core("Acme", 50_000)}),
    )
    .await
    .unwrap();
    let id = r["request"]["id"].as_str().unwrap().to_owned();
    assert_eq!(r["request"]["lifecycle"], "draft");
    assert_eq!(r["request"]["owner_actor"], "olive");
    let mut missing: Vec<&str> = r["problems"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["field"].as_str().unwrap())
        .collect();
    missing.sort();
    assert_eq!(missing, ["confidential", "w9"]);
    // Submitting with the W-9 missing says what's missing.
    let e = run(&db, "olive", "request.submit", json!({"request_id": id}))
        .await
        .unwrap_err();
    assert!(e.to_string().contains("w9"), "{e}");

    // Bank details have no place in a request.
    let e = run(
        &db,
        "olive",
        "request.update",
        json!({"request_id": id, "core": {"routing_number": "021000021"}}),
    )
    .await
    .unwrap_err();
    assert!(matches!(e, CommandError::Invalid(_)), "{e}");

    run(
        &db,
        "olive",
        "request.update",
        json!({"request_id": id, "answers": {"confidential": true}}),
    )
    .await
    .unwrap();
    let up = run(&db, "olive", "request.upload_document",
        json!({"request_id": id, "filename": "w9.pdf", "content_base64": pdf("acme"), "kind": "w9", "field_id": "w9"}))
        .await
        .unwrap();
    assert_eq!(up["document"]["kind"], "w9");
    assert_eq!(up["problems"], json!([]));

    let r = run(&db, "olive", "request.submit", json!({"request_id": id}))
        .await
        .unwrap();
    assert_eq!(r["request"]["lifecycle"], "submitted");
    // Confidential: security first; under $10,000: CFO skipped.
    assert_eq!(r["progress"]["active_step"], "security");
    assert_eq!(r["progress"]["steps"][2]["state"], "skipped");

    // ivan, a Vendor owner alone, reviews the step he's named on.
    let inbox = run(&db, "ivan", "inbox.get", json!({})).await.unwrap();
    assert_eq!(inbox["requests"].as_array().unwrap().len(), 1);
    assert_eq!(inbox["bills"], json!([]));
    // A stale screen can't approve the wrong step.
    assert!(matches!(
        run(
            &db,
            "pat",
            "request.approve",
            json!({"request_id": id, "step_id": "finance"})
        )
        .await,
        Err(CommandError::Conflict(_))
    ));
    run(
        &db,
        "ivan",
        "request.approve",
        json!({"request_id": id, "step_id": "security"}),
    )
    .await
    .unwrap();

    // Finance sends it back; olive fixes it and resubmits: approvals restart.
    let r = run(
        &db,
        "pat",
        "request.send_back",
        json!({"request_id": id, "note": "Use the remittance address"}),
    )
    .await
    .unwrap();
    assert_eq!(r["request"]["lifecycle"], "sent_back");
    let inbox = run(&db, "olive", "inbox.get", json!({})).await.unwrap();
    assert_eq!(
        inbox["requests_sent_back"][0]["sent_back_note"],
        "Use the remittance address"
    );
    run(
        &db,
        "olive",
        "request.update",
        json!({"request_id": id, "core": {"email": "remit@acme.com"}}),
    )
    .await
    .unwrap();
    let r = run(&db, "olive", "request.submit", json!({"request_id": id}))
        .await
        .unwrap();
    assert_eq!(r["request"]["revision"], 2);
    assert_eq!(r["progress"]["active_step"], "security");
    assert_eq!(
        r["approvals"].as_array().unwrap().len(),
        1,
        "revision 1's approval stays on record"
    );

    run(
        &db,
        "ivan",
        "request.approve",
        json!({"request_id": id, "step_id": "security"}),
    )
    .await
    .unwrap();
    let r = run(
        &db,
        "pat",
        "request.approve",
        json!({"request_id": id, "step_id": "finance"}),
    )
    .await
    .unwrap();
    assert_eq!(r["progress"]["approved"], true);
    assert_eq!(
        r["request"]["lifecycle"], "submitted",
        "manual: waits to be completed"
    );

    // The requester can't complete it; finance can, adjusting the name.
    assert!(matches!(
        run(&db, "olive", "request.complete", json!({"request_id": id})).await,
        Err(CommandError::Forbidden(_))
    ));
    let done = commit(
        &db.state,
        &member("frank"),
        "request.complete",
        json!({"request_id": id, "vendor_name": "Acme Design LLC"}),
    )
    .await
    .unwrap();
    assert!(
        done["events"]
            .as_array()
            .unwrap()
            .contains(&json!("vendor.created"))
    );
    assert!(
        done["events"]
            .as_array()
            .unwrap()
            .contains(&json!("request.completed"))
    );
    let r = &done["result"];
    assert_eq!(r["request"]["lifecycle"], "completed");
    let vendor_id = r["request"]["vendor_id"].as_str().unwrap().to_owned();
    assert_eq!(r["next"]["invite_payee"]["email"], "remit@acme.com");

    // The vendor is olive's, with its W-9 and account number.
    let v = run(&db, "frank", "vendor.get", json!({"vendor_id": vendor_id}))
        .await
        .unwrap();
    assert_eq!(v["vendor"]["name"], "Acme Design LLC");
    assert_eq!(v["vendor"]["owner_actor"], "olive");
    assert_eq!(v["accounts"][0]["account_number"], "C-77");
    assert_eq!(v["documents"][0]["kind"], "w9");
    let mine = run(&db, "olive", "vendor.list", json!({})).await.unwrap();
    assert_eq!(mine["scope"], "owned");
    assert_eq!(mine["vendors"].as_array().unwrap().len(), 1);
    assert_eq!(mine["vendors"][0]["payment_setup"], "not_set");
    db.drop().await;
}

#[tokio::test]
async fn a_vendor_owner_sees_only_their_own_vendors_and_requests() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    company(&db).await;
    let ops = person("operator");
    let theirs = vendor(&db.state, &ops, "Otto's vendor").await;
    let mine = vendor(&db.state, &ops, "Olive's vendor").await;
    let company_only = vendor(&db.state, &ops, "Company vendor").await;
    for (v, owner) in [(&theirs, "otto"), (&mine, "olive")] {
        commit(
            &db.state,
            &member("frank"),
            "vendor.update",
            json!({"vendor_id": v, "owner_actor": owner}),
        )
        .await
        .unwrap();
    }
    let _ = company_only;

    let list = run(&db, "olive", "vendor.list", json!({})).await.unwrap();
    let names: Vec<&str> = list["vendors"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["Olive's vendor"]);
    assert!(
        list["vendors"][0].get("open_cents").is_none(),
        "no company figures"
    );
    let got = run(&db, "olive", "vendor.get", json!({"vendor_id": mine}))
        .await
        .unwrap();
    assert!(
        got.get("payees").is_none()
            && got.get("card_charges").is_none()
            && got.get("auto_pay_limit").is_none()
    );
    // Someone else's vendor doesn't exist, as far as olive can tell.
    assert!(matches!(
        run(&db, "olive", "vendor.get", json!({"vendor_id": theirs})).await,
        Err(CommandError::NotFound(_))
    ));
    for name in [
        "bill.list",
        "document.list",
        "bank.get",
        "event.list",
        "person.list",
        "po.list",
    ] {
        assert!(
            matches!(
                run(&db, "olive", name, json!({})).await,
                Err(CommandError::Forbidden(_))
            ),
            "{name}"
        );
    }
    // Full roles still see every vendor.
    let all = run(&db, "cora", "vendor.list", json!({})).await.unwrap();
    assert_eq!(all["vendors"].as_array().unwrap().len(), 3);

    // Requests: otto's is invisible to olive; picking otto's vendor is too.
    let wf = save(
        &db,
        None,
        "existing_vendor",
        json!({"steps": [{"id": "finance", "label": "Finance"}]}),
    )
    .await;
    let otto = run(&db, "otto", "request.create",
        json!({"workflow_id": wf["id"], "core": {"purpose": "Renewal", "spend_kind": "recurring", "vendor_id": theirs}}))
        .await
        .unwrap();
    let otto_id = otto["request"]["id"].as_str().unwrap();
    run(
        &db,
        "otto",
        "request.submit",
        json!({"request_id": otto_id}),
    )
    .await
    .unwrap();
    assert!(matches!(
        run(&db, "olive", "request.get", json!({"request_id": otto_id})).await,
        Err(CommandError::NotFound(_))
    ));
    assert_eq!(
        run(&db, "olive", "request.list", json!({})).await.unwrap()["requests"],
        json!([])
    );
    assert!(matches!(
        run(&db, "olive", "request.create",
            json!({"workflow_id": wf["id"], "core": {"purpose": "x", "spend_kind": "one_time", "vendor_id": theirs}}))
            .await,
        Err(CommandError::NotFound(_))
    ));
    // The people picker gives names only.
    let people = run(&db, "olive", "request.people", json!({}))
        .await
        .unwrap();
    assert!(people["people"][0].get("email").is_none());
    assert!(people["people"][0].get("roles").is_none());
    // A finance reviewer sees and completes it; the vendor stays otto's.
    run(
        &db,
        "pat",
        "request.approve",
        json!({"request_id": otto_id, "step_id": "finance"}),
    )
    .await
    .unwrap();
    let r = run(
        &db,
        "pat",
        "request.complete",
        json!({"request_id": otto_id}),
    )
    .await
    .unwrap();
    assert_eq!(r["request"]["vendor_id"], json!(theirs));
    db.drop().await;
}

#[tokio::test]
async fn people_review_and_agents_only_prepare() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    company(&db).await;
    let wf = save(&db, None, "new_vendor", new_vendor_def(false)).await;
    let bot = agent("claude");
    // An agent drafts for a person...
    let draft = commit(&db.state, &bot, "request.create",
        json!({"workflow_id": wf["id"], "core": {"owner_actor": "olive", "purpose": "x", "spend_kind": "one_time",
               "expected_amount_cents": 100, "vendor_name": "Bot Co", "email": "ap@bot.co"},
               "answers": {"confidential": false}}))
        .await
        .unwrap();
    let id = draft["result"]["request"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    // ...but never submits, approves or saves a workflow.
    for (name, input) in [
        ("request.submit", json!({"request_id": id})),
        (
            "request.approve",
            json!({"request_id": id, "step_id": "finance"}),
        ),
        (
            "request_workflow.save",
            json!({"name": "x", "outcome": "new_vendor", "definition": {"steps": [{"id": "a", "label": "A"}]}}),
        ),
    ] {
        assert!(
            matches!(
                commit(&db.state, &bot, name, input).await,
                Err(CommandError::PersonOnly(_))
            ),
            "{name}"
        );
    }
    assert!(matches!(
        commit(
            &db.state,
            &bot,
            "request.create",
            json!({"workflow_id": wf["id"], "submit": true})
        )
        .await,
        Err(CommandError::PersonOnly(_))
    ));
    // olive, the owner, submits it, and so can't review it herself.
    run(&db, "olive", "request.submit", json!({"request_id": id}))
        .await
        .unwrap();
    // frank is an Admin in the open pool: he may.
    let e = run(
        &db,
        "cora",
        "request.approve",
        json!({"request_id": id, "step_id": "finance"}),
    )
    .await
    .unwrap_err();
    assert!(
        matches!(e, CommandError::Forbidden(_)),
        "an Approver isn't in an open step's pool: {e}"
    );
    run(
        &db,
        "frank",
        "request.approve",
        json!({"request_id": id, "step_id": "finance"}),
    )
    .await
    .unwrap();

    // A requester never approves their own request.
    let own = run(&db, "pat", "request.create",
        json!({"workflow_id": wf["id"], "submit": true, "core": {"purpose": "x", "spend_kind": "one_time",
               "expected_amount_cents": 100, "vendor_name": "Pat Co", "email": "ap@patco.com"},
               "answers": {"confidential": false}}))
        .await
        .unwrap();
    let e = run(
        &db,
        "pat",
        "request.approve",
        json!({"request_id": own["request"]["id"], "step_id": "finance"}),
    )
    .await
    .unwrap_err();
    assert!(e.to_string().contains("someone else reviews it"), "{e}");
    db.drop().await;
}

#[tokio::test]
async fn requests_keep_the_version_they_started_under() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    company(&db).await;
    let v1 = save(
        &db,
        None,
        "existing_vendor",
        json!({"steps": [{"id": "finance", "label": "Finance"}]}),
    )
    .await;
    let family = v1["family_id"].as_str().unwrap().to_owned();
    let v = vendor(&db.state, &person("operator"), "Renew Co").await;
    let r = run(
        &db,
        "frank",
        "request.create",
        json!({"workflow_id": v1["id"], "submit": true,
               "core": {"purpose": "Renewal", "spend_kind": "recurring", "vendor_id": v}}),
    )
    .await
    .unwrap();
    let id = r["request"]["id"].as_str().unwrap().to_owned();

    // Saving the same thing changes nothing, and says so.
    assert!(matches!(
        commit(
            &db.state,
            &member("frank"),
            "request_workflow.save",
            json!({"family_id": family, "name": "New vendor", "outcome": "existing_vendor",
                   "definition": {"steps": [{"id": "finance", "label": "Finance"}]}})
        )
        .await,
        Err(CommandError::Conflict(_))
    ));
    let v2 = save(&db, Some(&family), "existing_vendor",
        json!({"steps": [{"id": "legal", "label": "Legal", "approvers": ["ivan"]}, {"id": "finance", "label": "Finance"}]}))
        .await;
    assert_eq!(v2["version"], 2);
    // In flight: still v1's single step.
    let got = run(&db, "frank", "request.get", json!({"request_id": id}))
        .await
        .unwrap();
    assert_eq!(got["workflow"]["version"], 1);
    assert_eq!(got["progress"]["active_step"], "finance");
    // New requests start under v2, whichever id they name.
    let r2 = run(
        &db,
        "pat",
        "request.create",
        json!({"workflow_id": v1["id"]}),
    )
    .await
    .unwrap();
    assert_eq!(r2["workflow"]["version"], 2);

    // Archived: nothing new starts, the request in flight finishes.
    run(
        &db,
        "frank",
        "request_workflow.archive",
        json!({"workflow_id": family}),
    )
    .await
    .unwrap();
    assert!(matches!(
        run(&db, "pat", "request.create", json!({"workflow_id": family})).await,
        Err(CommandError::Conflict(_))
    ));
    assert_eq!(
        run(&db, "pat", "request_workflow.list", json!({}))
            .await
            .unwrap()["workflows"],
        json!([])
    );
    run(
        &db,
        "pat",
        "request.approve",
        json!({"request_id": id, "step_id": "finance"}),
    )
    .await
    .unwrap();
    let done = run(&db, "pat", "request.complete", json!({"request_id": id}))
        .await
        .unwrap();
    assert_eq!(done["request"]["lifecycle"], "completed");
    db.drop().await;
}

#[tokio::test]
async fn an_automatic_final_step_runs_the_outcome_with_the_last_approval() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    company(&db).await;
    let wf = save(
        &db,
        None,
        "new_vendor",
        json!({"steps": [{"id": "finance", "label": "Finance"}], "complete": {"mode": "auto"}}),
    )
    .await;
    let r = run(
        &db,
        "olive",
        "request.create",
        json!({"workflow_id": wf["id"], "submit": true, "core": core("Quick", 1_000)}),
    )
    .await
    .unwrap();
    let id = r["request"]["id"].as_str().unwrap();
    let done = commit(
        &db.state,
        &member("pat"),
        "request.approve",
        json!({"request_id": id, "step_id": "finance"}),
    )
    .await
    .unwrap();
    assert_eq!(done["result"]["request"]["lifecycle"], "completed");
    assert!(
        done["events"]
            .as_array()
            .unwrap()
            .contains(&json!("vendor.created"))
    );
    db.drop().await;
}

#[tokio::test]
async fn workflows_are_checked_before_they_are_saved() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    company(&db).await;
    for (def, why) in [
        (
            json!({"steps": [{"id": "a", "label": "A", "approvers": ["nobody"]}]}),
            "isn't a person",
        ),
        (
            json!({"sections": [{"id": "s", "title": "S", "fields": [{"id": "routing", "label": "Routing number", "type": "text"}]}],
                "steps": [{"id": "a", "label": "A"}]}),
            "bank",
        ),
        (json!({"steps": []}), "at least one"),
    ] {
        let e = commit(
            &db.state,
            &member("frank"),
            "request_workflow.save",
            json!({"name": "x", "outcome": "new_vendor", "definition": def}),
        )
        .await
        .unwrap_err();
        assert!(e.to_string().contains(why), "{e}");
    }
    // Only an Admin saves.
    assert!(matches!(
        run(&db, "pat", "request_workflow.save",
            json!({"name": "x", "outcome": "new_vendor", "definition": {"steps": [{"id": "a", "label": "A"}]}}))
            .await,
        Err(CommandError::Forbidden(_))
    ));
    // The template is valid as given.
    let t = run(
        &db,
        "frank",
        "request_workflow.get",
        json!({"template": "new_vendor"}),
    )
    .await
    .unwrap();
    let saved = commit(&db.state, &member("frank"), "request_workflow.save",
        json!({"name": "From template", "outcome": "new_vendor", "definition": t["template"]["definition"]}))
        .await;
    assert!(saved.is_ok(), "{saved:?}");
    db.drop().await;
}

#[tokio::test]
async fn another_company_never_sees_a_request() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    company(&db).await;
    let wf = save(&db, None, "new_vendor", new_vendor_def(false)).await;
    let r = run(
        &db,
        "olive",
        "request.create",
        json!({"workflow_id": wf["id"]}),
    )
    .await
    .unwrap();
    let other = db.add_org().await;
    let outsider = Actor::administrator(other, "mallory");
    let e = commands::run(
        &db.state,
        &outsider,
        "request.get",
        json!({"request_id": r["request"]["id"]}),
        Mode::Commit {
            confirm_token: None,
        },
    )
    .await
    .unwrap_err();
    assert!(matches!(e, CommandError::NotFound(_)), "{e}");
    db.drop().await;
}

#[tokio::test]
async fn a_reviewer_named_on_a_skipped_step_doesnt_see_the_request() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    company(&db).await;
    let wf = save(&db, None, "new_vendor", new_vendor_def(false)).await;
    // Not confidential: ivan's security step doesn't apply.
    let mut c = core("Quiet", 50_000);
    c["vendor_name"] = json!("Quiet");
    let r = run(
        &db,
        "olive",
        "request.create",
        json!({"workflow_id": wf["id"], "core": c, "answers": {"confidential": false}}),
    )
    .await
    .unwrap();
    let id = r["request"]["id"].as_str().unwrap().to_owned();
    run(&db, "olive", "request.submit", json!({"request_id": id}))
        .await
        .unwrap();
    let e = run(&db, "ivan", "request.get", json!({"request_id": id}))
        .await
        .unwrap_err();
    assert!(matches!(e, CommandError::NotFound(_)), "{e}");
    let listed = run(&db, "ivan", "request.list", json!({})).await.unwrap();
    assert_eq!(listed["requests"].as_array().unwrap().len(), 0);

    // Confidential: his step applies and he sees it.
    let r = run(
        &db,
        "otto",
        "request.create",
        json!({"workflow_id": wf["id"], "core": core("Loud", 50_000), "answers": {"confidential": true}}),
    )
    .await
    .unwrap();
    let loud = r["request"]["id"].as_str().unwrap().to_owned();
    run(&db, "otto", "request.submit", json!({"request_id": loud}))
        .await
        .unwrap();
    let listed = run(&db, "ivan", "request.list", json!({})).await.unwrap();
    let ids: Vec<&str> = listed["requests"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, [loud.as_str()]);
}

#[tokio::test]
async fn an_admin_alone_with_vendor_owners_finishes_their_own_request() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    add(&db, "frank", json!(["admin"])).await;
    add(&db, "olive", json!(["vendor_owner"])).await;
    let wf = save(
        &db,
        None,
        "new_vendor",
        json!({"steps": [{"id": "finance", "label": "Finance"}]}),
    )
    .await;
    let r = run(
        &db,
        "frank",
        "request.create",
        json!({"workflow_id": wf["id"], "core": core("Solo", 10_000)}),
    )
    .await
    .unwrap();
    let id = r["request"]["id"].as_str().unwrap().to_owned();
    run(&db, "frank", "request.submit", json!({"request_id": id}))
        .await
        .unwrap();
    let r = run(
        &db,
        "frank",
        "request.approve",
        json!({"request_id": id, "step_id": "finance"}),
    )
    .await
    .unwrap();
    assert_eq!(r["can_complete"], true);
    let r = run(&db, "frank", "request.complete", json!({"request_id": id}))
        .await
        .unwrap();
    assert_eq!(r["request"]["lifecycle"], "completed");

    // With a Payment releaser in the company, frank can't do either.
    add(&db, "pat", json!(["payment_releaser"])).await;
    let r = run(
        &db,
        "frank",
        "request.create",
        json!({"workflow_id": wf["id"], "core": core("Pair", 10_000)}),
    )
    .await
    .unwrap();
    let id = r["request"]["id"].as_str().unwrap().to_owned();
    run(&db, "frank", "request.submit", json!({"request_id": id}))
        .await
        .unwrap();
    let e = run(
        &db,
        "frank",
        "request.approve",
        json!({"request_id": id, "step_id": "finance"}),
    )
    .await
    .unwrap_err();
    assert!(matches!(e, CommandError::Forbidden(_)), "{e}");
}

#[tokio::test]
async fn an_owner_finds_a_request_drafted_for_them_and_others_drafts_stay_private() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    company(&db).await;
    add(&db, "alice", json!(["ap_clerk"])).await;
    let wf = save(&db, None, "new_vendor", new_vendor_def(false)).await;
    let mut c = core("Drafted", 50_000);
    c["owner_actor"] = json!("alice");
    let r = commit(
        &db.state,
        &agent("claude"),
        "request.create",
        json!({"workflow_id": wf["id"], "core": c, "answers": {"confidential": false}}),
    )
    .await
    .unwrap()["result"]
        .clone();
    let id = r["request"]["id"].as_str().unwrap().to_owned();

    // alice reads the whole company and finds the draft made for her; the
    // Admin doesn't see someone else's draft at all.
    let all = run(&db, "alice", "request.list", json!({})).await.unwrap();
    assert!(
        all["requests"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["id"] == id.as_str())
    );
    let e = run(&db, "frank", "request.get", json!({"request_id": id}))
        .await
        .unwrap_err();
    assert!(matches!(e, CommandError::NotFound(_)), "{e}");

    // Sent back, it waits on her.
    run(&db, "alice", "request.submit", json!({"request_id": id}))
        .await
        .unwrap();
    run(
        &db,
        "pat",
        "request.send_back",
        json!({"request_id": id, "note": "Which team?"}),
    )
    .await
    .unwrap();
    let inbox = run(&db, "alice", "inbox.get", json!({})).await.unwrap();
    let sent_back = inbox["requests_sent_back"].as_array().unwrap();
    assert_eq!(sent_back.len(), 1);
    assert_eq!(sent_back[0]["id"], id.as_str());
}

#[tokio::test]
async fn finance_can_send_back_an_approved_request_missing_its_w9() {
    let Some(db) = TestDb::with_storage().await else {
        return;
    };
    company(&db).await;
    let wf = save(&db, None, "new_vendor", new_vendor_def(true)).await;
    let r = run(
        &db,
        "olive",
        "request.create",
        json!({"workflow_id": wf["id"], "core": core("Taxed", 50_000), "answers": {"confidential": false}}),
    )
    .await
    .unwrap();
    let id = r["request"]["id"].as_str().unwrap().to_owned();
    // A W-9 field takes a W-9 or W-8, never "other".
    let e = run(
        &db,
        "olive",
        "request.upload_document",
        json!({"request_id": id, "filename": "w9.pdf", "content_base64": pdf("x"), "kind": "other", "field_id": "w9"}),
    )
    .await
    .unwrap_err();
    assert!(matches!(e, CommandError::Invalid(_)), "{e}");
    run(
        &db,
        "olive",
        "request.upload_document",
        json!({"request_id": id, "filename": "w9.pdf", "content_base64": pdf("x"), "kind": "w9", "field_id": "w9"}),
    )
    .await
    .unwrap();
    run(&db, "olive", "request.submit", json!({"request_id": id}))
        .await
        .unwrap();
    let r = run(
        &db,
        "pat",
        "request.approve",
        json!({"request_id": id, "step_id": "finance"}),
    )
    .await
    .unwrap();
    assert_eq!(r["progress"]["approved"], true);
    // Every step approved: the completer may still send it back or decline,
    // and a Vendor owner may not.
    let r = run(&db, "frank", "request.get", json!({"request_id": id}))
        .await
        .unwrap();
    assert_eq!(r["can_send_back"], true);
    assert_eq!(r["can_decline"], true);
    let r = run(&db, "olive", "request.get", json!({"request_id": id}))
        .await
        .unwrap();
    assert_eq!(r["can_send_back"], false);
    run(
        &db,
        "frank",
        "request.send_back",
        json!({"request_id": id, "note": "Signed copy, please"}),
    )
    .await
    .unwrap();
}

// ── Workflow proposals ──────────────────────────────────────────────────────

fn propose_input(family: Option<&str>, name: &str, def: Value) -> Value {
    let mut input = json!({
        "name": name, "outcome": "new_vendor", "definition": def,
        "reason": "Ops wants one form for every vendor",
    });
    if let Some(f) = family {
        input["family_id"] = json!(f);
    }
    input
}

#[tokio::test]
async fn an_agent_proposes_and_an_admin_accepts_v1() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    company(&db).await;
    let prepare = agent("ops");

    let proposed = commit(
        &db.state,
        &prepare,
        "request_workflow.propose",
        propose_input(None, "New vendor", new_vendor_def(true)),
    )
    .await
    .unwrap();
    let proposal = &proposed["result"]["proposal"];
    assert_eq!(proposal["status"], "proposed");
    let pid = proposal["id"].as_str().unwrap().to_owned();
    assert!(
        proposed["result"]["next"]
            .as_str()
            .unwrap()
            .contains("request_workflow.accept")
    );

    // Nothing is active yet, and an agent can't accept, decline, save,
    // or archive. (accept/decline/archive are person-only.)
    let list = commit(&db.state, &prepare, "request_workflow.list", json!({}))
        .await
        .unwrap();
    assert_eq!(list["result"]["workflows"], json!([]));
    assert_eq!(list["result"]["proposals"].as_array().unwrap().len(), 1);
    for (name, input) in [
        ("request_workflow.accept", json!({ "proposal_id": pid })),
        ("request_workflow.decline", json!({ "proposal_id": pid })),
        (
            "request_workflow.save",
            propose_input(None, "New vendor", new_vendor_def(true)),
        ),
        ("request_workflow.archive", json!({ "workflow_id": pid })),
    ] {
        let e = commit(&db.state, &prepare, name, input).await.unwrap_err();
        assert!(matches!(e, CommandError::PersonOnly(_)), "{name}: {e}");
    }

    // A read-only agent can't propose; non-Admin people can't either.
    let read_only = Actor::connection(
        DEFAULT_ORG,
        Uuid::new_v4(),
        "reader",
        vec!["read".to_string()],
    );
    let e = commit(
        &db.state,
        &read_only,
        "request_workflow.propose",
        propose_input(None, "New vendor", new_vendor_def(true)),
    )
    .await
    .unwrap_err();
    assert!(matches!(e, CommandError::Forbidden(_)), "{e}");
    for who in ["pat", "cora", "olive"] {
        let e = run(
            &db,
            who,
            "request_workflow.propose",
            propose_input(None, "New vendor", new_vendor_def(true)),
        )
        .await
        .unwrap_err();
        assert!(matches!(e, CommandError::Forbidden(_)), "{who}: {e}");
        let e = run(
            &db,
            who,
            "request_workflow.accept",
            json!({ "proposal_id": pid }),
        )
        .await
        .unwrap_err();
        assert!(matches!(e, CommandError::Forbidden(_)), "{who}: {e}");
        let e = run(
            &db,
            who,
            "request_workflow.decline",
            json!({ "proposal_id": pid }),
        )
        .await
        .unwrap_err();
        assert!(matches!(e, CommandError::Forbidden(_)), "{who}: {e}");
    }

    // A Vendor owner sees no proposals anywhere.
    let inbox = run(&db, "olive", "inbox.get", json!({})).await.unwrap();
    assert_eq!(inbox["request_workflow_proposals"], json!([]));
    let list = run(&db, "olive", "request_workflow.list", json!({}))
        .await
        .unwrap();
    assert_eq!(list["proposals"], json!([]));

    // The Admin sees it in the inbox and accepts it: v1 becomes active.
    let inbox = run(&db, "frank", "inbox.get", json!({})).await.unwrap();
    assert_eq!(
        inbox["request_workflow_proposals"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert!(inbox["count"].as_i64().unwrap() >= 1);
    let accepted = run(
        &db,
        "frank",
        "request_workflow.accept",
        json!({ "proposal_id": pid }),
    )
    .await
    .unwrap();
    assert_eq!(accepted["workflow"]["version"], 1);
    assert_eq!(accepted["workflow"]["status"], "active");
    assert_eq!(accepted["proposal"]["status"], "accepted");
    assert_eq!(
        accepted["proposal"]["created_workflow_id"],
        accepted["workflow"]["id"]
    );
    let list = commit(&db.state, &prepare, "request_workflow.list", json!({}))
        .await
        .unwrap();
    assert_eq!(list["result"]["workflows"][0]["name"], "New vendor");
    assert_eq!(list["result"]["proposals"], json!([]));
    db.drop().await;
}

#[tokio::test]
async fn a_declined_update_burns_no_version_and_in_flight_requests_keep_v1() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    company(&db).await;
    let wf = save(&db, None, "new_vendor", new_vendor_def(true)).await;
    let family = wf["family_id"].as_str().unwrap().to_owned();

    // A request in flight under v1.
    let r = run(
        &db,
        "olive",
        "request.create",
        json!({ "workflow_id": wf["id"], "core": core("Inflight", 50_000) }),
    )
    .await
    .unwrap();
    let req_id = r["request"]["id"].as_str().unwrap().to_owned();

    // An agent proposes an update; the Admin declines it.
    let mut def2 = new_vendor_def(true);
    def2["sections"][1]["title"] = json!("Data and security v2");
    let upd = commit(
        &db.state,
        &agent("ops"),
        "request_workflow.propose",
        propose_input(Some(&family), "New vendor", def2.clone()),
    )
    .await
    .unwrap();
    let pid = upd["result"]["proposal"]["id"].as_str().unwrap().to_owned();
    let inbox = run(&db, "frank", "inbox.get", json!({})).await.unwrap();
    let card = &inbox["request_workflow_proposals"][0];
    assert_eq!(card["current"]["name"], "New vendor");
    assert_eq!(card["current"]["version"], 1);
    run(
        &db,
        "frank",
        "request_workflow.decline",
        json!({ "proposal_id": pid, "reason": "Needs the legal step" }),
    )
    .await
    .unwrap();

    // v1 is still active; a later accepted proposal becomes v2, not v3.
    let list = commit(&db.state, &agent("ops"), "request_workflow.list", json!({}))
        .await
        .unwrap();
    assert_eq!(list["result"]["workflows"][0]["version"], 1);
    let upd2 = commit(
        &db.state,
        &agent("ops"),
        "request_workflow.propose",
        propose_input(Some(&family), "New vendor", def2),
    )
    .await
    .unwrap();
    let pid2 = upd2["result"]["proposal"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let accepted = run(
        &db,
        "frank",
        "request_workflow.accept",
        json!({ "proposal_id": pid2 }),
    )
    .await
    .unwrap();
    assert_eq!(accepted["workflow"]["version"], 2);

    // The in-flight request is still pinned to v1.
    let got = run(&db, "olive", "request.get", json!({ "request_id": req_id }))
        .await
        .unwrap();
    assert_eq!(got["request"]["workflow_id"], wf["id"]);
    db.drop().await;
}

#[tokio::test]
async fn a_proposal_is_refused_once_the_workflow_has_changed() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    company(&db).await;
    let wf = save(&db, None, "new_vendor", new_vendor_def(true)).await;
    let family = wf["family_id"].as_str().unwrap().to_owned();

    // An agent proposes an update on v1.
    let mut proposed = new_vendor_def(true);
    proposed["sections"][1]["title"] = json!("Proposed title");
    let upd = commit(
        &db.state,
        &agent("ops"),
        "request_workflow.propose",
        propose_input(Some(&family), "New vendor", proposed),
    )
    .await
    .unwrap();
    let pid = upd["result"]["proposal"]["id"].as_str().unwrap().to_owned();

    // Meanwhile an Admin saves v2 with a different change.
    let mut saved = new_vendor_def(true);
    saved["sections"][1]["title"] = json!("Saved by hand");
    let v2 = save(&db, Some(&family), "new_vendor", saved).await;
    assert_eq!(v2["version"], 2);

    // Accepting the stale proposal would undo v2: refused, v2 stands.
    let err = run(
        &db,
        "frank",
        "request_workflow.accept",
        json!({ "proposal_id": pid }),
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("has changed since"), "{err}");
    let list = commit(&db.state, &agent("ops"), "request_workflow.list", json!({}))
        .await
        .unwrap();
    assert_eq!(list["result"]["workflows"][0]["version"], 2);
    // It can still be declined.
    run(
        &db,
        "frank",
        "request_workflow.decline",
        json!({ "proposal_id": pid }),
    )
    .await
    .unwrap();
    db.drop().await;
}

#[tokio::test]
async fn accepting_revalidates_named_approvers() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    company(&db).await;
    let proposed = commit(
        &db.state,
        &agent("ops"),
        "request_workflow.propose",
        propose_input(None, "New vendor", new_vendor_def(true)),
    )
    .await
    .unwrap();
    let pid = proposed["result"]["proposal"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    // ivan (a named approver) leaves the company.
    run(&db, "frank", "person.remove", json!({ "actor": "ivan" }))
        .await
        .unwrap();
    let e = run(
        &db,
        "frank",
        "request_workflow.accept",
        json!({ "proposal_id": pid }),
    )
    .await
    .unwrap_err();
    assert!(e.to_string().contains("ivan"), "{e}");
    // The proposal is still open afterwards.
    let inbox = run(&db, "frank", "inbox.get", json!({})).await.unwrap();
    assert_eq!(
        inbox["request_workflow_proposals"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    db.drop().await;
}

#[tokio::test]
async fn proposals_are_not_visible_across_companies() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    company(&db).await;
    commit(
        &db.state,
        &agent("ops"),
        "request_workflow.propose",
        propose_input(None, "New vendor", new_vendor_def(true)),
    )
    .await
    .unwrap();
    let other = db.add_org().await;
    let outsider = Actor::administrator(other, "outsider");
    let inbox = commit(&db.state, &outsider, "inbox.get", json!({}))
        .await
        .unwrap();
    assert_eq!(inbox["result"]["request_workflow_proposals"], json!([]));
    let list = commit(&db.state, &outsider, "request_workflow.list", json!({}))
        .await
        .unwrap();
    assert_eq!(list["result"]["proposals"], json!([]));
    db.drop().await;
}

/// `people` has no row-level security, so every read of it names the company.
/// Another company's people never appear in a picker, can't be named as a
/// vendor's owner, and aren't in the pool for a step that names nobody.
#[tokio::test]
async fn another_companys_people_never_appear_or_own_a_vendor() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    company(&db).await;
    let other = db.add_org().await;
    commit(
        &db.state,
        &Actor::administrator(other, "operator"),
        "person.add",
        json!({"name": "Zed Elsewhere", "actor": "zed", "email": "zed@elsewhere.example", "roles": ["admin"]}),
    )
    .await
    .unwrap();

    let people = run(&db, "frank", "request.people", json!({}))
        .await
        .unwrap();
    let actors: Vec<&str> = people["people"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["actor"].as_str().unwrap())
        .collect();
    assert_eq!(actors, ["cora", "frank", "ivan", "olive", "otto", "pat"]);

    // And the other way round: the other company sees only its own.
    let theirs = commit(
        &db.state,
        &Actor::person(other, "zed"),
        "request.people",
        json!({}),
    )
    .await
    .unwrap();
    assert_eq!(
        theirs["result"]["people"],
        json!([{"actor": "zed", "name": "Zed Elsewhere"}])
    );

    // A vendor can't be given an owner from another company.
    let v = run(
        &db,
        "frank",
        "vendor.create",
        json!({"name": "Scoped Vendor"}),
    )
    .await
    .unwrap();
    let id = v["id"].clone();
    assert!(id.is_string());
    assert!(matches!(
        run(
            &db,
            "frank",
            "vendor.update",
            json!({"vendor_id": id, "owner_actor": "zed"})
        )
        .await,
        Err(CommandError::Invalid(_))
    ));
    run(
        &db,
        "frank",
        "vendor.update",
        json!({"vendor_id": id, "owner_actor": "olive"}),
    )
    .await
    .unwrap();
}
