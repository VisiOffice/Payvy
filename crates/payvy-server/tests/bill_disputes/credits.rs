use super::*;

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
    let c = create(db, &v, "CM-031", 10_000).await;
    let b = bill(&db.state, &agent("intake"), &v, "P-1", 45_500).await;
    let c = apply(db, &c, &b, 2_000).await.unwrap();
    assert_eq!(c["applied_cents"], 2_000);
    assert_eq!(read(db, &c).await["remaining_cents"], 8_000);
    let one = get_bill(db, &b).await;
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
    let released = confirm(
        &db.state,
        &person("payer"),
        "bill.release",
        json!({"bill_id":b}),
    )
    .await
    .unwrap();
    assert_eq!(released["result"]["payment_plan"]["amount_cents"], 43_500);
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
    assert_eq!(get_bill(db, &b).await["bill"]["state"], "paid");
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
    let Some(s) = db().await else { return };
    let db = &s.db;
    connect(db).await;
    let v = acme(db).await;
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
