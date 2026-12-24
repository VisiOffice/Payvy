//! Recurring sites through the command boundary, including the injected clock.
mod common;
use common::{TestDb, agent, commit, confirm, person, set_workflow, vendor};
use serde_json::{Value, json};

async fn call(db: &TestDb, cmd: &str, input: Value) -> Value {
    commit(&db.state, &person("admin"), cmd, input)
        .await
        .unwrap()["result"]
        .clone()
}
#[tokio::test]
async fn live_names_addresses_resends_and_visible_vendor_scope() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    call(&db, "po.configure", json!({"enabled":true})).await;
    let v = vendor(&db.state, &person("admin"), "Service provider").await;
    let create = json!({"vendor_id":v,"name":"Yard","service_address":"18 Depot Street","vendor_reference":"C-7"});
    let a = commit(&db.state, &agent("setup"), "site.create", create.clone())
        .await
        .unwrap()["result"]["site"]["id"]
        .clone();
    for (name, address) in [("YARD", "39 Other Rd"), ("Other", "18 Depot St.")] {
        let r = commit(
            &db.state,
            &agent("setup"),
            "site.create",
            json!({"vendor_id":v,"name":name,"service_address":address}),
        )
        .await;
        assert!(r.is_err());
    }
    let other=call(&db,"site.create",json!({"vendor_id":v,"name":"Shop","service_address":"22 North Lane","vendor_reference":"C7"})).await["site"]["id"].clone();
    for (n, fields, expected) in [
        (
            "plain",
            json!({"service_address":"18 DEPOT ST., Chicago"}),
            a.clone(),
        ),
        (
            "near",
            json!({"service_address":"19 Depot Street","vendor_reference":"C7"}),
            Value::Null,
        ),
        ("amb", json!({"vendor_reference":"C7"}), Value::Null),
    ] {
        let mut input = fields;
        input["vendor_id"] = json!(v);
        input["po_number"] = json!(n);
        assert_eq!(call(&db, "po.create", input).await["site_id"], expected);
    }
    call(
        &db,
        "site.retire",
        json!({"site_id":other,"reason":"Lease ended"}),
    )
    .await;
    assert_eq!(
        call(
            &db,
            "po.create",
            json!({"vendor_id":v,"po_number":"reference","vendor_reference":"C7"})
        )
        .await["site_id"],
        a
    );
    assert!(
        call(
            &db,
            "po.create",
            json!({"vendor_id":v,"po_number":"retired","service_address":"22 North Ln"})
        )
        .await["site_id"]
            .is_null()
    );
    call(
        &db,
        "site.reactivate",
        json!({"site_id":other,"reason":"Lease renewed"}),
    )
    .await;
    assert!(
        commit(
            &db.state,
            &agent("a"),
            "site.update",
            json!({"site_id":a,"name":"Yard"})
        )
        .await
        .is_err()
    );
    assert!(
        commit(
            &db.state,
            &agent("a"),
            "site.update",
            json!({"site_id":a,"ledger_segment_ids":["9"]})
        )
        .await
        .is_err()
    );
    assert!(
        commit(
            &db.state,
            &agent("a"),
            "po.policy_set",
            json!({"vendor_id":v,"site_expectation":"enforce"})
        )
        .await
        .is_err()
    );
    assert!(
        commit(
            &db.state,
            &agent("a"),
            "vendor.card_set_sites",
            json!({"vendor_card_id":other,"site_ids":[a]})
        )
        .await
        .is_err()
    );
    call(&db,"person.add",json!({"name":"Owner","actor":"owner","email":"owner@example.com","roles":["vendor_owner"]})).await;
    let owner = payvy_server::Actor::person(payvy_store::DEFAULT_ORG, "owner");
    assert!(
        commit(&db.state, &owner, "site.get", json!({"site_id":a}))
            .await
            .is_err()
    );
    call(
        &db,
        "vendor.update",
        json!({"vendor_id":v,"owner_actor":"owner"}),
    )
    .await;
    assert!(
        commit(&db.state, &owner, "site.list", json!({"vendor_id":v}))
            .await
            .unwrap()["result"]["sites"]
            .as_array()
            .unwrap()
            .len()
            == 2
    );
    let outsider = payvy_server::Actor::administrator(db.add_org().await, "other");
    assert!(
        commit(&db.state, &outsider, "site.get", json!({"site_id":a}))
            .await
            .is_err()
    );
    db.drop().await;
}

#[tokio::test]
async fn expectation_pins_enforce_and_overrides_require_a_person() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    call(&db, "po.configure", json!({"enabled":true})).await;
    call(
        &db,
        "person.add",
        json!({"name":"Owner","actor":"owner","email":"owner@example.com","roles":["admin"]}),
    )
    .await;
    let v = vendor(&db.state, &person("admin"), "Rental").await;
    set_workflow(
        &db.state,
        &agent("setup"),
        Some(&v),
        json!([{"id":"pay","type":"pay","release":"auto"}]),
    )
    .await;
    let s=call(&db,"site.create",json!({"vendor_id":v,"name":"North shop","service_address":"10 Mill Rd","expectation":{"expected_cents":9900,"anchor_date":"2027-01-01","cadence":"every_days","every_days":7}})).await["site"]["id"].clone();
    let po=call(&db,"po.create",json!({"vendor_id":v,"po_number":"R1","authorized_cents":50000,"owner":"owner","service_address":"10 Mill Road","period_start":"2027-01-01","period_end":"2027-01-07"})).await["id"].clone();
    call(&db, "po.activate", json!({"po_id":po})).await;
    let create_bill = async |inv: &str| {
        commit(&db.state,&agent("setup"),"bill.create",json!({"vendor_id":v,"invoice_number":inv,"invoice_date":"2027-01-02","amount_cents":10000,"po_number":"R1"})).await.unwrap()["result"]["bill"]["id"].clone()
    };
    let first = create_bill("first").await;
    call(
        &db,
        "po.policy_set",
        json!({"vendor_id":v,"site_expectation":"enforce"}),
    )
    .await;
    let second = create_bill("second").await;
    let bill = async |id: &Value| call(&db, "bill.get", json!({"bill_id":id})).await;
    let f = bill(&first).await;
    assert_eq!(f["purchase_orders"]["site"]["id"], s);
    assert!(
        f["purchase_orders"]["exceptions"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert!(
        f["purchase_orders"]["notices"]
            .as_array()
            .unwrap()
            .iter()
            .any(|n| n["kind"] == "amount_differs")
    );
    let b = bill(&second).await;
    assert_eq!(
        b["purchase_orders"]["exceptions"].as_array().unwrap().len(),
        2
    );
    assert!(
        confirm(
            &db.state,
            &person("approver"),
            "bill.release",
            json!({"bill_id":second})
        )
        .await
        .is_err()
    );
    for _ in 0..2 {
        confirm(&db.state,&person("reviewer"),"po.override",json!({"bill_id":second,"authorized_excess_cents":0,"reason":"Verified invoice with vendor"})).await.unwrap();
    }
    assert_eq!(
        bill(&second).await["progress"]["status"],
        "awaiting_release"
    );
    confirm(
        &db.state,
        &person("approver"),
        "bill.release",
        json!({"bill_id":second}),
    )
    .await
    .unwrap();
    call(
        &db,
        "org.set_time_zone",
        json!({"time_zone":"America/Los_Angeles"}),
    )
    .await;
    // The empty January 8–14 period has a ten-day grace through the 24th.
    *db.clock.lock().unwrap() = "2027-01-25T07:59:59Z".parse().unwrap();
    let before = call(&db, "site.get", json!({"site_id":s})).await;
    assert!(
        !before["site"]["periods"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["missing"] == true)
    );
    *db.clock.lock().unwrap() = "2027-01-25T08:00:00Z".parse().unwrap();
    let after = call(&db, "site.get", json!({"site_id":s})).await;
    assert!(
        after["site"]["periods"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["missing"] == true)
    );
    db.drop().await;
}

#[tokio::test]
async fn a_site_reference_explains_a_failed_match_even_with_an_unrecognized_bill_address() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    call(&db, "po.configure", json!({"enabled":true})).await;
    call(
        &db,
        "person.add",
        json!({"name":"Manager","actor":"manager","email":"manager@example.com","roles":["admin"]}),
    )
    .await;
    let v = vendor(&db.state, &person("admin"), "Equipment hire").await;
    for number in ["s1", "s2"] {
        call(
            &db,
            "po.create",
            json!({"vendor_id":v,"po_number":number,"service_address":"71 Walnut Road"}),
        )
        .await;
    }
    let suggestions = call(&db, "site.suggest", json!({"vendor_id":v})).await;
    assert_eq!(suggestions["suggestions"][0]["po_count"], 2);
    let site = call(
        &db,
        "site.create",
        json!({"vendor_id":v,"name":"Workshop",
        "service_address":"71 Walnut Road","vendor_reference":"WH-85902"}),
    )
    .await["site"]["id"]
        .clone();
    assert_eq!(
        call(&db, "site.suggest", json!({"vendor_id":v})).await["suggestions"],
        json!([])
    );
    let po = call(
        &db,
        "po.create",
        json!({"vendor_id":v,"po_number":"s3","owner":"manager",
        "authorized_cents":10000,"service_address":"71 Walnut Rd."}),
    )
    .await;
    call(&db, "po.activate", json!({"po_id":po["id"]})).await;
    let inv = call(
        &db,
        "bill.create",
        json!({"vendor_id":v,"invoice_number":"R-1",
       "invoice_date":"2027-01-02","amount_cents":19700,"po_number":"WH-85902",
       "service_address":"75 Walnut Road"}),
    )
    .await["bill"]["id"]
        .clone();
    let preview = call(&db, "po.match_preview", json!({"bill_id":inv})).await;
    let candidate = &preview["candidates"][0];
    assert_eq!(candidate["same_site"], true);
    assert_eq!(candidate["same_reference"], true);
    assert_eq!(candidate["address_conflict"], true);
    assert_eq!(candidate["same_address"], false);
    assert_eq!(candidate["in_period"], false);
    assert_eq!(candidate["reference_conflict"], false);
    assert_eq!(
        candidate["printed"],
        json!({"service_address":false,"po_reference":false,"vendor_reference":true})
    );
    assert_eq!(preview["invoice_address"], "75 Walnut Road");
    assert_eq!(preview["invoice_reference"], "WH-85902");
    let checked = call(
        &db,
        "po.match_evidence",
        json!({
            "po_id":po["id"], "service_address":"71 WALNUT ROAD", "vendor_reference":"wh #85902",
            "po_reference":"S30"
        }),
    )
    .await;
    assert_eq!(
        checked["matches"],
        json!({"service_address":"matches","po_reference":"differs","vendor_reference":"matches"})
    );
    assert_eq!(
        call(
            &db,
            "po.match_preview",
            json!({"bill_id":inv,"invoice_text":"PO: S-3\n71 Walnut Road\nRef: WH-859021"})
        )
        .await["candidates"][0]["printed"],
        json!({"service_address":true,"po_reference":false,"vendor_reference":true})
    );
    let swapped = call(
        &db,
        "po.match_evidence",
        json!({"po_id":po["id"],"po_reference":"WH85902","vendor_reference":"s-3"}),
    )
    .await;
    assert_eq!(swapped["matches"]["vendor_reference"], "matches");
    assert_eq!(swapped["matches"]["po_reference"], "matches");
    let diagnosis = call(&db, "po.match_retry", json!({"bill_id":inv})).await;
    assert!(diagnosis["matched"].is_null());
    assert_eq!(diagnosis["diagnosis"]["site"]["id"], site);
    assert_eq!(diagnosis["diagnosis"]["site"]["pos"][0]["id"], po["id"]);
    db.drop().await;
}

/// Purchase orders usually exist before anyone creates the site: creating it
/// takes in the vendor's unassigned POs at that address, and only those.
#[tokio::test]
async fn creating_a_site_takes_in_the_purchase_orders_already_at_its_address() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    call(&db, "po.configure", json!({"enabled":true})).await;
    let v = vendor(&db.state, &person("admin"), "Container provider").await;
    let mut ids = Vec::new();
    for (n, address) in [
        ("P1", "444 N CANON DR, Beverly Hills"),
        ("P2", "444 North Canon Drive, Beverly Hills, CA"),
        ("P3", "11153 Washington Place"),
    ] {
        let po = call(
            &db,
            "po.create",
            json!({"vendor_id":v,"po_number":n,"service_address":address}),
        )
        .await;
        assert_eq!(po["site_id"], Value::Null);
        ids.push(po["id"].clone());
    }
    // One a person deliberately left without a site stays that way.
    let held = call(
        &db,
        "po.create",
        json!({"vendor_id":v,"po_number":"P4","service_address":"444 North Canon Drive"}),
    )
    .await["id"]
        .clone();
    let elsewhere = call(
        &db,
        "site.create",
        json!({"vendor_id":v,"name":"Elsewhere","service_address":"9 Other Road"}),
    )
    .await["site"]["id"]
        .clone();
    call(
        &db,
        "po.set_site",
        json!({"po_id":held,"site_id":elsewhere,"reason":"test"}),
    )
    .await;
    call(
        &db,
        "po.set_site",
        json!({"po_id":held,"site_id":null,"reason":"keep it out"}),
    )
    .await;

    let site = call(
        &db,
        "site.create",
        json!({"vendor_id":v,"name":"Beverly Hills","service_address":"444 North Canon Drive"}),
    )
    .await["site"]["id"]
        .clone();
    let site_of =
        async |id: &Value| call(&db, "po.get", json!({"po_id":id})).await["site_id"].clone();
    assert_eq!(site_of(&ids[0]).await, site);
    assert_eq!(site_of(&ids[1]).await, site);
    assert_eq!(site_of(&ids[2]).await, Value::Null);
    assert_eq!(site_of(&held).await, Value::Null);
}

async fn addressed_bill(db: &TestDb, v: &str, invoice: &str, address: &str) -> Value {
    call(
        db,
        "bill.create",
        json!({"vendor_id":v,"invoice_number":invoice,"invoice_date":"2027-01-15",
        "amount_cents":10000,"service_address":address,"po_number":"LOC-19"}),
    )
    .await["bill"]["id"]
        .clone()
}

async fn offer(db: &TestDb, bill: &Value) -> Option<Value> {
    call(db, "bill.get", json!({"bill_id":bill})).await["purchase_orders"]
        .get("site_offer")
        .cloned()
}

#[tokio::test]
async fn invoice_offer_uses_payable_cents_and_only_grounded_location_references() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let v = vendor(&db.state, &person("admin"), "Service company").await;
    for (number, reference, expected) in [
        ("a", None, None),
        ("b", Some("YARD-7"), Some("YARD-7")),
        ("c", Some("ABSENT"), None),
    ] {
        let b = addressed_bill(&db, &v, number, "71 Walnut Road").await;
        common::reading::attach_reading(&db,b.as_str().unwrap(),
            json!({"invoice_number":number,"total_cents":10000,"vendor_reference":reference,"po_number":"LOC-19"}),
            json!([{"page":1,"method":"pdf_text","text":"Unit YARD-7. Purchase order LOC-19"}])).await;
        commit(
            &db.state,
            &person("reviewer"),
            "bill.dispute",
            json!({"bill_id":b,"disputed_cents":2000,"reason":"Incorrect fee"}),
        )
        .await
        .unwrap();
        assert_eq!(
            offer(&db, &b).await,
            Some(
                json!({"service_address":"71 Walnut Road","vendor_reference":expected,"expected_cents":8000})
            )
        );
    }
    let b = addressed_bill(&db, &v, "d", "Warehouse").await;
    assert!(offer(&db, &b).await.is_none());
    for (number, closed) in [("e", "paid"), ("f", "void")] {
        let b = addressed_bill(&db, &v, number, "12 Lake Avenue").await;
        assert!(offer(&db, &b).await.is_some());
        if closed == "paid" {
            confirm(
                &db.state,
                &person("admin"),
                "bill.release",
                json!({"bill_id":b}),
            )
            .await
            .unwrap();
            confirm(
                &db.state,
                &person("admin"),
                "bill.mark_paid",
                json!({"bill_id":b,"paid_on":"2027-01-17","method":"check"}),
            )
            .await
            .unwrap();
        } else {
            confirm(
                &db.state,
                &person("admin"),
                "bill.void",
                json!({"bill_id":b,"reason":"Duplicate"}),
            )
            .await
            .unwrap();
        }
        assert!(offer(&db, &b).await.is_none());
    }
    db.drop().await;
}

#[tokio::test]
async fn creating_from_an_invoice_records_its_source_and_uses_normal_matching() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    call(&db, "po.configure", json!({"enabled":true})).await;
    call(
        &db,
        "person.add",
        json!({"name":"Manager","actor":"manager","email":"manager@example.com","roles":["admin"]}),
    )
    .await;
    let v = vendor(&db.state, &person("admin"), "Invoice services").await;
    let other = vendor(&db.state, &person("admin"), "Other services").await;
    let po=call(&db,"po.create",json!({"vendor_id":v,"po_number":"P1","owner":"manager","authorized_cents":50000,"service_address":"12 Main Street"})).await;
    call(&db, "po.activate", json!({"po_id":po["id"]})).await;
    let b = addressed_bill(&db, &v, "G1", "12 Main St.").await;
    // "LOC-19" names no PO, so the address matches P1 straight away.
    let placed = call(&db, "bill.get", json!({"bill_id":b})).await;
    assert_eq!(
        placed["purchase_orders"]["allocations"][0]["po_number"], "P1",
        "{placed}"
    );
    common::reading::attach_reading(
        &db,
        b.as_str().unwrap(),
        json!({"invoice_number":"G1","total_cents":10000,"vendor_reference":"LOC-19"}),
        json!([{"page":1,"method":"pdf_text","text":"Location LOC-19"}]),
    )
    .await;
    let prefill = offer(&db, &b).await.unwrap();
    let input = json!({"vendor_id":v,"source_bill_id":b,"name":"Main shop","service_address":prefill["service_address"],"vendor_reference":prefill["vendor_reference"]});
    let mut wrong = input.clone();
    wrong["vendor_id"] = json!(other);
    assert!(matches!(
        commit(&db.state, &agent("setup"), "site.create", wrong).await,
        Err(payvy_server::commands::CommandError::Invalid(_))
    ));
    let outsider = payvy_server::Actor::administrator(db.add_org().await, "admin");
    let foreign = vendor(&db.state, &outsider, "Foreign vendor").await;
    let mut wrong = input.clone();
    wrong["vendor_id"] = json!(foreign);
    assert!(matches!(
        commit(&db.state, &outsider, "site.create", wrong).await,
        Err(payvy_server::commands::CommandError::NotFound("bill"))
    ));
    let receipt = commit(&db.state, &agent("setup"), "site.create", input)
        .await
        .unwrap();
    let site = &receipt["result"]["site"]["id"];
    assert_eq!(receipt["result"]["joined_po_count"], 1);
    // Already placed by its address, so the site has nothing left to match.
    assert!(
        receipt["result"]["matched"]
            .as_array()
            .is_none_or(|m| m.is_empty()),
        "{receipt}"
    );
    let mut tx = db
        .state
        .store
        .begin(payvy_store::DEFAULT_ORG)
        .await
        .unwrap();
    let history = payvy_store::list_events(
        &mut tx,
        Some(serde_json::from_value(site.clone()).unwrap()),
        10,
    )
    .await
    .unwrap();
    assert_eq!(
        history
            .iter()
            .find(|e| e.kind == "site.created")
            .unwrap()
            .payload["source_bill_id"],
        b
    );
    tx.commit().await.unwrap();
    assert!(offer(&db, &b).await.is_none());
    let with_site = addressed_bill(&db, &v, "G2", "25 Other Street").await;
    let read = call(&db, "bill.get", json!({"bill_id":with_site})).await;
    assert_eq!(&read["purchase_orders"]["site"]["id"], site);
    assert!(read["purchase_orders"].get("site_offer").is_none());
    let unmatched = call(
        &db,
        "bill.create",
        json!({"vendor_id":v,"invoice_number":"G3","invoice_date":"2027-01-15",
       "amount_cents":10000,"service_address":"12 Main Street","po_number":"DIFFERENT"}),
    )
    .await;
    assert!(offer(&db, &unmatched["bill"]["id"]).await.is_none());
    db.drop().await;
}

/// A site made on the wrong vendor can be deleted while nothing uses it;
/// one with a purchase order keeps its history and is only retired.
#[tokio::test]
async fn an_unused_site_can_be_deleted_and_a_used_one_cannot() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    call(&db, "po.configure", json!({"enabled":true})).await;
    let v = vendor(&db.state, &person("admin"), "Wrong vendor").await;
    let mistake = call(
        &db,
        "site.create",
        json!({"vendor_id":v,"name":"Mistake","service_address":"444 North Canon Drive"}),
    )
    .await["site"]["id"]
        .clone();
    let listed = call(&db, "site.list", json!({"vendor_id":v})).await;
    assert_eq!(listed["sites"][0]["deletable"], true);
    // Retired or live makes no difference: unused is what counts.
    call(
        &db,
        "site.retire",
        json!({"site_id":mistake,"reason":"wrong vendor"}),
    )
    .await;
    call(&db, "site.delete", json!({"site_id":mistake})).await;
    assert_eq!(
        call(&db, "site.list", json!({"vendor_id":v})).await["sites"],
        json!([])
    );
    // The address is free again.
    let used = call(
        &db,
        "site.create",
        json!({"vendor_id":v,"name":"Yard","service_address":"444 North Canon Drive"}),
    )
    .await["site"]["id"]
        .clone();
    call(
        &db,
        "po.create",
        json!({"vendor_id":v,"po_number":"P1","service_address":"444 N Canon Dr"}),
    )
    .await;
    assert_eq!(
        call(&db, "site.list", json!({"vendor_id":v})).await["sites"][0]["deletable"],
        false
    );
    let refused = commit(
        &db.state,
        &person("admin"),
        "site.delete",
        json!({"site_id":used}),
    )
    .await;
    assert!(
        refused
            .unwrap_err()
            .to_string()
            .contains("retire it instead")
    );
    db.drop().await;
}

#[tokio::test]
async fn consecutive_orders_count_invoices_in_their_allocated_period() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    call(&db, "po.configure", json!({"enabled":true})).await;
    call(
        &db,
        "person.add",
        json!({"name":"Owner","actor":"owner","email":"owner@example.com","roles":["admin"]}),
    )
    .await;
    let v = vendor(&db.state, &person("admin"), "Lantern service").await;
    set_workflow(
        &db.state,
        &agent("setup"),
        Some(&v),
        json!([{"id":"pay","type":"pay","release":"auto"}]),
    )
    .await;
    call(
        &db,
        "po.policy_set",
        json!({"vendor_id":v,"site_expectation":"enforce"}),
    )
    .await;
    let site = call(&db,"site.create",json!({
        "vendor_id":v,"name":"Workshop","service_address":"42 Birch Road",
        "expectation":{"expected_cents":1200,"cadence":"every_days","every_days":28,"anchor_date":"2026-10-28"}
    })).await["site"]["id"].clone();
    for (number, start, end) in [
        ("P1", "2026-10-27", "2026-11-23"),
        ("P2", "2026-11-24", "2026-12-21"),
    ] {
        let po = call(&db,"po.create",json!({"vendor_id":v,"po_number":number,"owner":"owner",
            "authorized_cents":12000,"service_address":"42 Birch Rd","period_start":start,"period_end":end})).await;
        assert_eq!(po["street_key"], "42 birch");
        call(&db, "po.activate", json!({"po_id":po["id"]})).await;
    }
    let invoice = async |number: &str, date: &str, order: &str| {
        call(
            &db,
            "bill.create",
            json!({"vendor_id":v,"invoice_number":number,"invoice_date":date,
            "amount_cents":1200,"po_number":order,"service_address":"42 Birch Rd."}),
        )
        .await["bill"]["id"]
            .clone()
    };
    let a = invoice("A", "2026-10-28", "P1").await;
    let b = invoice("B", "2026-11-29", "P2").await;
    let periods = async || {
        call(&db, "site.get", json!({"site_id":site})).await["site"]["periods"]
            .as_array()
            .unwrap()
            .clone()
    };
    let rows = periods().await;
    for (start, end, po_start, po_end, id) in [
        ("2026-10-28", "2026-11-24", "2026-10-27", "2026-11-23", &a),
        ("2026-11-25", "2026-12-22", "2026-11-24", "2026-12-21", &b),
    ] {
        let p = rows.iter().find(|p| p["start"] == start).unwrap();
        assert_eq!(p["end"], end);
        assert_eq!(p["bill_ids"], json!([id]));
        assert_eq!(p["extra"], false);
        let bill = call(&db, "bill.get", json!({"bill_id":id})).await;
        let allocation = &bill["purchase_orders"]["allocations"][0];
        assert_eq!(allocation["po_id"], p["po_ids"][0]);
        assert_eq!(allocation["service_address"], "42 Birch Rd");
        assert_eq!(allocation["period_start"], po_start);
        assert_eq!(allocation["period_end"], po_end);
        assert!(
            !bill["purchase_orders"]["notices"]
                .as_array()
                .unwrap()
                .iter()
                .any(|n| n["kind"] == "extra")
        );
    }
    let bill_b = async || call(&db, "bill.get", json!({"bill_id":b})).await;
    let before = bill_b().await;
    assert_eq!(before["progress"]["status"], "ready_to_pay");
    assert_eq!(before["purchase_orders"]["exceptions"], json!([]));
    // More than P2 has left, so no PO takes it whatever is printed.
    let third = call(
        &db,
        "bill.create",
        json!({"vendor_id":v,"invoice_number":"C","invoice_date":"2026-11-29",
        "amount_cents":20000,"po_number":"unknown","service_address":"42 Birch Rd."}),
    )
    .await["bill"]["id"]
        .clone();
    let unallocated = call(&db, "bill.get", json!({"bill_id":third})).await;
    assert_eq!(unallocated["purchase_orders"]["allocations"], json!([]));
    assert_eq!(periods().await, rows);
    let after = bill_b().await;
    assert_eq!(after["progress"], before["progress"]);
    assert_eq!(after["purchase_orders"]["exceptions"], json!([]));
    db.drop().await;
}

#[tokio::test]
async fn a_quantity_is_not_a_printed_site_reference() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    call(&db, "po.configure", json!({"enabled":true})).await;
    call(
        &db,
        "person.add",
        json!({"name":"Owner","actor":"owner","email":"owner@example.com","roles":["admin"]}),
    )
    .await;
    let v = vendor(&db.state, &person("admin"), "Birch Works").await;
    for (number, address, reference) in [
        ("PO-WEST", "71 Birch Rd", "3"),
        ("PO-EAST", "17 Birch Rd", "AC-4409"),
    ] {
        call(&db,"site.create",json!({"vendor_id":v,"name":number,"service_address":address,"vendor_reference":reference})).await;
        let po = call(&db,"po.create",json!({"vendor_id":v,"po_number":number,"owner":"owner","authorized_cents":12000,"service_address":address})).await;
        call(&db, "po.activate", json!({"po_id":po["id"]})).await;
    }
    let bill = call(&db,"bill.create",json!({"vendor_id":v,"invoice_number":"Q-1","invoice_date":"2026-11-01","amount_cents":1200})).await;
    for (text, expected) in [
        ("Quantity: 3", false),
        ("Quantity: 3\nReport AC-44099", false),
        ("Quantity: 3\nService AC-4409 today", true),
        ("Ref:AC-4409", true),
    ] {
        let p = call(
            &db,
            "po.match_preview",
            json!({"bill_id":bill["bill"]["id"],"invoice_text":text}),
        )
        .await;
        for c in p["candidates"].as_array().unwrap() {
            let east = c["po_number"] == "PO-EAST";
            assert_eq!(c["same_reference"], expected && east);
            assert_eq!(c["printed"]["vendor_reference"], expected && east);
            assert_eq!(c["reference_conflict"], expected && !east);
        }
    }
    db.drop().await;
}
