//! Upgrade a populated database as the application role, with tenant RLS enforced.
use sqlx::{Connection, Executor, PgConnection, Postgres, migrate::MigrateDatabase};
use uuid::Uuid;

#[tokio::test]
async fn files_the_earliest_live_credit_for_each_company() {
    let (Ok(admin_url), Ok(app_url)) = (
        std::env::var("PAYVY_TEST_ADMIN_URL"),
        std::env::var("PAYVY_TEST_APP_URL"),
    ) else {
        eprintln!("skipping: PAYVY_TEST_ADMIN_URL / PAYVY_TEST_APP_URL not set");
        return;
    };
    let name = format!("payvy_test_{}", Uuid::new_v4().simple());
    let admin_db = format!("{}/{name}", admin_url.rsplit_once('/').unwrap().0);
    Postgres::create_database(&admin_db).await.unwrap();
    let mut admin = PgConnection::connect(&admin_db).await.unwrap();
    admin
        .execute("GRANT CREATE ON SCHEMA public TO payvy")
        .await
        .unwrap();
    admin.close().await.unwrap();

    let pool = sqlx::PgPool::connect(&format!("{app_url}/{name}"))
        .await
        .unwrap();
    let migrator = sqlx::migrate!("../payvy-store/migrations");
    migrator.run_to(72, &pool).await.unwrap();
    let companies = [payvy_store::DEFAULT_ORG, Uuid::new_v4()];
    sqlx::query("INSERT INTO organizations (id, name) VALUES ($1, 'Paper Wren')")
        .bind(companies[1])
        .execute(&pool)
        .await
        .unwrap();
    let mut expected = Vec::new();
    for (org, kind) in companies.into_iter().zip(["statement", "credit_memo"]) {
        let mut tx = pool.begin().await.unwrap();
        sqlx::query("SELECT set_config('payvy.org_id', $1, true)")
            .bind(org.to_string())
            .execute(&mut *tx)
            .await
            .unwrap();
        let vendor = Uuid::new_v4();
        sqlx::query("INSERT INTO vendors (id, org_id, name) VALUES ($1, $2, 'Thimble Mill')")
            .bind(vendor)
            .bind(org)
            .execute(&mut *tx)
            .await
            .unwrap();
        let bill = Uuid::new_v4();
        sqlx::query("INSERT INTO bills (id,org_id,vendor_id,invoice_number,invoice_key,invoice_date,amount_cents,created_by)
            VALUES ($1,$2,$3,'B-1','B1','2026-01-01',100,'seed')")
            .bind(bill).bind(org).bind(vendor).execute(&mut *tx).await.unwrap();
        let mut merge_target = None;
        for (i, case) in [
            "complete",
            "mixed",
            "failed",
            "stale",
            "hidden",
            "visible invoice",
            "partial",
            "voided match",
            "trashed",
            "merged",
            "split",
            "bill-filed",
            "unicode match",
            "unicode mismatch",
            "legacy",
        ]
        .into_iter()
        .enumerate()
        {
            let doc = Uuid::new_v4();
            sqlx::query("INSERT INTO documents (id, org_id, sha256, content_type, size_bytes, filename, storage_key, source, received_at, created_by, page_count)
                VALUES ($1, $2, $3, 'application/pdf', 100, 'memo.pdf', $3, 'upload', now(), 'seed', 2)")
                .bind(doc).bind(org).bind(doc.to_string()).execute(&mut *tx).await.unwrap();
            let mut status = "inbox";
            match case {
                "stale" | "hidden" => {
                    sqlx::query(r#"INSERT INTO document_arrangements (id, org_id, document_id, version, pages, created_at, created_by)
                        VALUES ($1,$2,$3,1,'[{"page":1,"hidden":true},{"page":2}]',now(),'seed')"#)
                        .bind(Uuid::new_v4()).bind(org).bind(doc).execute(&mut *tx).await.unwrap();
                    merge_target = Some(doc);
                }
                "merged" => {
                    status = "merged";
                    sqlx::query("UPDATE documents SET status='merged', merged_into=$2, merge_version=1 WHERE id=$1")
                        .bind(doc).bind(merge_target.unwrap()).execute(&mut *tx).await.unwrap();
                }
                "trashed" | "split" => {
                    status = case;
                    sqlx::query("UPDATE documents SET status=$2 WHERE id=$1")
                        .bind(doc)
                        .bind(status)
                        .execute(&mut *tx)
                        .await
                        .unwrap();
                }
                "bill-filed" => {
                    status = "filed";
                    sqlx::query("UPDATE documents SET status='filed', bill_id=$2 WHERE id=$1")
                        .bind(doc)
                        .bind(bill)
                        .execute(&mut *tx)
                        .await
                        .unwrap();
                }
                _ => {}
            }

            // Only the latest attempt counts. The earlier successful reading says the opposite.
            for (day, has_invoice) in [(1, case != "mixed"), (2, case == "mixed")] {
                let invoices = has_invoice.then(|| serde_json::json!([{"pages":[1]}]));
                let answer = serde_json::json!({"kind":kind,"invoices":invoices});
                let prefix = if case.starts_with("unicode") {
                    "cmß²"
                } else {
                    "cm"
                };
                let draft = if case == "legacy" {
                    serde_json::json!({})
                } else {
                    serde_json::json!({"credit_drafts":[
                        {"credit_number":format!("{prefix}-{i:03}-001")}, {"credit_number":format!("{prefix}-{i:03}-002")}]})
                };
                let page_kind = if matches!(case, "stale" | "hidden" | "visible invoice") {
                    "invoice"
                } else {
                    "credit_memo"
                };
                let kinds = serde_json::json!([{"page":1,"kind":page_kind},{"page":2,"kind":"credit_memo"}]);
                sqlx::query("INSERT INTO extractions (id, org_id, document_id, status, provider, model, answer, draft, checks, invoices, created_at, created_by, arrangement_version, page_kinds)
                    VALUES ($1,$2,$3,'read','seed','seed',$4,$5,'[]',$6,DATE '2026-01-01' + $7::int,'seed',$8,$9)")
                    .bind(Uuid::new_v4()).bind(org).bind(doc).bind(answer).bind(draft).bind(invoices).bind(day)
                    .bind(i32::from(case == "hidden")).bind(kinds).execute(&mut *tx).await.unwrap();
            }
            if case == "failed" {
                sqlx::query("INSERT INTO extractions (id, org_id, document_id, status, provider, model, error, created_at, created_by)
                    VALUES ($1,$2,$3,'failed','seed','seed','read failed','2026-01-05','seed')")
                    .bind(Uuid::new_v4()).bind(org).bind(doc).execute(&mut *tx).await.unwrap();
            }

            let earliest_live = Uuid::new_v4();
            for (day, id, suffix, voided) in [
                (3, Uuid::new_v4(), 2, case == "voided match"),
                (1, Uuid::new_v4(), 3, true),
                (2, earliest_live, 1, false),
            ] {
                if case == "partial" && suffix == 2 {
                    continue;
                }
                // The one-time step matches a memo only by its number exactly as printed.
                let number = if case.starts_with("unicode") {
                    format!("CMSS² {i} {suffix}")
                } else {
                    format!("cm-{i:03}-{suffix:03}")
                };
                sqlx::query("INSERT INTO vendor_credits (id, org_id, vendor_id, document_id, credit_number, credit_key, credit_date, amount_cents,
                    created_at, created_by, voided_at, voided_by, void_reason)
                    VALUES ($1,$2,$3,$4,$5,$6,'2026-01-01',100,DATE '2026-01-01' + $7::int,'seed',
                        CASE WHEN $8 THEN now() END, CASE WHEN $8 THEN 'seed' END, CASE WHEN $8 THEN 'Replaced' END)")
                    .bind(id).bind(org).bind(vendor).bind(doc).bind(&number).bind(payvy_domain::bills::invoice_key(&number))
                    .bind(day).bind(voided).execute(&mut *tx).await.unwrap();
            }
            let credit = matches!(case, "complete" | "hidden" | "legacy").then_some(earliest_live);
            if credit.is_some() {
                status = "filed";
            }
            expected.push((
                org,
                doc,
                case,
                status,
                credit,
                (case == "bill-filed").then_some(bill),
            ));
        }
        tx.commit().await.unwrap();
    }

    migrator.run_to(73, &pool).await.unwrap();
    for (org, doc, case, status, credit, bill) in expected {
        let mut tx = pool.begin().await.unwrap();
        sqlx::query("SELECT set_config('payvy.org_id', $1, true)")
            .bind(org.to_string())
            .execute(&mut *tx)
            .await
            .unwrap();
        let row: (String, Option<Uuid>, Option<Uuid>) =
            sqlx::query_as("SELECT status, credit_id, bill_id FROM documents WHERE id = $1")
                .bind(doc)
                .fetch_one(&mut *tx)
                .await
                .unwrap();
        assert_eq!(row, (status.into(), credit, bill), "{case}");
        let events: i64 = sqlx::query_scalar("SELECT count(*) FROM events")
            .fetch_one(&mut *tx)
            .await
            .unwrap();
        assert_eq!(events, 0);
        tx.commit().await.unwrap();
    }
    pool.close().await;
    Postgres::drop_database(&admin_db).await.unwrap();
}
