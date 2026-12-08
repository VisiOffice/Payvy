use super::*;

/// Every field except the two intentional additions must survive filing backup,
/// including the approval turn, PO view, invoice stack, dispute and payable amount.
fn approved_record(mut bill: Value) -> Value {
    let obj = bill.as_object_mut().unwrap();
    obj.remove("history");
    obj.remove("supporting_documents");
    bill
}

async fn read_and_mail_counts(db: &TestDb) -> (i64, i64, i64) {
    let mut tx = db
        .state
        .store
        .begin(payvy_store::DEFAULT_ORG)
        .await
        .unwrap();
    sqlx::query_as("SELECT (SELECT count(*) FROM extractions), (SELECT count(*) FROM ai_usage_attempts), (SELECT count(*) FROM notifications)")
        .fetch_one(&mut *tx).await.unwrap()
}

#[tokio::test]
async fn supporting_documents_preserve_approval_duties_and_the_entire_bill() {
    let Some(db) = TestDb::with_storage().await else {
        return;
    };
    let ap = agent("clerk");
    let reviewer = person("reviewer");
    let v = vendor(&db.state, &ap, "Supply").await;
    set_workflow(
        &db.state,
        &reviewer,
        Some(&v),
        json!([{"id":"ok","type":"approve"},{"id":"pay","type":"pay","release":"manual"}]),
    )
    .await;
    commit(
        &db.state,
        &reviewer,
        "approval_rules.set",
        json!({"submitter_cannot_approve":true}),
    )
    .await
    .unwrap();
    let source = upload(&db, &ap, &pdf(2)).await;
    arrange(&db, &ap, &source, 0, order(&[2, 1])).await.unwrap();
    let bill = commit(&db.state,&ap,"bill.create",json!({"vendor_id":v,"invoice_number":"ABC-33","invoice_date":"2027-01-03","document_id":source,"amount_cents":4200,"lines":[{"description":"Delivery","amount_cents":4200}]})).await.unwrap()["result"]["bill"]["id"].clone();
    let backup = upload(&db, &reviewer, &pdf(3)).await;
    let ids = json!({"bill_id":bill,"document_id":backup});
    // The person who uploaded AND filed backup still has their approval turn.
    commit(&db.state, &reviewer, "bill.attach_document", ids.clone())
        .await
        .unwrap();
    commit(
        &db.state,
        &reviewer,
        "bill.approve",
        json!({"bill_id":bill}),
    )
    .await
    .unwrap();
    commit(&db.state, &reviewer, "bill.detach_document", ids.clone())
        .await
        .unwrap();
    let before = commit(&db.state, &ap, "bill.get", json!({"bill_id":bill}))
        .await
        .unwrap()["result"]
        .clone();
    assert!(!before["approvals"].as_array().unwrap().is_empty());
    let counts = read_and_mail_counts(&db).await;
    let mut with_note = ids.clone();
    with_note["note"] = json!("Signed ticket");
    let result = commit(&db.state, &ap, "bill.attach_document", with_note)
        .await
        .unwrap();
    assert_eq!(
        result["events"],
        json!(["bill.document_attached", "document.attached"])
    );
    assert_eq!(
        result["result"]["supporting_documents"][0]["note"],
        "Signed ticket"
    );
    assert_eq!(
        result["result"]["supporting_documents"][0]["added_by"],
        "clerk"
    );
    assert_eq!(
        approved_record(before.clone()),
        approved_record(result["result"].clone())
    );
    let doc = get(&db, &ap, &backup).await;
    assert_eq!(doc["supports_bill_id"], bill);
    assert_eq!(doc["document"]["status"], "supporting");
    assert_eq!(doc["pages"]["locked"], false);
    assert_eq!(
        arrange(&db, &ap, &backup, 0, order(&[3, 2, 1]))
            .await
            .unwrap()["events"],
        json!(["document.arranged"])
    );
    assert!(arrange(&db, &ap, &source, 1, order(&[1, 2])).await.is_err());
    assert!(
        commit(&db.state, &ap, "bill.attach_document", ids.clone())
            .await
            .is_err()
    );
    assert!(matches!(
        commit(&db.state, &ap, "bill.detach_document", ids.clone()).await,
        Err(CommandError::PersonOnly(_))
    ));
    let other = Actor::administrator(db.add_org().await, "other");
    let foreign_doc = upload(&db, &other, &pdf(1)).await;
    assert!(
        commit(
            &db.state,
            &other,
            "bill.attach_document",
            json!({"bill_id":bill,"document_id":foreign_doc})
        )
        .await
        .is_err()
    );
    assert!(
        commit(
            &db.state,
            &other,
            "document.get",
            json!({"document_id":backup})
        )
        .await
        .is_err()
    );
    let mut tx = db.state.store.begin(other.org_id).await.unwrap();
    assert!(
        payvy_store::supporting_documents::list(&mut tx, bill.as_str().unwrap().parse().unwrap())
            .await
            .unwrap()
            .is_empty()
    );
    // The joined list alone could be empty because documents also have RLS.
    let raw: i64 = sqlx::query_scalar("SELECT count(*) FROM bill_supporting_documents")
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    assert_eq!(raw, 0);
    let refused=sqlx::query("INSERT INTO bill_supporting_documents (org_id,bill_id,document_id,added_by,added_at) VALUES ($1,$2::uuid,$3::uuid,'other',now())")
        .bind(payvy_store::DEFAULT_ORG).bind(bill.as_str().unwrap()).bind(&source).execute(&mut *tx).await.unwrap_err();
    assert_eq!(
        refused.as_database_error().unwrap().code().as_deref(),
        Some("42501")
    );
    drop(tx);
    let detached = commit(&db.state, &reviewer, "bill.detach_document", ids.clone())
        .await
        .unwrap();
    assert_eq!(
        detached["events"],
        json!(["bill.document_detached", "document.detached"])
    );
    assert!(
        detached["result"]["supporting_documents"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    let after = commit(&db.state, &ap, "bill.get", json!({"bill_id":bill}))
        .await
        .unwrap();
    assert_eq!(
        approved_record(after["result"].clone()),
        approved_record(before)
    );
    assert_eq!(read_and_mail_counts(&db).await, counts);
    assert!(
        commit(&db.state, &reviewer, "bill.detach_document", ids.clone())
            .await
            .is_err()
    );
    let doc = get(&db, &ap, &backup).await;
    assert_eq!(doc["document"]["status"], "inbox");
    assert_eq!(doc["pages"]["arrangement"][0]["page"], 3);
    let mut tx = db
        .state
        .store
        .begin(payvy_store::DEFAULT_ORG)
        .await
        .unwrap();
    let removed: Vec<String>=sqlx::query_scalar("SELECT removed_by FROM bill_supporting_documents WHERE document_id=$1::uuid AND removed_at IS NOT NULL").bind(&backup).fetch_all(&mut *tx).await.unwrap();
    assert_eq!(removed, vec!["reviewer", "reviewer"]);
    drop(tx);
    common::confirm(
        &db.state,
        &reviewer,
        "bill.release",
        json!({"bill_id":bill}),
    )
    .await
    .unwrap();
    commit(&db.state, &ap, "bill.attach_document", ids.clone())
        .await
        .unwrap();
    commit(&db.state, &reviewer, "bill.detach_document", ids.clone())
        .await
        .unwrap();
    common::confirm(
        &db.state,
        &reviewer,
        "bill.mark_paid",
        json!({"bill_id":bill,"method":"check","paid_on":"2027-01-20"}),
    )
    .await
    .unwrap();
    commit(&db.state, &ap, "bill.attach_document", ids)
        .await
        .unwrap();
    db.drop().await;
}

#[tokio::test]
async fn supporting_filing_refuses_ineligible_documents_bills_and_duplicate_bytes() {
    let Some(db) = TestDb::with_storage().await else {
        return;
    };
    let who = person("reviewer");
    let v = vendor(&db.state, &who, "Supplier").await;
    let source = upload(&db, &who, &pdf(3)).await;
    let split = commit(
        &db.state,
        &who,
        "document.split",
        json!({"document_id":source,"expected_version":0,"groups":[[1],[2],[3]]}),
    )
    .await
    .unwrap();
    let parts = split["result"]["documents"].as_array().unwrap();
    let filed = upload(&db, &who, &pdf(1)).await;
    let bill=commit(&db.state,&who,"bill.create",json!({"vendor_id":v,"invoice_number":"D","invoice_date":"2027-01-01","amount_cents":2400,"document_id":filed})).await.unwrap()["result"]["bill"]["id"].clone();
    let trash = upload(&db, &who, &pdf(2)).await;
    commit(
        &db.state,
        &who,
        "document.trash",
        json!({"document_id":trash,"reason":"Set aside"}),
    )
    .await
    .unwrap();
    for doc in [&trash, &source, &filed] {
        assert!(matches!(
            commit(
                &db.state,
                &who,
                "bill.attach_document",
                json!({"bill_id":bill,"document_id":doc})
            )
            .await,
            Err(CommandError::Conflict(_))
        ));
    }
    let ids = json!({"bill_id":bill,"document_id":parts[0]["id"]});
    let mut long = ids.clone();
    long["note"] = json!("x".repeat(241));
    assert!(
        commit(&db.state, &who, "bill.attach_document", long)
            .await
            .is_err()
    );
    commit(&db.state, &who, "bill.attach_document", ids.clone())
        .await
        .unwrap();
    assert!(
        matches!(commit(&db.state,&who,"bill.attach_document",json!({"bill_id":bill,"document_id":parts[1]["id"]})).await,Err(CommandError::Conflict(m)) if m.contains("already attached"))
    );
    assert!(
        commit(
            &db.state,
            &who,
            "document.unsplit",
            json!({"document_id":parts[0]["id"]})
        )
        .await
        .is_err()
    );
    assert!(
        commit(
            &db.state,
            &who,
            "document.split",
            json!({"document_id":parts[0]["id"],"expected_version":1,"groups":[[1]]})
        )
        .await
        .is_err()
    );
    commit(&db.state, &who, "bill.detach_document", ids.clone())
        .await
        .unwrap();
    common::confirm(
        &db.state,
        &who,
        "bill.void",
        json!({"bill_id":bill,"reason":"Entered twice"}),
    )
    .await
    .unwrap();
    assert!(
        matches!(commit(&db.state,&who,"bill.attach_document",ids).await,Err(CommandError::Conflict(m)) if m.contains("void"))
    );
    let rejected = common::bill(&db.state, &who, &v, "R", 2400).await;
    commit(
        &db.state,
        &who,
        "bill.reject",
        json!({"bill_id":rejected,"reason":"Wrong invoice"}),
    )
    .await
    .unwrap();
    assert!(
        matches!(commit(&db.state,&who,"bill.attach_document",json!({"bill_id":rejected,"document_id":parts[0]["id"]})).await,Err(CommandError::Conflict(m)) if m.contains("rejected"))
    );
    db.drop().await;
}

#[tokio::test]
async fn supporting_upload_never_enters_the_background_reader_queue() {
    let Some(db) = TestDb::with_storage().await else {
        return;
    };
    let who = person("reviewer");
    let backup = commit(
        &db.state,
        &who,
        "document.upload",
        json!({"filename":"ticket.pdf","supporting":true,
        "content_base64":base64::engine::general_purpose::STANDARD.encode(pdf(1))}),
    )
    .await
    .unwrap()["result"]["id"]
        .clone();
    let normal = upload(&db, &who, &pdf(1)).await;
    let v = vendor(&db.state, &who, "Supply").await;
    let bill = common::bill(&db.state, &who, &v, "B", 1000).await;
    let ids = json!({"document_id":backup,"bill_id":bill});
    for command in [
        None,
        Some("bill.attach_document"),
        Some("bill.detach_document"),
    ] {
        if let Some(command) = command {
            commit(&db.state, &who, command, ids.clone()).await.unwrap();
        }
        let mut tx = db
            .state
            .store
            .begin(payvy_store::DEFAULT_ORG)
            .await
            .unwrap();
        let now = *db.clock.lock().unwrap();
        let queue = payvy_store::documents_to_extract(
            &mut tx,
            now,
            chrono::Duration::minutes(15),
            3,
            50,
            None,
        )
        .await
        .unwrap();
        assert_eq!(queue.len(), 1);
        assert_eq!(queue[0].id.to_string(), normal);
    }
    db.drop().await;
}

#[tokio::test]
async fn supporting_a_disputed_bill_preserves_its_live_po_exception_and_payable_amount() {
    let Some(db) = TestDb::with_storage().await else {
        return;
    };
    let who = person("reviewer");
    let v = vendor(&db.state, &who, "Dispatch").await;
    commit(&db.state, &who, "po.configure", json!({"enabled":true}))
        .await
        .unwrap();
    commit(
        &db.state,
        &who,
        "person.add",
        json!({"email":"buyer@example.com","name":"Buyer","actor":"buyer"}),
    )
    .await
    .unwrap();
    let po = commit(
        &db.state,
        &who,
        "po.create",
        json!({"vendor_id":v,"owner":"buyer","po_number":"P1","authorized_cents":20000}),
    )
    .await
    .unwrap()["result"]["id"]
        .clone();
    commit(&db.state, &who, "po.activate", json!({"po_id":po}))
        .await
        .unwrap();
    let bill=commit(&db.state,&who,"bill.create",json!({"vendor_id":v,"invoice_date":"2027-01-01","invoice_number":"D1","amount_cents":5000,"po_number":"P1"})).await.unwrap()["result"]["bill"]["id"].clone();
    commit(
        &db.state,
        &who,
        "bill.dispute",
        json!({"bill_id":bill,"disputed_cents":1000,"reason":"Check delivery quantity"}),
    )
    .await
    .unwrap();
    commit(
        &db.state,
        &who,
        "po.suspend",
        json!({"po_id":po,"reason":"Review order"}),
    )
    .await
    .unwrap();
    let backup = upload(&db, &who, &pdf(1)).await;
    // This reading would stack as a revision if somebody entered it as an invoice.
    let reading = json!({"kind":"invoice","vendor_name":"Dispatch","invoice_number":"D1","invoice_date":"2027-01-01","currency":"USD","total":"40.00","lines":[{"description":"Service","amount":"40.00"}]});
    commit(
        &db.state,
        &who,
        "document.submit_reading",
        json!({"document_id":backup,"reading":reading}),
    )
    .await
    .unwrap();
    let before = commit(&db.state, &who, "bill.get", json!({"bill_id":bill}))
        .await
        .unwrap()["result"]
        .clone();
    assert_eq!(before["received_count"], 1);
    assert_eq!(before["payable_cents"], 4000);
    assert_eq!(before["dispute"]["status"], "open");
    assert!(
        !before["purchase_orders"]["allocations"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert!(
        !before["purchase_orders"]["exceptions"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    let before = approved_record(before);
    for cmd in ["bill.attach_document", "bill.detach_document"] {
        let after = commit(
            &db.state,
            &who,
            cmd,
            json!({"bill_id":bill,"document_id":backup}),
        )
        .await
        .unwrap();
        assert_eq!(approved_record(after["result"].clone()), before);
    }
    db.drop().await;
}

#[tokio::test]
async fn filing_backup_neither_notifies_nor_restarts_approval_reminders() {
    use payvy_server::{auth::Auth, mailer::Mailer, notification_worker};
    let Some(mut db) = TestDb::with_storage().await else {
        return;
    };
    let sent = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    db.state = db.state.clone().with_auth(Auth::new(
        "https://payvy.example",
        Mailer::Memory(sent.clone()),
    ));
    let admin = person("admin");
    commit(&db.state,&admin,"person.add",json!({"actor":"reviewer","name":"Reviewer","email":"reviewer@example.com","roles":["approver"]})).await.unwrap();
    commit(
        &db.state,
        &admin,
        "notification.configure",
        json!({"enabled":true,"reminders":true}),
    )
    .await
    .unwrap();
    let v = vendor(&db.state, &admin, "Supplies").await;
    set_workflow(&db.state,&admin,Some(&v),json!([{"type":"approve","id":"review","approvers":["reviewer"]},{"type":"pay","id":"pay","release":"manual"}])).await;
    let bill = common::bill(&db.state, &admin, &v, "N1", 1000).await;
    let document = upload(&db, &admin, &pdf(1)).await;
    let ids = json!({"document_id":document,"bill_id":bill});
    notification_worker::tick(&db.state).await.unwrap();
    assert_eq!(sent.lock().unwrap().len(), 1);
    db.advance(1);
    for cmd in ["bill.attach_document", "bill.detach_document"] {
        commit(&db.state, &admin, cmd, ids.clone()).await.unwrap();
        notification_worker::tick(&db.state).await.unwrap();
        assert_eq!(sent.lock().unwrap().len(), 1);
    }
    db.advance(1);
    notification_worker::tick(&db.state).await.unwrap();
    assert_eq!(
        sent.lock().unwrap().len(),
        2,
        "the scheduled reminder is still on its original clock"
    );
    db.drop().await;
}
