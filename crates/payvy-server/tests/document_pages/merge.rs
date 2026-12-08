use super::*;

fn merge_input(first: &str, v: i32, second: &str, w: i32) -> Value {
    json!({"document_id":first,"expected_version":v,"other_document_id":second,"other_expected_version":w})
}

#[tokio::test]
async fn merge_keeps_originals_and_page_identity_through_arrange_split_and_undo() {
    let Some(db) = TestDb::with_storage().await else {
        return;
    };
    let ap = agent("collator");
    let a = pdf(2);
    let b = pdf(2);
    let first = upload(&db, &ap, &a).await;
    let second = upload(&db, &ap, &b).await;
    let prior = arrange(
        &db,
        &ap,
        &second,
        0,
        json!([{"page":2,"rotation":90},{"page":1,"hidden":true}]),
    )
    .await
    .unwrap()["result"]["pages"]["arrangement"]
        .clone();
    for input in [
        merge_input(&first, 0, &first, 0),
        merge_input(&first, 1, &second, 1),
        merge_input(&first, 0, &second, 0),
    ] {
        assert!(
            commit(&db.state, &ap, "document.merge", input)
                .await
                .is_err()
        );
    }
    let other = Actor::administrator(db.add_org().await, "foreign");
    let foreign = upload(&db, &other, &pdf(1)).await;
    for (left, right) in [(&first, &foreign), (&foreign, &first)] {
        assert!(matches!(
            commit(
                &db.state,
                &other,
                "document.merge",
                merge_input(left, 0, right, 0)
            )
            .await,
            Err(CommandError::NotFound(_))
        ));
    }
    let merged = commit(
        &db.state,
        &ap,
        "document.merge",
        merge_input(&first, 0, &second, 1),
    )
    .await
    .unwrap();
    assert_eq!(
        merged["events"],
        json!(["document.merged", "document.merged"])
    );
    let d = &merged["result"];
    assert_eq!(d["can_unmerge"], true);
    assert_eq!(d["history"][0]["actor"], "collator");
    let pages = &d["pages"]["arrangement"];
    assert_eq!(
        pages[2],
        json!({"page":3,"source":{"document_id":second,"page":2},"rotation":90,"hidden":false})
    );
    assert_eq!(pages[3]["hidden"], true);
    for (id, bytes) in [(&first, &a), (&second, &b)] {
        let url = d["pages"]["sources"][id]["download_url"].as_str().unwrap();
        assert_eq!(
            reqwest::get(url)
                .await
                .unwrap()
                .bytes()
                .await
                .unwrap()
                .as_ref(),
            bytes
        );
        assert!(commit(&db.state,&ap,"document.upload",json!({"filename":"resent.pdf","content_base64":base64::engine::general_purpose::STANDARD.encode(bytes)})).await.is_err());
    }
    let donor = get(&db, &ap, &second).await;
    assert_eq!(donor["document"]["merged_into"], first);
    assert_eq!(donor["pages"]["locked"], true);
    assert_eq!(donor["pages"]["arrangement"], json!([]));
    assert!(
        commit(
            &db.state,
            &ap,
            "document.merge",
            merge_input(&first, 1, &second, 2)
        )
        .await
        .is_err()
    );
    let mut reordered = json!([pages[2], pages[0], pages[3], pages[1]]);
    reordered[0]["source"]["document_id"] = json!(foreign);
    assert!(
        arrange(&db, &ap, &first, 1, reordered.clone())
            .await
            .is_err()
    );
    reordered[0].as_object_mut().unwrap().remove("source");
    let arranged = arrange(&db, &ap, &first, 1, reordered).await.unwrap();
    assert_eq!(arranged["result"]["pages"]["arrangement"][0], pages[2]);
    let split = commit(
        &db.state,
        &ap,
        "document.split",
        json!({"document_id":first,"expected_version":2,"groups":[[3,1]]}),
    )
    .await
    .unwrap();
    let part = split["result"]["documents"][0]["id"].as_str().unwrap();
    assert_eq!(
        get(&db, &ap, part).await["pages"]["arrangement"][0],
        pages[2]
    );
    let undo = json!({"document_id":first});
    assert!(
        matches!(commit(&db.state,&ap,"document.unmerge",undo.clone()).await,Err(CommandError::Conflict(reason)) if reason.contains("split-off"))
    );
    commit(
        &db.state,
        &ap,
        "document.unsplit",
        json!({"document_id":part}),
    )
    .await
    .unwrap();
    assert!(
        commit(&db.state, &other, "document.unmerge", undo.clone())
            .await
            .is_err()
    );
    let back = commit(&db.state, &ap, "document.unmerge", undo.clone())
        .await
        .unwrap();
    assert_eq!(
        back["events"],
        json!(["document.unmerged", "document.unmerged"])
    );
    let donor = get(&db, &ap, &second).await;
    assert_eq!(donor["pages"]["arrangement"], prior);
    assert_eq!(donor["document"]["status"], "inbox");
    assert!(
        commit(&db.state, &ap, "document.unmerge", undo)
            .await
            .is_err()
    );
    let third = upload(&db, &ap, &pdf(1)).await;
    let m = commit(
        &db.state,
        &ap,
        "document.merge",
        merge_input(&first, 5, &second, 3),
    )
    .await
    .unwrap();
    assert_eq!(
        m["result"]["pages"]["arrangement"][2]["page"], 5,
        "old imported IDs stay retired"
    );
    commit(
        &db.state,
        &ap,
        "document.merge",
        merge_input(&first, 6, &third, 0),
    )
    .await
    .unwrap();
    commit(
        &db.state,
        &ap,
        "document.unmerge",
        json!({"document_id":first}),
    )
    .await
    .unwrap();
    assert_eq!(get(&db, &ap, &third).await["document"]["status"], "inbox");
    assert_eq!(get(&db, &ap, &second).await["document"]["status"], "merged");
    db.drop().await;
}

#[tokio::test]
async fn merged_files_are_read_in_one_call_then_pinned_and_resends_still_stack() {
    let Some(mut db) = TestDb::with_storage().await else {
        return;
    };
    let ap = agent("clerk");
    let v = vendor(&db.state, &ap, "Scan supplier").await;
    let resent_file = upload(&db, &ap, &pdf(1)).await;
    db.advance(1);
    let left = pdf(1);
    let right = pdf(1);
    let first = upload(&db, &ap, &left).await;
    let donor_uploader = person("scanner");
    let second = upload(&db, &donor_uploader, &right).await;
    set_workflow(
        &db.state,
        &person("admin"),
        Some(&v),
        json!([{"id":"ok","type":"approve"},{"id":"pay","type":"pay","release":"manual"}]),
    )
    .await;
    commit(
        &db.state,
        &person("admin"),
        "approval_rules.set",
        json!({"submitter_cannot_approve":true}),
    )
    .await
    .unwrap();
    let left = base64::engine::general_purpose::STANDARD.encode(left);
    let right = base64::engine::general_purpose::STANDARD.encode(right);
    let app=axum::Router::new().route("/chat/completions",post(move |Json(body):Json<Value>| {
        let (left,right)=(left.clone(),right.clone());
        async move {
            let content=body["messages"][1]["content"].as_array().unwrap();
            let files=content.iter().filter_map(|c|c["file"]["file_data"].as_str()).collect::<Vec<_>>();
            let number=files.iter().position(|f|f.ends_with(&left)).map(|i|i+1).unwrap();
            let other=files.iter().position(|f|f.ends_with(&right)).map(|i|i+1);
            let total=match other {
                None=>"10.00",
                Some(other)=>{
                    let manifest=content.last().unwrap()["text"].as_str().unwrap();
                    assert!(manifest.contains(&format!("Page 1 = file {number} page 1")));
                    assert!(manifest.contains(&format!("Page 2 = file {other} page 1")));
                    "42.00"
                }
            };
            let read=json!({"kind":"invoice","vendor_name":"Scan supplier","invoice_number":"M-77","invoice_date":"2027-01-01","currency":"USD","total":total,"lines":[{"description":"Parts","amount":total}]});
            Json(json!({"model":"test","choices":[{"message":{"content":read.to_string()},"finish_reason":"stop"}]}))
        }
    }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    db.state = db.state.clone().with_extractor(
        Extractor::new(Config {
            provider: Provider::OpenAiCompatible,
            base_url: format!("http://{addr}"),
            api_key: None,
            model: "test".into(),
        })
        .unwrap(),
    );
    commit(
        &db.state,
        &ap,
        "document.extract",
        json!({"document_id":first}),
    )
    .await
    .unwrap();
    let m = commit(
        &db.state,
        &ap,
        "document.merge",
        merge_input(&first, 0, &second, 0),
    )
    .await
    .unwrap();
    assert_eq!(m["result"]["extractions"][0]["out_of_date"], true);
    db.advance(1);
    let r = commit(
        &db.state,
        &ap,
        "document.extract",
        json!({"document_id":first,"again":true}),
    )
    .await
    .unwrap();
    assert_eq!(r["result"]["bill_input"]["amount_cents"], 4200, "{r}");
    let b = commit(
        &db.state,
        &ap,
        "bill.create",
        r["result"]["bill_input"].clone(),
    )
    .await
    .unwrap();
    let bill = &b["result"]["bill"]["id"];
    assert_eq!(
        b["result"]["arrangement"]["pages"],
        m["result"]["pages"]["arrangement"]
    );
    assert_eq!(
        b["result"]["arrangement"]["arrangement_id"],
        m["result"]["pages"]["arrangement_id"]
    );
    assert!(
        commit(
            &db.state,
            &ap,
            "document.unmerge",
            json!({"document_id":first})
        )
        .await
        .is_err()
    );
    assert!(matches!(
        commit(
            &db.state,
            &donor_uploader,
            "bill.approve",
            json!({"bill_id":bill})
        )
        .await,
        Err(CommandError::Conflict(_)) | Err(CommandError::Forbidden(_))
    ));
    let resent=commit(&db.state,&ap,"bill.create",json!({"vendor_id":v,"invoice_number":"M77","invoice_date":"2027-01-01","amount_cents":4200,"document_id":resent_file})).await.unwrap();
    assert_eq!(&resent["result"]["bill"]["id"], bill);
    assert_eq!(resent["result"]["received_count"], 2);
    assert_eq!(resent["result"]["documents"][0]["id"], first);
    assert_eq!(resent["result"]["arrangement"], b["result"]["arrangement"]);
    db.drop().await;
}

#[tokio::test]
async fn merge_and_attach_accept_only_inbox_pages_and_preview_keeps_both_originals() {
    use payvy_server::commands::{self, Mode};
    let Some(db) = TestDb::with_storage().await else {
        return;
    };
    let who = person("reviewer");
    let first = upload(&db, &who, &pdf(1)).await;
    let second = upload(&db, &who, &pdf(1)).await;
    let input = merge_input(&first, 0, &second, 0);
    commands::run(
        &db.state,
        &who,
        "document.merge",
        input.clone(),
        Mode::Preview,
    )
    .await
    .unwrap();
    for id in [&first, &second] {
        let d = get(&db, &who, id).await;
        assert_eq!(d["pages"]["version"], 0);
        assert_eq!(d["history"].as_array().unwrap().len(), 1);
    }
    let v = vendor(&db.state, &who, "Files").await;
    set_workflow(
        &db.state,
        &who,
        Some(&v),
        json!([{"id":"ok","type":"approve"},{"id":"pay","type":"pay","release":"manual"}]),
    )
    .await;
    let b = common::bill(&db.state, &who, &v, "M1", 1000).await;
    let filing = json!({"bill_id":b,"document_id":second});
    commands::run(
        &db.state,
        &who,
        "bill.attach_document",
        filing.clone(),
        Mode::Preview,
    )
    .await
    .unwrap();
    assert_eq!(get(&db, &who, &second).await["document"]["status"], "inbox");
    let broken = upload(&db, &who, b"%PDF-1.4\ninvalid\n%%EOF").await;
    let trash = upload(&db, &who, &pdf(1)).await;
    commit(
        &db.state,
        &who,
        "document.trash",
        json!({"document_id":trash,"reason":"Receipt"}),
    )
    .await
    .unwrap();
    let split = upload(&db, &who, &pdf(1)).await;
    commit(
        &db.state,
        &who,
        "document.split",
        json!({"document_id":split,"expected_version":0,"groups":[[1]]}),
    )
    .await
    .unwrap();
    let filed = upload(&db, &who, &pdf(1)).await;
    let bill=commit(&db.state,&who,"bill.create",json!({"document_id":filed,"vendor_id":v,"invoice_date":"2027-01-01","invoice_number":"M2","amount_cents":1000})).await.unwrap();
    commit(
        &db.state,
        &who,
        "bill.approve",
        json!({"bill_id":bill["result"]["bill"]["id"]}),
    )
    .await
    .unwrap();
    commit(&db.state, &who, "bill.attach_document", filing.clone())
        .await
        .unwrap();
    for (id, reason) in [
        (&broken, "counted"),
        (&trash, "trashed"),
        (&split, "split"),
        (&filed, "filed"),
        (&second, "supporting"),
    ] {
        for args in [merge_input(&first, 0, id, 0), merge_input(id, 0, &first, 0)] {
            assert!(
                matches!(commit(&db.state,&who,"document.merge",args).await, Err(CommandError::Conflict(m)) if m.contains(reason)),
                "{reason}"
            );
        }
    }
    commit(&db.state, &who, "bill.detach_document", filing)
        .await
        .unwrap();
    commit(&db.state, &who, "document.merge", input)
        .await
        .unwrap();
    assert!(
        commit(
            &db.state,
            &who,
            "bill.attach_document",
            json!({"bill_id":b,"document_id":second})
        )
        .await
        .is_err()
    );
    commit(
        &db.state,
        &who,
        "document.trash",
        json!({"document_id":first,"reason":"Wrong scan"}),
    )
    .await
    .unwrap();
    assert!(
        matches!(commit(&db.state,&who,"document.unmerge",json!({"document_id":first})).await,Err(CommandError::Conflict(m)) if m.contains("trashed"))
    );
    db.drop().await;
}

#[tokio::test]
async fn a_batch_on_merged_pages_and_vendor_hiding_keep_the_source_file() {
    let Some(db) = TestDb::with_storage().await else {
        return;
    };
    let who = person("reviewer");
    let v = vendor(&db.state, &who, "Page Test Supplier").await;
    commit(
        &db.state,
        &who,
        "vendor.page_rule_add",
        json!({"vendor_id":v,"page_kind":"terms"}),
    )
    .await
    .unwrap();
    let head = upload(&db, &who, &pdf(1)).await;
    let tail = upload(&db, &who, &pdf(3)).await;
    arrange(
        &db,
        &who,
        &tail,
        0,
        json!([{"page":1,"hidden":true},{"page":2},{"page":3}]),
    )
    .await
    .unwrap();
    arrange(&db, &who, &tail, 1, order(&[1, 2, 3]))
        .await
        .unwrap();
    let donor_read = json!({"kind":"invoice","vendor_name":"Page Test Supplier","invoice_number":"B1","invoice_date":"2027-01-01","total":"42.00","currency":"USD","lines":[{"description":"Service","amount":"42.00"}],
        "page_kinds":[{"kind":"invoice","page":1},{"kind":"terms","page":3}]});
    commit(
        &db.state,
        &who,
        "document.submit_reading",
        json!({"document_id":tail,"reading":donor_read}),
    )
    .await
    .unwrap();
    commit(
        &db.state,
        &who,
        "document.merge",
        merge_input(&head, 0, &tail, 3),
    )
    .await
    .unwrap();
    let read = json!({"kind":"invoice","vendor_name":"Page Test Supplier","invoice_number":"B1","invoice_date":"2027-01-01","total":"42.00","currency":"USD","lines":[{"description":"Service","amount":"42.00"}],
        "page_kinds":[{"kind":"invoice","page":1},{"kind":"terms","page":2},{"kind":"terms","page":3}]});
    commit(
        &db.state,
        &who,
        "document.submit_reading",
        json!({"document_id":head,"reading":read}),
    )
    .await
    .unwrap();
    let d = get(&db, &who, &head).await;
    assert!(
        d["pages"]["rule_hidden"]
            .as_array()
            .unwrap()
            .iter()
            .any(|rule| rule["page"] == 4 && rule["page_kind"] == "terms"),
        "the original rule still explains why imported page 4 is hidden"
    );
    assert_eq!(
        d["pages"]["arrangement"][2],
        json!({"page":3,"source":{"document_id":tail,"page":2},"rotation":0,"hidden":true})
    );
    assert_eq!(
        d["pages"]["arrangement"][1]["hidden"], false,
        "a person restored this page before merging"
    );
    let batch=commit(&db.state,&who,"document.create_bills",json!({"document_id":head,"expected_version":2,"request_id":uuid::Uuid::new_v4(),"groups":[[2],[1]],"leftover":[]})).await.unwrap();
    let part = batch["result"]["parts"][0]["document_id"].as_str().unwrap();
    assert_eq!(
        get(&db, &who, part).await["pages"]["arrangement"][0]["source"],
        json!({"document_id":tail,"page":1})
    );
    db.drop().await;
}

#[tokio::test]
async fn undo_returns_the_donor_even_if_only_its_pages_were_visible() {
    let Some(db) = TestDb::with_storage().await else {
        return;
    };
    let who = agent("clerk");
    let head = upload(&db, &who, &pdf(1)).await;
    let tail = upload(&db, &who, &pdf(1)).await;
    commit(
        &db.state,
        &who,
        "document.merge",
        merge_input(&head, 0, &tail, 0),
    )
    .await
    .unwrap();
    let hidden = arrange(
        &db,
        &who,
        &head,
        1,
        json!([{"page":2},{"page":1,"hidden":true}]),
    )
    .await
    .unwrap();
    assert_eq!(hidden["result"]["can_unmerge"], true);
    let back = commit(
        &db.state,
        &who,
        "document.unmerge",
        json!({"document_id":head}),
    )
    .await
    .unwrap();
    assert_eq!(
        back["result"]["pages"]["arrangement"],
        json!([{"page":1,"hidden":false,"rotation":0}])
    );
    assert_eq!(get(&db, &who, &tail).await["document"]["status"], "inbox");
    db.drop().await;
}
