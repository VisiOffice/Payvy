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
    let before = call(&db, "site.get", json!({"site_id":s})).await;
    assert!(
        !before["site"]["periods"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["missing"] == true)
    );
    db.advance(12);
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
       "invoice_date":"2027-01-02","amount_cents":9700,"po_number":"WH-85902",
       "service_address":"75 Walnut Road"}),
    )
    .await["bill"]["id"]
        .clone();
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
