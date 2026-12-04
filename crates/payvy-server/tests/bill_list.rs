mod common;

use common::*;
use payvy_server::{Actor, commands::CommandError};
use payvy_store::DEFAULT_ORG;
use serde_json::{Value, json};
use std::collections::HashSet;
use uuid::Uuid;

async fn list(db: &TestDb, input: Value) -> Value {
    commit(&db.state, &person("reviewer"), "bill.list", input)
        .await
        .unwrap()["result"]
        .clone()
}

#[tokio::test]
async fn filters_totals_roles_and_legacy_inputs() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let who = person("reviewer");
    let a = vendor(&db.state, &who, "Oak Electric").await;
    let b = vendor(&db.state, &who, "Pine").await;
    let active=commit(&db.state,&who,"bill.create",json!({"vendor_id":a,"invoice_number":"INV-123","invoice_date":"2027-01-14","due_date":"2027-02-02","amount_cents":10000})).await.unwrap()["result"]["bill"].clone();
    let paid = bill(&db.state, &who, &b, "PAID-90", 3000).await;
    confirm(&db.state, &who, "bill.release", json!({"bill_id":paid}))
        .await
        .unwrap();
    confirm(
        &db.state,
        &who,
        "bill.mark_paid",
        json!({"bill_id":paid,"paid_on":"2027-01-17","method":"check"}),
    )
    .await
    .unwrap();
    commit(
        &db.state,
        &person("preparer"),
        "bill.dispute",
        json!({"bill_id":active["id"],"disputed_cents":2000,"reason":"Goods returned"}),
    )
    .await
    .unwrap();
    let released = bill(&db.state, &who, &a, "ON-ROUTE", 500).await;
    confirm(&db.state, &who, "bill.release", json!({"bill_id":released}))
        .await
        .unwrap();

    let other = db.add_org().await;
    let other_actor = Actor::administrator(other, "reviewer");
    let other_vendor = vendor(&db.state, &other_actor, "Oak Electric").await;
    bill(&db.state, &other_actor, &other_vendor, "INV-123", 10000).await;
    for (field, date, id) in [
        ("invoice", "2027-01-14", active["id"].as_str().unwrap()),
        ("due", "2027-02-02", active["id"].as_str().unwrap()),
        ("paid", "2027-01-17", &paid),
    ] {
        let result = list(
            &db,
            json!({"date_field":field,"date_from":date,"date_to":date}),
        )
        .await;
        assert_eq!(result["total"]["count"], 1);
        assert_eq!(result["bills"][0]["bill"]["id"], id);
    }
    let received = &active["received_at"].as_str().unwrap()[..10];
    assert_eq!(
        list(
            &db,
            json!({"date_field":"received","date_from":received,"date_to":received})
        )
        .await["total"]["count"],
        3
    );
    for input in [
        json!({"q":"v-12"}),
        json!({"q":"00123"}),
        json!({"invoice_number":"inv000123"}),
        json!({"min_cents":8000,"max_cents":8000}),
        json!({"vendor_ids":[a,b],"states":["open"],"statuses":["awaiting_release"],"q":"oAk","max_cents":8000,"min_cents":7500}),
        json!({"state":"open","status":"awaiting_release","vendor_id":a,"limit":1}),
    ] {
        let result = list(&db, input).await;
        assert_eq!(result["total"], json!({"count":1,"total_cents":8000}));
        assert_eq!(result["bills"][0]["bill"]["id"], active["id"]);
    }
    assert_eq!(list(&db, json!({"mine":true})).await["total"]["count"], 1);
    assert_eq!(
        list(&db, json!({"vendor_ids":[a,b]})).await["total"]["count"],
        3
    );
    for filters in [
        json!({}),
        json!({"q":"oak","min_cents":500,"vendor_ids":[a]}),
    ] {
        let mut input = filters.clone();
        input["counts"] = json!(true);
        let response = list(&db, input).await;
        for (tab, scope) in [
            ("all", json!({})),
            ("open", json!({"states":["open"]})),
            ("paid", json!({"states":["paid"]})),
            (
                "ready_to_pay",
                json!({"statuses":["awaiting_release","ready_to_pay"]}),
            ),
            ("released", json!({"statuses":["released"]})),
            (
                "awaiting_approval",
                json!({"statuses":["awaiting_approval"]}),
            ),
        ] {
            let mut input = filters.clone();
            input
                .as_object_mut()
                .unwrap()
                .extend(scope.as_object().unwrap().clone());
            assert_eq!(
                response["tabs"][tab],
                list(&db, input).await["total"],
                "{tab}"
            );
        }
        assert_eq!(response["tabs"]["released"]["count"], 1);
        assert_eq!(response["tabs"]["ready_to_pay"]["count"], 1);
    }
    let r = list(&db, json!({"statuses":["released"]})).await;
    assert_eq!(r["bills"][0]["payment_status"], Value::Null);
    commit(&db.state,&who,"person.add",json!({"name":"Owner","actor":"owner","email":"owner@example.com","roles":["vendor_owner"]})).await.unwrap();
    assert!(matches!(
        commit(
            &db.state,
            &Actor::person(DEFAULT_ORG, "owner"),
            "bill.list",
            json!({"q":"Oak","counts":true,"states":["open"],"vendor_ids":[a],"sort":"vendor_asc"})
        )
        .await,
        Err(CommandError::Forbidden(_))
    ));
    db.drop().await;
}

async fn seed(db: &TestDb, v: &str, n: i32) {
    let mut tx = db.state.store.begin(DEFAULT_ORG).await.unwrap();
    sqlx::query("INSERT INTO bills (id,org_id,vendor_id,invoice_number,invoice_key,invoice_date,due_date,paid_on,released_at,amount_cents,received_at,created_by)
        SELECT gen_random_uuid(), $1,$2,'List '||i,'LIST'||i,date '2026-11-01',
          CASE WHEN i%5<>0 THEN date '2026-11-01'+(i%9) END,
          NULL,NULL,100+i%19,timestamptz '2026-11-01 16:21:32.123456Z'+(i%8)*interval '1 day','test'
        FROM generate_series(1,$3::int) i").bind(DEFAULT_ORG).bind(Uuid::parse_str(v).unwrap()).bind(n).execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
}

#[tokio::test]
async fn keysets_page_ties_nulls_and_concurrent_arrivals_in_every_order() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let v = vendor(&db.state, &person("reviewer"), "Lists").await;
    seed(&db, &v, 250).await;
    // Exercise real paid/released sort keys as well as NULL groups.
    let mut tx = db.state.store.begin(DEFAULT_ORG).await.unwrap();
    sqlx::query("UPDATE bills SET released_at=received_at, paid_on=invoice_date, state='paid' WHERE amount_cents%3=0").execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    for sort in [
        "received_desc",
        "paid_desc",
        "released_desc",
        "due_asc",
        "amount_desc",
        "vendor_asc",
    ] {
        let reference = list(&db, json!({"q":"List ","sort":sort,"limit":500})).await;
        let expected: Vec<_> = reference["bills"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["bill"]["id"].clone())
            .collect();
        let mut ids = Vec::new();
        let mut input = json!({"q":"List ","sort":sort,"limit":100});
        loop {
            let response = list(&db, input.clone()).await;
            assert_eq!(response["total"]["count"], expected.len());
            ids.extend(
                response["bills"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|r| r["bill"]["id"].clone()),
            );
            if input.get("cursor").is_none() {
                bill(
                    &db.state,
                    &person("reviewer"),
                    &v,
                    &format!("List new {sort}"),
                    110,
                )
                .await;
            }
            if response["next_cursor"].is_null() {
                break;
            }
            input["cursor"] = response["next_cursor"].clone();
        }
        assert_eq!(ids, expected, "{sort}");
        assert_eq!(ids.iter().collect::<HashSet<_>>().len(), ids.len());
    }
    let first = list(&db, json!({"statuses":["awaiting_release"],"limit":100})).await;
    let second = list(
        &db,
        json!({"statuses":["awaiting_release"],"limit":100,"cursor":first["next_cursor"]}),
    )
    .await;
    assert_eq!(first["bills"].as_array().unwrap().len(), 100);
    assert!(!second["bills"].as_array().unwrap().is_empty());
    assert_eq!(second["next_cursor"], Value::Null);
    assert_eq!(
        first["total"]["count"].as_u64().unwrap() as usize,
        100 + second["bills"].as_array().unwrap().len()
    );
    db.drop().await;
}

#[tokio::test]
async fn status_ceiling_leaves_state_totals_exact() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let v = vendor(&db.state, &person("reviewer"), "Volume").await;
    seed(&db, &v, 5001).await;
    let r = list(
        &db,
        json!({"counts":true,"statuses":["awaiting_release"],"limit":1}),
    )
    .await;
    assert_eq!(r["truncated"], true);
    assert_eq!(r["total"]["count"], 5000);
    assert_eq!(r["tabs"]["open"]["count"], 5001);
    assert_eq!(r["tabs"]["all"]["count"], 5001);
    db.drop().await;
}

#[tokio::test]
async fn inbox_includes_older_approvals_beyond_both_list_limits() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let s = &db.state;
    let admin = person("robert");
    commit(s, &admin, "person.add", json!({"name":"Reviewer","actor":"reviewer","email":"reviewer@example.com","roles":["approver"]})).await.unwrap();
    let v = vendor(s, &admin, "Approval volume").await;
    set_workflow(
        s,
        &admin,
        Some(&v),
        json!([
            {"id":"approve","type":"approve","approvers":["reviewer"]},
            {"id":"pay","type":"pay","release":"manual"}
        ]),
    )
    .await;
    let first = bill(s, &admin, &v, "OLD-APPROVAL", 2000).await;
    // Five hundred more approvals, all older than 5,000 open bills
    // waiting for a releaser. The Approver role cannot release them.
    seed(&db, &v, 5500).await;
    let mut tx = s.store.begin(DEFAULT_ORG).await.unwrap();
    sqlx::query("UPDATE bills SET received_at='2026-10-01', workflow_id=(SELECT workflow_id FROM bills WHERE id=$1)
                 WHERE id=$1 OR invoice_number IN (SELECT 'List '||i FROM generate_series(1,500) i)")
        .bind(Uuid::parse_str(&first).unwrap()).execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    let result = commit(
        s,
        &Actor::person(DEFAULT_ORG, "reviewer"),
        "inbox.get",
        json!({}),
    )
    .await
    .unwrap();
    let rows = result["result"]["bills"].as_array().unwrap();
    assert_eq!(rows.len(), 501, "all actionable approvals must be visible");
    assert_eq!(result["result"]["count"], 501);
    assert!(rows.iter().any(|r| r["bill"]["id"] == first));
    assert!(rows.iter().all(|r| r["action"] == "approve"));
    assert_eq!(
        rows.iter()
            .map(|r| r["bill"]["id"].as_str().unwrap())
            .collect::<HashSet<_>>()
            .len(),
        501
    );
    db.drop().await;
}
