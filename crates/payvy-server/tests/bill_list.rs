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
    // All three arrived at 08:00 UTC on the 20th, still the 19th in Honolulu.
    commit(
        &db.state,
        &who,
        "org.set_time_zone",
        json!({"time_zone":"Pacific/Honolulu"}),
    )
    .await
    .unwrap();
    let received = "2027-01-19";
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
            ("open", json!({"tab":"open"})),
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
async fn primary_tabs_partition_even_past_the_workflow_ceiling() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let v = vendor(&db.state, &person("reviewer"), "Overflow").await;
    seed(&db, &v, 5003).await;
    let mut tx = db.state.store.begin(DEFAULT_ORG).await.unwrap();
    sqlx::raw_sql(r#"INSERT INTO workflows (id,org_id,vendor_id,definition,status,proposed_by)
        SELECT gen_random_uuid(),org_id,vendor_id,
        '{"steps":[{"id":"review","type":"approve"},{"id":"pay","type":"pay","release":"manual"}]}','active','fixture'
        FROM bills LIMIT 1;
        UPDATE bills SET released_at=received_at;
        UPDATE bills SET workflow_id=(SELECT id FROM workflows),received_at=timestamptz '2020-01-01'
        WHERE invoice_number IN ('List 1','List 2');
        INSERT INTO approvals(id,org_id,bill_id,step_id,actor)
        SELECT gen_random_uuid(),org_id,id,'review','approver' FROM bills WHERE invoice_number='List 2'"#)
        .execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    let open = list(&db, json!({"tab":"open","counts":true})).await;
    assert_eq!(open["truncated"], true);
    assert_eq!(open["bills"][0]["bill"]["invoice_number"], "List 1");
    assert_eq!(open["total"], json!({"count":1,"total_cents":101}));
    let paying = list(&db, json!({"tab":"in_payment","limit":1})).await;
    assert_eq!(paying["total"]["count"], 5002);
    assert_eq!(open["tabs"]["released"], paying["total"]);
    for field in ["count", "total_cents"] {
        assert_eq!(
            open["tabs"]["all"][field].as_i64().unwrap(),
            open["total"][field].as_i64().unwrap() + paying["total"][field].as_i64().unwrap()
        );
    }
    db.drop().await;
}

async fn volume_fixture(db: &TestDb, count: i32) -> String {
    let v = vendor(&db.state, &person("reviewer"), "Volume").await;
    seed(db, &v, count).await;
    let mut tx = db.state.store.begin(DEFAULT_ORG).await.unwrap();
    sqlx::raw_sql(include_str!("fixtures/bill_list_volume.sql"))
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    v
}

#[tokio::test]
async fn released_rows_partition_payables_under_filters() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let v = volume_fixture(&db, 75).await;
    let other = vendor(&db.state, &person("reviewer"), "Other").await;
    bill(&db.state, &person("reviewer"), &other, "Other", 400).await;
    let mut tx = db.state.store.begin(DEFAULT_ORG).await.unwrap();
    sqlx::raw_sql(r#"UPDATE payments SET status='awaiting_bank_approval' WHERE bill_id=(SELECT id FROM bills WHERE invoice_number='List 1');
        INSERT INTO events(org_id,actor,entity_id,kind,payload)
        SELECT org_id,'reviewer',id,'bill.released','{"card":true}' FROM bills WHERE invoice_number='List 57';
        INSERT INTO po_outside_payments(id,org_id,po_id,vendor_id,amount_cents,method,paid_on,note,invoice_number,declared_by,declared_at,status)
        SELECT gen_random_uuid(),b.org_id,a.po_id,b.vendor_id,b.amount_cents,'check',b.invoice_date,'Posted check',b.invoice_number,'reviewer',now(),'declared'
        FROM bills b JOIN po_allocations a ON a.bill_id=b.id WHERE b.invoice_number='List 15';
        UPDATE bills SET state='paid',paid_on=invoice_date WHERE invoice_number='List 9';
        UPDATE bills SET state='void' WHERE invoice_number='List 3';
        UPDATE bills SET state='rejected' WHERE invoice_number='List 5';
        UPDATE bills SET released_at=received_at WHERE invoice_number='List 2';"#)
        .execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    let all = list(&db, json!({"state":"open"})).await;
    let open = list(&db, json!({"tab":"open","counts":true})).await;
    let paying = list(&db, json!({"tab":"in_payment"})).await;
    fn row<'a>(r: &'a Value, n: &str) -> Option<&'a Value> {
        r["bills"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["bill"]["invoice_number"] == n)
    }
    for name in ["List 1", "List 43", "List 29", "List 57", "List 15"] {
        assert!(row(&all, name).is_some());
        assert!(row(&open, name).is_none());
        assert_eq!(
            row(&paying, name).unwrap()["progress"]["status"],
            "released"
        );
    }
    assert_eq!(
        row(&paying, "List 1").unwrap()["payment_status"],
        "awaiting_bank_approval"
    );
    assert_eq!(
        row(&paying, "List 43").unwrap()["payment_status"],
        "pending"
    );
    assert!(row(&paying, "List 29").unwrap()["payment_status"].is_null());
    assert_eq!(row(&paying, "List 57").unwrap()["released_to_card"], true);
    assert_eq!(
        row(&paying, "List 15").unwrap()["outside_payment"]["state"],
        "awaiting_confirmation"
    );
    // A release timestamp alone does not override an earlier workflow step.
    assert_eq!(
        row(&open, "List 2").unwrap()["progress"]["status"],
        "awaiting_approval"
    );
    assert_eq!(paying["total"], open["tabs"]["released"]);
    assert_eq!(open["total"], open["tabs"]["open"]);
    for filter in [
        json!({}),
        json!({"vendor_ids":[v]}),
        json!({"date_field":"invoice","date_to":"2026-11-01"}),
        json!({"min_cents":101,"max_cents":115}),
        json!({"vendor_ids":[v],"min_cents":101,"date_to":"2026-11-01"}),
    ] {
        let mut input = filter.clone();
        input["counts"] = json!(true);
        let totals = list(&db, input).await;
        let mut closed = filter;
        closed["states"] = json!(["rejected", "void"]);
        let closed = list(&db, closed).await;
        for field in ["count", "total_cents"] {
            let sum = |tab: &str| totals["tabs"][tab][field].as_i64().unwrap();
            assert_eq!(
                sum("open")
                    + sum("released")
                    + sum("paid")
                    + closed["total"][field].as_i64().unwrap(),
                sum("all")
            );
        }
    }
    db.drop().await;
}

#[tokio::test]
async fn open_keyset_skips_a_bill_released_between_pages() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let v = vendor(&db.state, &person("reviewer"), "Keyset").await;
    seed(&db, &v, 27).await;
    let input = json!({"tab":"open","sort":"amount_desc"});
    let rows = list(&db, input.clone()).await;
    let mut expected: Vec<_> = rows["bills"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["bill"]["id"].clone())
        .collect();
    let mut page = input;
    page["limit"] = json!(7);
    let mut seen = Vec::new();
    loop {
        let rows = list(&db, page.clone()).await;
        seen.extend(
            rows["bills"]
                .as_array()
                .unwrap()
                .iter()
                .map(|r| r["bill"]["id"].clone()),
        );
        if page.get("cursor").is_none() {
            let release = expected.remove(12);
            confirm(
                &db.state,
                &person("reviewer"),
                "bill.release",
                json!({"bill_id":release}),
            )
            .await
            .unwrap();
        }
        if rows["next_cursor"].is_null() {
            break;
        }
        page["cursor"] = rows["next_cursor"].clone();
    }
    assert_eq!(seen, expected);
    db.drop().await;
}

#[derive(Default, Clone)]
struct SqlTrace {
    statement: String,
    rows: u64,
}
impl tracing::field::Visit for SqlTrace {
    fn record_str(&mut self, f: &tracing::field::Field, v: &str) {
        if f.name() == "db.statement" {
            self.statement = v.to_owned();
        }
    }
    fn record_u64(&mut self, f: &tracing::field::Field, v: u64) {
        if f.name() == "rows_returned" {
            self.rows = v;
        }
    }
    fn record_debug(&mut self, _: &tracing::field::Field, _: &dyn std::fmt::Debug) {}
}

/// Count SQLx's completed statement events only while polling this command.
async fn measured_list(db: &TestDb, input: Value) -> (Value, Vec<SqlTrace>) {
    use tracing_subscriber::{Layer, layer::Context, prelude::*};
    // Each Tokio test here has a current-thread runtime. A process-wide subscriber
    // keeps SQLx callsites enabled even while another test initializes its pool.
    thread_local! { static ACTIVE: std::cell::RefCell<Option<Vec<SqlTrace>>> = const { std::cell::RefCell::new(None) }; }
    static INIT: std::sync::Once = std::sync::Once::new();
    struct Statements;
    impl<S: tracing::Subscriber> Layer<S> for Statements {
        fn on_event(&self, event: &tracing::Event<'_>, _: Context<'_, S>) {
            if event.metadata().target() == "sqlx::query" {
                ACTIVE.with_borrow_mut(|active| {
                    if let Some(logs) = active {
                        let mut trace = SqlTrace::default();
                        event.record(&mut trace);
                        logs.push(trace);
                    }
                });
            }
        }
    }
    INIT.call_once(|| {
        tracing::subscriber::set_global_default(tracing_subscriber::registry().with(Statements))
            .unwrap()
    });
    ACTIVE.set(Some(Vec::new()));
    let start = std::time::Instant::now();
    let result = list(db, input).await;
    let logs = ACTIVE.take().unwrap();
    eprintln!(
        "bill.list total={} rows={} statements={} elapsed={:?}",
        result["total"]["count"],
        result["bills"].as_array().unwrap().len(),
        logs.len(),
        start.elapsed()
    );
    (result, logs)
}

#[tokio::test]
async fn measured_volume() {
    let mut baseline = None;
    for count in [10, 500, 3000] {
        let Some(db) = TestDb::new().await else {
            return;
        };
        volume_fixture(&db, count).await;
        let input = json!({"states":["open"],"counts":true,"sort":"due_asc","limit":10});
        let (_, sql) = measured_list(&db, input.clone()).await;
        assert_eq!(*baseline.get_or_insert(sql.len()), sql.len());
        assert!(sql.len() < 65, "unexpected round trips: {}", sql.len());
        let arrivals: Vec<_> = sql
            .iter()
            .filter(|q| q.statement.contains("AS received_count"))
            .map(|q| q.rows)
            .collect();
        assert_eq!(arrivals, [10], "only hydrate the ten returned rows");
        if count == 3000 {
            let mut whole_page = input;
            whole_page["limit"] = json!(100);
            let (_, sql) = measured_list(&db, whole_page).await;
            assert_eq!(Some(sql.len()), baseline);
            for state in [json!(["paid"]), Value::Null] {
                let (rows, sql) =
                    measured_list(&db, json!({"states":state,"counts":false,"limit":2})).await;
                assert!(rows.get("tabs").is_none());
                let pages: Vec<_> = sql
                    .iter()
                    .filter(|q| q.statement.contains("AS cursor_value"))
                    .collect();
                assert_eq!(
                    pages.len(),
                    1,
                    "a state page must not scan workflow candidates"
                );
                assert!(pages[0].rows <= 3);
            }
        }
        db.drop().await;
    }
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
