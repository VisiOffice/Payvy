use super::*;
#[path = "../common/ledger.rs"]
mod ledger_fixture;

async fn connect_books(db: &mut TestDb, vendor: &str) -> payvy_ledger::FakeLedger {
    let books = payvy_ledger::FakeLedger::new();
    db.state = db.state.clone().with_ledger(books.clone());
    ledger_fixture::connect(db, &db.state, vendor.parse().unwrap(), "payment").await;
    let mut tx = db
        .state
        .store
        .begin(payvy_store::DEFAULT_ORG)
        .await
        .unwrap();
    let bank = payvy_store::default_paying_connection(&mut tx)
        .await
        .unwrap()
        .unwrap()
        .id;
    tx.rollback().await.unwrap();
    confirm(
        &db.state,
        &person("admin"),
        "ledger.configure",
        json!({"bank_account_map":{bank.to_string():"900", "card":"900"}}),
    )
    .await
    .unwrap();
    books
}

async fn drain_ledger(db: &TestDb) {
    for _ in 0..5 {
        if payvy_server::ledger_worker::tick(&db.state).await.unwrap() == 0 {
            break;
        }
    }
    let mut tx = db
        .state
        .store
        .begin(payvy_store::DEFAULT_ORG)
        .await
        .unwrap();
    let unfinished: Vec<(String, String, Option<String>)> =
        sqlx::query_as("SELECT kind,status,last_error FROM ledger_jobs WHERE status <> 'done'")
            .fetch_all(&mut *tx)
            .await
            .unwrap();
    assert!(unfinished.is_empty(), "{unfinished:?}");
}

fn memo(vendor: &str, number: &str, amount: i64) -> Value {
    json!({"vendor_id":vendor,"credit_number":number,"credit_date":"2027-01-14","amount_cents":amount})
}

async fn create(db: &TestDb, vendor: &str, number: &str, amount: i64) -> Value {
    commit(
        &db.state,
        &agent("intake"),
        "credit.create",
        memo(vendor, number, amount),
    )
    .await
    .unwrap()["result"]["credit"]
        .clone()
}

async fn apply(
    db: &TestDb,
    credit: &Value,
    bill: &str,
    amount: i64,
) -> Result<Value, CommandError> {
    let approver = Actor::person(payvy_store::DEFAULT_ORG, "alice");
    commit(
        &db.state,
        &approver,
        "credit.apply",
        json!({"credit_id":credit["id"],"bill_id":bill,"amount_cents":amount}),
    )
    .await
    .map(|v| v["result"]["credit"].clone())
}

async fn unapply(db: &TestDb, application: &Value) -> Result<Value, CommandError> {
    commit(
        &db.state,
        &person("approver"),
        "credit.unapply",
        json!({"application_id":application["id"]}),
    )
    .await
    .map(|v| v["result"]["credit"].clone())
}

async fn read(db: &TestDb, credit: &Value) -> Value {
    commit(
        &db.state,
        &agent("reader"),
        "credit.get",
        json!({"credit_id":credit["id"]}),
    )
    .await
    .unwrap()["result"]["credit"]
        .clone()
}

#[tokio::test]
async fn partial_application_pays_through_the_bank_and_locks_at_release() {
    let Some(s) = db().await else { return };
    let db = &s.db;
    connect(db).await;
    let v = acme(db).await;
    accept_payee(db, &v).await;
    remit_on(db, &v).await;
    let mut named = memo(&v, "CM<031", 10_000);
    named["names_invoice_number"] = json!("p 0001");
    let c = commit(&db.state, &agent("intake"), "credit.create", named)
        .await
        .unwrap()["result"]["credit"]
        .clone();
    let b = bill(&db.state, &agent("intake"), &v, "P-1", 45_500).await;
    let request =
        json!({"credit_id":c["id"],"bill_id":b,"amount_cents":2000,"request_id":Uuid::new_v4()});
    let who = person("approver");
    let (first, retry) = tokio::join!(
        commit(&db.state, &who, "credit.apply", request.clone()),
        commit(&db.state, &who, "credit.apply", request.clone())
    );
    let first = first.unwrap();
    assert_eq!(retry.unwrap()["result"], first["result"]);
    let c = first["result"]["credit"].clone();
    assert_eq!(c["applications"].as_array().unwrap().len(), 1);
    assert_eq!(first["result"]["application"], c["applications"][0]);
    let mut replay = request.clone();
    replay["amount_cents"] = json!(1);
    assert!(
        matches!(commit(&db.state, &who, "credit.apply", replay).await,
        Err(CommandError::Conflict(detail)) if detail.contains("amount_cents"))
    );
    assert_eq!(c["applied_cents"], 2_000);
    assert_eq!(read(db, &c).await["remaining_cents"], 8_000);
    let one = get_bill(db, &b).await;
    assert_eq!(one["vendor_unapplied_credit_cents"], 8000);
    assert_eq!(
        one["credits"],
        json!([{"credit_id":c["id"], "credit_number":"CM<031", "amount_cents":2000}])
    );
    let suggested = one["suggested_credits"].as_array().unwrap();
    assert_eq!(suggested.len(), 1);
    assert_eq!(suggested[0]["credit_id"], c["id"]);
    assert_eq!(suggested[0]["remaining_cents"], 8000);
    let inbox = commit(&db.state, &person("payer"), "inbox.get", json!({}))
        .await
        .unwrap();
    assert_eq!(
        inbox["result"]["bills"][0]["vendor_has_unapplied_credit"],
        true
    );
    assert_eq!(
        (
            one["disputed_cents"].as_i64(),
            one["credited_cents"].as_i64(),
            one["payable_cents"].as_i64()
        ),
        (Some(0), Some(2000), Some(43_500))
    );
    let listed = commit(
        &db.state,
        &agent("reader"),
        "bill.list",
        json!({"vendor_id":v,"counts":true}),
    )
    .await
    .unwrap();
    assert_eq!(listed["result"]["bills"][0]["credited_cents"], 2000);
    assert_eq!(
        listed["result"]["bills"][0]["vendor_has_unapplied_credit"],
        true
    );
    assert_eq!(listed["result"]["bills"][0]["payable_cents"], 43_500);
    let vendor = commit(
        &db.state,
        &agent("reader"),
        "vendor.get",
        json!({"vendor_id":v}),
    )
    .await
    .unwrap();
    assert_eq!(vendor["result"]["unapplied_credit_cents"], 8000);
    let preview = payvy_server::commands::run(
        &db.state,
        &person("payer"),
        "bill.release",
        json!({"bill_id":b}),
        payvy_server::commands::Mode::Preview,
    )
    .await
    .unwrap();
    assert_eq!(
        preview["result"]["warnings"],
        json!([{"kind":"unapplied_vendor_credit","amount_cents":8000,"credit_numbers":["CM<031"]}])
    );
    // A change to the warning between preview and commit cannot invalidate the input token.
    create(db, &v, "Extra memo", 10).await;
    let released = payvy_server::commands::run(
        &db.state,
        &person("payer"),
        "bill.release",
        json!({"bill_id":b}),
        payvy_server::commands::Mode::Commit {
            confirm_token: Some(preview["confirm_token"].as_str().unwrap().into()),
        },
    )
    .await
    .unwrap();
    assert_eq!(released["result"]["payment_plan"]["amount_cents"], 43_500);
    assert!(released["result"].get("suggested_credits").is_none());
    assert_eq!(
        commit(&db.state, &who, "credit.apply", request.clone())
            .await
            .unwrap()["result"]["application"],
        first["result"]["application"]
    );
    let rows = commit(
        &db.state,
        &agent("reader"),
        "bill.list",
        json!({"vendor_id":v}),
    )
    .await
    .unwrap();
    assert_eq!(
        rows["result"]["bills"][0]["vendor_has_unapplied_credit"],
        false
    );
    assert_eq!(
        s.fake.0.lock().unwrap().transactions["txn-1"]["amount"],
        435.0
    );
    assert!(
        unapply(db, &c["applications"][0])
            .await
            .unwrap_err()
            .to_string()
            .contains("released")
    );
    s.fake.set_status("txn-1", "sent");
    db.advance(1);
    payment_worker::tick(&db.state).await.unwrap();
    let paid = get_bill(db, &b).await;
    assert_eq!(paid["bill"]["state"], "paid");
    assert_eq!(paid["credits"], one["credits"]);
    assert!(
        paid.get("suggested_credits").is_none()
            && paid.get("vendor_unapplied_credit_cents").is_none()
    );
    assert_eq!(
        commit(&db.state, &who, "credit.apply", request)
            .await
            .unwrap()["result"],
        first["result"]
    );
    notification_worker::tick(&db.state).await.unwrap();
    let sent = mails(&s);
    assert_eq!(sent.len(), 1);
    for part in [&sent[0].text, sent[0].html.as_ref().unwrap()] {
        for amount in ["$455.00", "$20.00", "$435.00"] {
            assert!(part.contains(amount), "{part}");
        }
    }
    assert!(sent[0].text.contains("Credit: CM<031, $20.00"));
    let html = sent[0].html.as_ref().unwrap();
    assert!(html.contains("CM&lt;031, $20.00") && !html.contains("CM<031"));
    let close = json!({"bill_id":b,"reason":"Duplicate"});
    assert!(
        matches!(commit(&db.state, &person("admin"), "bill.reject", close.clone()).await,
        Err(CommandError::Conflict(reason)) if reason.contains("paid"))
    );
    assert!(
        matches!(confirm(&db.state, &person("admin"), "bill.void", close).await,
        Err(CommandError::Conflict(reason)) if reason.contains("paid"))
    );
    assert!(unapply(db, &c["applications"][0]).await.is_err());
    assert_eq!(read(db, &c).await["remaining_cents"], 8000);
    s.db.drop().await;
}

#[tokio::test]
async fn split_credits_combine_with_disputes_and_leave_a_cent() {
    let Some(s) = db().await else { return };
    let db = &s.db;
    let v = acme(db).await;
    let other = vendor(&db.state, &person("admin"), "Alder Thimble").await;
    let a = bill(&db.state, &agent("intake"), &v, "S-1", 1000).await;
    let b = bill(&db.state, &agent("intake"), &v, "S-2", 1000).await;
    let wrong = bill(&db.state, &agent("intake"), &other, "S-3", 1000).await;
    let c = create(db, &v, "CM-1", 600).await;
    assert!(
        apply(db, &c, &wrong, 1)
            .await
            .unwrap_err()
            .to_string()
            .contains("same vendor")
    );
    apply(db, &c, &a, 250).await.unwrap();
    assert!(
        apply(db, &c, &b, 351)
            .await
            .unwrap_err()
            .to_string()
            .contains("remaining")
    );
    let c = apply(db, &c, &b, 350).await.unwrap();
    assert_eq!(c["applications"].as_array().unwrap().len(), 2);
    assert_eq!(c["remaining_cents"], 0);
    let other_credit = create(db, &v, "CM-2", 1000).await;
    let refusal = commit(
        &db.state,
        &person("admin"),
        "bill.dispute",
        json!({"bill_id":a,"disputed_cents":750,"reason":"Short delivery"}),
    )
    .await;
    assert!(refusal.is_err());
    let d = dispute(db, &a, 100, "Short delivery").await;
    assert!(
        apply(db, &other_credit, &a, 650)
            .await
            .unwrap_err()
            .to_string()
            .contains("1 cent")
    );
    apply(db, &other_credit, &a, 649).await.unwrap();
    let got = get_bill(db, &a).await;
    assert_eq!(got["payable_cents"], 1);
    assert_eq!(got["credited_cents"], 899);
    assert_eq!(got["disputed_cents"], 100);
    assert_eq!(get_bill(db, &b).await["payable_cents"], 650);
    let open = commit(
        &db.state,
        &agent("reader"),
        "credit.list",
        json!({"vendor_id":v,"open_only":true}),
    )
    .await
    .unwrap();
    assert_eq!(open["result"]["credits"].as_array().unwrap().len(), 1);
    assert_eq!(open["result"]["credits"][0]["id"], other_credit["id"]);
    commit(
        &db.state,
        &person("admin"),
        "bill.dispute_close",
        json!({"dispute_id":d,"outcome":"withdrawn"}),
    )
    .await
    .unwrap();
    assert_eq!(get_bill(db, &a).await["payable_cents"], 101);
    s.db.drop().await;
}

#[tokio::test]
async fn credited_bill_requires_manual_release_and_a_settled_revision() {
    let Some(s) = db().await else { return };
    let db = &s.db;
    let v = acme(db).await;
    set_workflow(
        &db.state,
        &agent("setup"),
        Some(&v),
        json!([{"id":"pay","type":"pay","release":"auto"}]),
    )
    .await;
    let b = bill(&db.state, &agent("intake"), &v, "A-1", 1000).await;
    let c = create(db, &v, "CM-A", 500).await;
    apply(db, &c, &b, 400).await.unwrap();
    let got = get_bill(db, &b).await;
    assert_eq!(got["progress"]["status"], "awaiting_release");
    assert!(got["progress"]["reason"].as_str().unwrap().contains("CM-A"));
    assert!(matches!(
        commit(
            &db.state,
            &agent("workflow"),
            "bill.auto_pay",
            json!({"bill_id":b})
        )
        .await,
        Err(CommandError::Conflict(_))
    ));
    copy_bill(db, &v, "A-1", 400).await;
    assert!(
        apply(db, &c, &b, 1)
            .await
            .unwrap_err()
            .to_string()
            .contains("revision")
    );
    assert!(
        commit(
            &db.state,
            &person("admin"),
            "bill.revision_accept",
            json!({"bill_id":b})
        )
        .await
        .unwrap_err()
        .to_string()
        .contains("1 cent")
    );
    commit(
        &db.state,
        &person("admin"),
        "bill.revision_reject",
        json!({"bill_id":b}),
    )
    .await
    .unwrap();
    let c = read(db, &c).await;
    unapply(db, &c["applications"][0]).await.unwrap();
    assert_eq!(get_bill(db, &b).await["progress"]["status"], "ready_to_pay");
    s.db.drop().await;
}

#[tokio::test]
async fn allocations_restore_only_if_the_po_still_has_room() {
    let Some(s) = db().await else { return };
    let db = &s.db;
    let v = acme(db).await;
    let po = active_po(db, &v, "PO-C", 1000).await;
    let b = bill(&db.state, &agent("intake"), &v, "C-1", 1000).await;
    let second = bill(&db.state, &agent("intake"), &v, "C-2", 200).await;
    allocate(db, &b, &po, 1000).await;
    let c = create(db, &v, "MEM-1", 200).await;
    let c = apply(db, &c, &b, 200).await.unwrap();
    let allocated = |v: &Value| {
        v["purchase_orders"]["allocations"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a["amount_cents"].as_i64().unwrap())
            .sum::<i64>()
    };
    assert_eq!(allocated(&get_bill(db, &b).await), 800);
    unapply(db, &c["applications"][0]).await.unwrap();
    assert_eq!(allocated(&get_bill(db, &b).await), 1000);
    let c = apply(db, &c, &b, 200).await.unwrap();
    allocate(db, &second, &po, 200).await;
    assert!(
        unapply(db, &c["applications"][0])
            .await
            .unwrap_err()
            .to_string()
            .contains("unbilled")
    );
    assert_eq!(read(db, &c).await["remaining_cents"], 0);
    assert_eq!(allocated(&get_bill(db, &b).await), 800);
    s.db.drop().await;
}

#[tokio::test]
async fn credit_permissions_duplicates_void_and_tenant_isolation() {
    let Some(s) = db().await else { return };
    let db = &s.db;
    let v = acme(db).await;
    let b = bill(&db.state, &agent("intake"), &v, "R-1", 1000).await;
    let c = create(db, &v, "CM-00042", 100).await;
    let duplicate = commit(
        &db.state,
        &agent("intake"),
        "credit.create",
        memo(&v, "cm 42", 100),
    )
    .await
    .unwrap_err();
    assert!(duplicate.to_string().contains(c["id"].as_str().unwrap()));
    let c = apply(db, &c, &b, 30).await.unwrap();
    let void = json!({"credit_id":c["id"],"reason":"Memo reissued"});
    let app = &c["applications"][0];
    for (name, input) in [
        (
            "credit.apply",
            json!({"bill_id":b,"credit_id":c["id"],"amount_cents":1}),
        ),
        ("credit.unapply", json!({"application_id":app["id"]})),
        ("credit.void", void.clone()),
    ] {
        assert!(matches!(
            commit(&db.state, &agent("intake"), name, input).await,
            Err(CommandError::PersonOnly(_))
        ));
    }
    let tenant = db.add_org().await;
    let other = Actor::administrator(tenant, "admin");
    let other_v = vendor(&db.state, &other, "Pebble Loom").await;
    let other_b = bill(&db.state, &other, &other_v, "R-2", 100).await;
    assert!(matches!(
        commit(
            &db.state,
            &other,
            "credit.get",
            json!({"credit_id":c["id"]})
        )
        .await,
        Err(CommandError::NotFound(_))
    ));
    assert!(matches!(
        commit(
            &db.state,
            &other,
            "credit.apply",
            json!({"credit_id":c["id"],"bill_id":other_b,"amount_cents":1})
        )
        .await,
        Err(CommandError::NotFound(_))
    ));
    assert!(matches!(
        commit(
            &db.state,
            &other,
            "credit.unapply",
            json!({"application_id":app["id"]})
        )
        .await,
        Err(CommandError::NotFound(_))
    ));
    assert!(
        confirm(&db.state, &person("admin"), "credit.void", void.clone())
            .await
            .unwrap_err()
            .to_string()
            .contains("live application")
    );
    unapply(db, app).await.unwrap();
    assert!(unapply(db, app).await.is_err());
    assert!(
        confirm(
            &db.state,
            &person("admin"),
            "credit.void",
            json!({"credit_id":c["id"],"reason":" "})
        )
        .await
        .is_err()
    );
    let voided = confirm(&db.state, &person("admin"), "credit.void", void.clone())
        .await
        .unwrap();
    assert_eq!(voided["result"]["credit"]["void_reason"], "Memo reissued");
    assert!(
        confirm(&db.state, &person("admin"), "credit.void", void)
            .await
            .is_err()
    );
    assert!(
        apply(db, &c, &b, 1)
            .await
            .unwrap_err()
            .to_string()
            .contains("voided")
    );
    let replacement = create(db, &v, "cm 42", 110).await;
    assert_ne!(replacement["id"], c["id"]);
    let events = commit(
        &db.state,
        &agent("read"),
        "event.list",
        json!({"limit":100}),
    )
    .await
    .unwrap();
    let kinds: Vec<_> = events["result"]["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["payload"]["credit_id"] == c["id"])
        .map(|e| e["kind"].as_str().unwrap())
        .collect();
    for kind in [
        "credit.created",
        "credit.applied",
        "credit.unapplied",
        "credit.voided",
        "bill.credit_applied",
        "bill.credit_removed",
    ] {
        assert_eq!(kinds.iter().filter(|&&k| k == kind).count(), 1);
    }
    s.db.drop().await;
}

#[tokio::test]
async fn vendor_owner_reads_only_owned_credits() {
    let Some(s) = db().await else { return };
    let db = &s.db;
    let v = acme(db).await;
    let other = vendor(&db.state, &person("admin"), "Larch Shuttle").await;
    commit(
        &db.state,
        &person("admin"),
        "person.add",
        json!({"actor":"fern","name":"Fern","email":"fern@example.com","roles":["vendor_owner"]}),
    )
    .await
    .unwrap();
    commit(
        &db.state,
        &person("admin"),
        "vendor.update",
        json!({"vendor_id":v,"owner_actor":"fern"}),
    )
    .await
    .unwrap();
    let own = create(db, &v, "M-1", 42).await;
    let hidden = create(db, &other, "M-1", 43).await;
    let owner = Actor::person(payvy_store::DEFAULT_ORG, "fern");
    let hidden_bill = bill(&db.state, &person("admin"), &other, "SCOPE-1", 200).await;
    for (name, input) in [
        ("bill.list", json!({})),
        ("bill.get", json!({"bill_id":hidden_bill})),
    ] {
        assert!(matches!(
            commit(&db.state, &owner, name, input).await,
            Err(CommandError::Forbidden(_))
        ));
    }
    let inbox = commit(&db.state, &owner, "inbox.get", json!({}))
        .await
        .unwrap();
    assert_eq!(inbox["result"]["bills"], json!([]));
    let listed = commit(&db.state, &owner, "credit.list", json!({}))
        .await
        .unwrap();
    assert_eq!(listed["result"]["credits"], json!([own]));
    assert_eq!(
        commit(
            &db.state,
            &owner,
            "credit.get",
            json!({"credit_id":own["id"]})
        )
        .await
        .unwrap()["result"]["credit"],
        own
    );
    assert!(matches!(
        commit(
            &db.state,
            &owner,
            "credit.get",
            json!({"credit_id":hidden["id"]})
        )
        .await,
        Err(CommandError::NotFound(_))
    ));
    assert_eq!(
        commit(&db.state, &owner, "vendor.get", json!({"vendor_id":v}))
            .await
            .unwrap()["result"]["unapplied_credit_cents"],
        42
    );
    s.db.drop().await;
}

#[tokio::test]
async fn concurrent_applications_cannot_spend_the_same_balance() {
    let Some(s) = db().await else { return };
    let db = &s.db;
    let v = acme(db).await;
    let c = create(db, &v, "C-SHARED", 600).await;
    let first = bill(&db.state, &agent("intake"), &v, "P-21", 1000).await;
    let second = bill(&db.state, &agent("intake"), &v, "P-22", 1000).await;
    let (a, b) = tokio::join!(apply(db, &c, &first, 400), apply(db, &c, &second, 400));
    let (Ok(_), Err(refusal)) = (if a.is_ok() { (a, b) } else { (b, a) }) else {
        panic!("exactly one application must commit");
    };
    assert!(refusal.to_string().contains("remaining balance"));
    let current = read(db, &c).await;
    assert_eq!(current["remaining_cents"], 200);
    assert_eq!(current["applications"].as_array().unwrap().len(), 1);
    s.db.drop().await;
}

#[tokio::test]
async fn credit_matches_the_reduced_card_charge() {
    let Some(mut s) = db().await else { return };
    let db = &mut s.db;
    connect(db).await;
    let v = acme(db).await;
    let books = connect_books(db, &v).await;
    link(db, &v, CARD_A, None).await;
    let c = create(db, &v, "M-CARD", 2000).await;
    let b = bill(&db.state, &agent("intake"), &v, "P-31", 45_500).await;
    let c = apply(db, &c, &b, 2000).await.unwrap();
    confirm(
        &db.state,
        &person("payer"),
        "bill.release",
        json!({"bill_id":b}),
    )
    .await
    .unwrap();
    s.fake.charge("full-charge", CARD_A, 455.0);
    sync(db).await;
    assert_eq!(get_bill(db, &b).await["bill"]["state"], "open");
    s.fake.charge("net-charge", CARD_A, 435.0);
    sync(db).await;
    assert_eq!(get_bill(db, &b).await["bill"]["state"], "paid");
    drain_ledger(db).await;
    assert_eq!(books.open_balance_cents("fake-bill-1"), 0);
    s.fake
        .0
        .lock()
        .unwrap()
        .charges
        .iter_mut()
        .find(|charge| charge["id"] == "net-charge")
        .unwrap()["status"] = json!("reversed");
    sync(db).await;
    let reopened = get_bill(db, &b).await;
    assert_eq!(reopened["bill"]["state"], "open");
    assert!(reopened["bill"]["released_at"].is_null());
    assert_eq!(reopened["credited_cents"], 2000);
    assert_eq!(
        unapply(db, &c["applications"][0]).await.unwrap()["remaining_cents"],
        2000
    );
    // The full charge from before the return can now settle the whole invoice.
    sync(db).await;
    confirm(
        &db.state,
        &person("payer"),
        "bill.release",
        json!({"bill_id":b}),
    )
    .await
    .unwrap();
    assert_eq!(get_bill(db, &b).await["bill"]["state"], "paid");
    drain_ledger(db).await;
    let calls = books.calls();
    assert_eq!(
        calls
            .iter()
            .filter(|c| c.starts_with("void_credit_adjustment "))
            .count(),
        1
    );
    assert_eq!(
        calls
            .iter()
            .filter(|c| c.starts_with("post_credit_adjustment "))
            .count(),
        1
    );
    assert_eq!(books.open_balance_cents("fake-bill-1"), 0);
    s.db.drop().await;
}

#[tokio::test]
async fn credit_matches_po_preview_and_outside_declaration() {
    let Some(s) = db().await else { return };
    let db = &s.db;
    let v = acme(db).await;
    let po = active_po(db, &v, "PO-DECL", 1000).await;
    let c = create(db, &v, "M-DECL", 100).await;
    let b = bill(&db.state, &agent("intake"), &v, "P-41", 1000).await;
    apply(db, &c, &b, 100).await.unwrap();
    let preview = commit(
        &db.state,
        &agent("reader"),
        "po.match_preview",
        json!({"bill_id":b}),
    )
    .await
    .unwrap();
    assert_eq!(preview["result"]["remaining_cents"], 900);
    assert_eq!(preview["result"]["candidates"][0]["proposed_cents"], 900);
    allocate(db, &b, &po, 900).await;
    let decl = commit(
        &db.state,
        &person("admin"),
        "po.declare_paid",
        json!({"po_id":po,"amount_cents":900,
        "method":"ach","paid_on":"2027-01-15","invoice_number":"P-41","note":"Paid separately"}),
    )
    .await
    .unwrap();
    commit(
        &db.state,
        &person("payer"),
        "po.confirm_paid",
        json!({"declaration_id":decl["result"]["declaration"]["id"]}),
    )
    .await
    .unwrap();
    confirm(
        &db.state,
        &person("payer"),
        "bill.release",
        json!({"bill_id":b}),
    )
    .await
    .unwrap();
    let got = get_bill(db, &b).await;
    assert_eq!(got["bill"]["state"], "paid");
    assert_eq!(got["credited_cents"], 100);
    assert_eq!(got["payable_cents"], 900);
    let payments = commit(
        &db.state,
        &agent("reader"),
        "vendor.payments",
        json!({"vendor_id":v}),
    )
    .await
    .unwrap();
    assert_eq!(payments["result"]["payments"][0]["amount_cents"], 900);
    s.db.drop().await;
}

#[tokio::test]
async fn rejecting_a_bill_restores_every_application_and_records_both_histories() {
    let Some(s) = db().await else { return };
    let db = &s.db;
    let v = acme(db).await;
    let b = bill(&db.state, &agent("intake"), &v, "INV-51", 1000).await;
    let first = create(db, &v, "CM-51", 200).await;
    let second = create(db, &v, "CM-52", 200).await;
    let po = active_po(db, &v, "PO-51", 1000).await;
    allocate(db, &b, &po, 1000).await;
    apply(db, &first, &b, 200).await.unwrap();
    apply(db, &second, &b, 200).await.unwrap();
    let other = bill(&db.state, &agent("intake"), &v, "INV-52", 400).await;
    allocate(db, &other, &po, 400).await;
    commit(
        &db.state,
        &person("admin"),
        "bill.reject",
        json!({"bill_id":b,"reason":"Duplicate"}),
    )
    .await
    .unwrap();
    let bill = get_bill(db, &b).await;
    assert_eq!(bill["payable_cents"], 1000);
    let history = bill["history"].as_array().unwrap();
    let events = commit(
        &db.state,
        &agent("read"),
        "event.list",
        json!({"limit":100}),
    )
    .await
    .unwrap();
    let mut payables = Vec::new();
    for (memo, applied_payable) in [(&first, 800), (&second, 600)] {
        assert_eq!(read(db, memo).await["remaining_cents"], 200);
        let applied = history
            .iter()
            .find(|e| e["kind"] == "bill.credit_applied" && e["payload"]["credit_id"] == memo["id"])
            .unwrap();
        let removed = history
            .iter()
            .find(|e| e["kind"] == "bill.credit_removed" && e["payload"]["credit_id"] == memo["id"])
            .unwrap();
        assert_eq!(applied["payload"]["payable_cents"], applied_payable);
        assert_eq!(removed["payload"]["via"], "bill_rejected");
        for (event, kind) in [(applied, "credit.applied"), (removed, "credit.unapplied")] {
            assert_eq!(event["entity_id"], b);
            assert_eq!(event["payload"]["amount_cents"], 200);
            assert_eq!(event["payload"]["credit_number"], memo["credit_number"]);
            assert!(
                events["result"]["events"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|e| e["entity_id"] == memo["id"]
                        && e["kind"] == kind
                        && e["payload"] == event["payload"])
            );
        }
        payables.push(removed["payload"]["payable_cents"].as_i64().unwrap());
    }
    payables.sort_unstable();
    assert_eq!(payables, [800, 1000]);
    s.db.drop().await;
}

#[tokio::test]
async fn void_after_pay_elsewhere_release_returns_credit() {
    let Some(s) = db().await else { return };
    let db = &s.db;
    connect(db).await;
    let v = acme(db).await;
    let b = bill(&db.state, &agent("intake"), &v, "INV-53", 1000).await;
    let c = create(db, &v, "CM-53", 200).await;
    let c = apply(db, &c, &b, 200).await.unwrap();
    confirm(
        &db.state,
        &person("payer"),
        "bill.release",
        json!({"bill_id":b,"pay_elsewhere":true}),
    )
    .await
    .unwrap();
    assert!(unapply(db, &c["applications"][0]).await.is_err());
    confirm(
        &db.state,
        &person("admin"),
        "bill.void",
        json!({"bill_id":b,"reason":"Invoice withdrawn"}),
    )
    .await
    .unwrap();
    let got = get_bill(db, &b).await;
    let removed = got["history"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["kind"] == "bill.credit_removed")
        .unwrap();
    assert_eq!(removed["payload"]["via"], "bill_voided");
    assert_eq!(removed["payload"]["payable_cents"], 1000);
    assert_eq!(read(db, &c).await["remaining_cents"], 200);
    s.db.drop().await;
}

#[tokio::test]
async fn group_sends_one_net_instruction_and_failure_reopens_the_application() {
    let Some(s) = db().await else { return };
    let db = &s.db;
    connect(db).await;
    let v = acme(db).await;
    accept_payee(db, &v).await;
    let first = bill(&db.state, &agent("intake"), &v, "G-1", 2300).await;
    let second = bill(&db.state, &agent("intake"), &v, "G-2", 750).await;
    let c = create(db, &v, "CM-G", 125).await;
    let c = apply(db, &c, &first, 125).await.unwrap();
    confirm(
        &db.state,
        &person("payer"),
        "bill.release_together",
        json!({"bill_ids":[first,second]}),
    )
    .await
    .unwrap();
    {
        let bank = s.fake.0.lock().unwrap();
        assert_eq!(bank.transactions.len(), 1);
        assert_eq!(bank.transactions["txn-1"]["amount"], 29.25);
    }
    s.fake.set_status("txn-1", "failed");
    db.advance(1);
    payment_worker::tick(&db.state).await.unwrap();
    assert_eq!(read(db, &c).await["remaining_cents"], 0);
    assert_eq!(
        unapply(db, &c["applications"][0]).await.unwrap()["remaining_cents"],
        125
    );
    s.db.drop().await;
}

#[tokio::test]
async fn grouped_warning_and_remittance_explain_each_bill() {
    let Some(mut s) = db().await else { return };
    let db = &mut s.db;
    connect(db).await;
    let v = acme(db).await;
    let books = connect_books(db, &v).await;
    accept_payee(db, &v).await;
    remit_on(db, &v).await;
    let first = bill(&db.state, &agent("intake"), &v, "GROUP-A", 2300).await;
    let other = bill(&db.state, &agent("intake"), &v, "GROUP-B", 750).await;
    let credit = create(db, &v, "Memo-A", 125).await;
    apply(db, &credit, &first, 125).await.unwrap();
    dispute_noted(db, &first, 75, "INTERNAL-REASON", "Missing part").await;
    let voided = create(db, &v, "Retired", 54).await;
    confirm(
        &db.state,
        &person("admin"),
        "credit.void",
        json!({"credit_id":voided["id"],"reason":"Reissued"}),
    )
    .await
    .unwrap();
    let payer = person("payer");
    let group = json!({"bill_ids":[first, other]});
    for (cmd, input) in [
        ("bill.release_together", group.clone()),
        ("bill.release", json!({"bill_id":first})),
    ] {
        let preview = payvy_server::commands::run(
            &db.state,
            &payer,
            cmd,
            input,
            payvy_server::commands::Mode::Preview,
        )
        .await
        .unwrap();
        assert_eq!(preview["result"]["warnings"], json!([]));
    }
    create(db, &v, "Still available", 42).await;
    let preview = payvy_server::commands::run(
        &db.state,
        &payer,
        "bill.release_together",
        group.clone(),
        payvy_server::commands::Mode::Preview,
    )
    .await
    .unwrap();
    assert_eq!(
        preview["result"]["warnings"],
        json!([{"kind":"unapplied_vendor_credit","amount_cents":42,"credit_numbers":["Still available"]}])
    );
    confirm(&db.state, &payer, "bill.release_together", group)
        .await
        .unwrap();
    s.fake.set_status("txn-1", "sent");
    db.advance(1);
    payment_worker::tick(&db.state).await.unwrap();
    notification_worker::tick(&db.state).await.unwrap();
    let sent = s.sent.lock().unwrap().clone();
    assert_eq!(sent.len(), 1);
    for part in [&sent[0].text, sent[0].html.as_ref().unwrap()] {
        let start = part.find("GROUP-A dated").unwrap();
        let invoice = part[start..].split("GROUP-B dated").next().unwrap();
        for line in ["$23.00", "Memo-A, $1.25", "$0.75", "Missing part", "$21.00"] {
            assert!(invoice.contains(line), "{part}");
        }
        for line in ["GROUP-B dated", "$7.50", "$28.50"] {
            assert!(part.contains(line), "{part}");
        }
        assert_eq!(part.matches("Memo-A").count(), 1);
    }
    drain_ledger(db).await;
    s.fake.set_status("txn-1", "reversed");
    db.advance(1);
    payment_worker::tick(&db.state).await.unwrap();
    drain_ledger(db).await;
    let calls = books.calls();
    assert_eq!(
        calls
            .iter()
            .filter(|c| c.starts_with("void_credit_adjustment "))
            .count(),
        1
    );
    assert_eq!(
        calls
            .iter()
            .filter(|c| c.starts_with("void_payment "))
            .count(),
        1
    );
    s.db.drop().await;
}

#[tokio::test]
async fn an_outside_remittance_itemizes_multiple_credits_and_a_dispute() {
    let Some(s) = db().await else { return };
    let db = &s.db;
    let v = acme(db).await;
    remit_on(db, &v).await;
    let b = bill(&db.state, &agent("intake"), &v, "NET-2", 10000).await;
    for (number, cents) in [("CM-11", 1250), ("CM-12", 750)] {
        let memo = create(db, &v, number, cents).await;
        apply(db, &memo, &b, cents).await.unwrap();
    }
    dispute_noted(db, &b, 700, "INTERNAL-REASON", "Short <delivery>").await;
    let payer = person("payer");
    confirm(&db.state, &payer, "bill.release", json!({"bill_id":b}))
        .await
        .unwrap();
    confirm(
        &db.state,
        &payer,
        "bill.mark_paid",
        json!({"bill_id":b,"method":"check","paid_on":"2027-01-20"}),
    )
    .await
    .unwrap();
    notification_worker::tick(&db.state).await.unwrap();
    let sent = mails(&s);
    assert_eq!(sent.len(), 1);
    for part in [&sent[0].text, sent[0].html.as_ref().unwrap()] {
        for line in [
            "$100.00",
            "CM-11, $12.50",
            "CM-12, $7.50",
            "$7.00",
            "$73.00",
        ] {
            assert!(part.contains(line), "{part}");
        }
    }
    assert!(sent[0].text.contains("Withheld as disputed: $7.00"));
    assert!(sent[0].text.contains("Amount paid: $73.00"));
    assert!(
        sent[0]
            .html
            .as_ref()
            .unwrap()
            .contains("Short &lt;delivery&gt;")
    );
    for part in [&sent[0].text, sent[0].html.as_ref().unwrap()] {
        assert!(!part.contains("INTERNAL-REASON"), "{part}");
    }
    s.db.drop().await;
}

#[tokio::test]
async fn returned_bank_payment_reverses_and_repayment_posts_fresh_credit() {
    let Some(mut s) = db().await else { return };
    let db = &mut s.db;
    connect(db).await;
    let v = acme(db).await;
    accept_payee(db, &v).await;
    let books = connect_books(db, &v).await;
    let b = bill(&db.state, &agent("intake"), &v, "RETURN-4", 10000).await;
    let c = create(db, &v, "CM-RETURN", 2000).await;
    apply(db, &c, &b, 2000).await.unwrap();
    let who = person("payer");
    for attempt in 1..=2 {
        confirm(&db.state, &who, "bill.release", json!({"bill_id":b}))
            .await
            .unwrap();
        let txn = format!("txn-{attempt}");
        s.fake.set_status(&txn, "sent");
        db.advance(1);
        payment_worker::tick(&db.state).await.unwrap();
        assert_eq!(get_bill(db, &b).await["bill"]["state"], "paid");
        drain_ledger(db).await;
        assert_eq!(books.open_balance_cents("fake-bill-1"), 0);
        if attempt == 1 {
            s.fake.set_status(&txn, "reversed");
            db.advance(1);
            payment_worker::tick(&db.state).await.unwrap();
            assert_eq!(get_bill(db, &b).await["bill"]["state"], "open");
            drain_ledger(db).await;
            assert_eq!(books.open_balance_cents("fake-bill-1"), 10000);
        }
    }
    let keys: Vec<_> = books
        .calls()
        .into_iter()
        .filter(|c| c.starts_with("post_credit_adjustment "))
        .collect();
    assert_eq!(keys.len(), 2);
    assert_ne!(keys[0], keys[1]);
    s.db.drop().await;
}

#[tokio::test]
async fn application_request_is_bound_to_its_credit_bill_and_live_application() {
    let Some(s) = db().await else { return };
    let db = &s.db;
    let v = acme(db).await;
    let b = bill(&db.state, &agent("intake"), &v, "RETRY-1", 1000).await;
    let other_bill = bill(&db.state, &agent("intake"), &v, "RETRY-2", 1000).await;
    let c = create(db, &v, "First memo", 300).await;
    let other = create(db, &v, "Second memo", 300).await;
    let req =
        json!({"request_id":Uuid::new_v4(),"bill_id":b,"credit_id":c["id"],"amount_cents":100});
    let who = person("approver");
    let original = commit(&db.state, &who, "credit.apply", req.clone())
        .await
        .unwrap();
    for (field, value) in [
        ("bill_id", json!(other_bill)),
        ("credit_id", other["id"].clone()),
    ] {
        let mut changed = req.clone();
        changed[field] = value;
        assert!(
            matches!(commit(&db.state, &who,"credit.apply",changed).await,
            Err(CommandError::Conflict(detail)) if detail.contains(field))
        );
    }
    unapply(db, &original["result"]["application"])
        .await
        .unwrap();
    assert!(matches!(commit(&db.state, &who,"credit.apply",req).await,
        Err(CommandError::Conflict(detail)) if detail.contains("application that has since been removed")));
    assert_eq!(read(db, &c).await["remaining_cents"], 300);
    assert_eq!(read(db, &other).await["remaining_cents"], 300);
    s.db.drop().await;
}

#[tokio::test]
async fn outside_payment_history_uses_the_dispute_and_live_credits_per_bill() {
    let Some(s) = db().await else { return };
    let db = &s.db;
    let v = acme(db).await;
    let c = create(db, &v, "Memo-6", 2000).await;
    let mut expected = HashMap::new();
    for (number, withheld, applied, paid) in [
        ("D-1", 700, 0, 9300),
        ("DC-2", 700, 2000, 7300),
        ("FULL-3", 0, 0, 10000),
    ] {
        let b = bill(&db.state, &agent("intake"), &v, number, 10000).await;
        if withheld > 0 {
            dispute(db, &b, withheld, "Missing part").await;
        }
        if applied > 0 {
            apply(db, &c, &b, applied).await.unwrap();
        }
        let who = person("payer");
        confirm(&db.state, &who, "bill.release", json!({"bill_id":b}))
            .await
            .unwrap();
        confirm(
            &db.state,
            &who,
            "bill.mark_paid",
            json!({"bill_id":b,"method":"check","paid_on":"2027-01-20"}),
        )
        .await
        .unwrap();
        expected.insert(b, paid);
    }
    let rows = commit(
        &db.state,
        &agent("reader"),
        "vendor.payments",
        json!({"vendor_id":v}),
    )
    .await
    .unwrap();
    for row in rows["result"]["payments"].as_array().unwrap() {
        assert_eq!(row["kind"], "outside");
        let amount = expected.remove(row["bill_id"].as_str().unwrap()).unwrap();
        assert_eq!(row["amount_cents"], amount);
    }
    assert!(expected.is_empty());
    s.db.drop().await;
}
