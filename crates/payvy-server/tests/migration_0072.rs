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
    migrator.run_to(71, &pool).await.unwrap();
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
        for mixed in [false, true] {
            let doc = Uuid::new_v4();
            sqlx::query("INSERT INTO documents (id, org_id, sha256, content_type, size_bytes, filename, storage_key, source, received_at, created_by)
                VALUES ($1, $2, $3, 'application/pdf', 100, 'memo.pdf', $3, 'upload', now(), 'seed')")
                .bind(doc).bind(org).bind(doc.to_string()).execute(&mut *tx).await.unwrap();
            // An older read says the opposite. A failed attempt after the latest read changes nothing.
            for (day, has_invoice) in [(1, !mixed), (2, mixed)] {
                let invoices = has_invoice.then(|| serde_json::json!([{"pages":[1]}]));
                let answer = serde_json::json!({"kind":kind,"invoices":invoices});
                sqlx::query("INSERT INTO extractions (id, org_id, document_id, status, provider, model, answer, draft, checks, invoices, created_at, created_by)
                    VALUES ($1,$2,$3,'read','seed','seed',$4,'{}','[]',$5,DATE '2026-01-01' + $6::int,'seed')")
                    .bind(Uuid::new_v4()).bind(org).bind(doc).bind(answer).bind(invoices).bind(day)
                    .execute(&mut *tx).await.unwrap();
            }
            sqlx::query("INSERT INTO extractions (id, org_id, document_id, status, provider, model, error, created_at, created_by)
                VALUES ($1,$2,$3,'failed','seed','seed','read failed','2026-01-05','seed')")
                .bind(Uuid::new_v4()).bind(org).bind(doc).execute(&mut *tx).await.unwrap();

            let earliest_live = Uuid::new_v4();
            for (day, id, voided) in [
                (3, Uuid::new_v4(), false),
                (1, Uuid::new_v4(), true),
                (2, earliest_live, false),
            ] {
                sqlx::query("INSERT INTO vendor_credits (id, org_id, vendor_id, document_id, credit_number, credit_key, credit_date, amount_cents,
                    created_at, created_by, voided_at, voided_by, void_reason)
                    VALUES ($1,$2,$3,$4,$5,$5,'2026-01-01',100,DATE '2026-01-01' + $6::int,'seed',
                        CASE WHEN $7 THEN now() END, CASE WHEN $7 THEN 'seed' END, CASE WHEN $7 THEN 'Replaced' END)")
                    .bind(id).bind(org).bind(vendor).bind(doc).bind(id.to_string()).bind(day).bind(voided)
                    .execute(&mut *tx).await.unwrap();
            }
            expected.push((org, doc, (!mixed).then_some(earliest_live)));
        }
        tx.commit().await.unwrap();
    }

    migrator.run_to(72, &pool).await.unwrap();
    for (org, doc, credit) in expected {
        let mut tx = pool.begin().await.unwrap();
        sqlx::query("SELECT set_config('payvy.org_id', $1, true)")
            .bind(org.to_string())
            .execute(&mut *tx)
            .await
            .unwrap();
        let row: (String, Option<Uuid>) =
            sqlx::query_as("SELECT status, credit_id FROM documents WHERE id = $1")
                .bind(doc)
                .fetch_one(&mut *tx)
                .await
                .unwrap();
        assert_eq!(
            row,
            (
                if credit.is_some() { "filed" } else { "inbox" }.into(),
                credit
            )
        );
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
