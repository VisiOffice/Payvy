//! Migration 0089 backfills existing paired `card_charges` into
//! `card_charge_bills` (sole source of truth), drops the single-bill
//! columns on `card_charges`, enforces forced RLS on `card_charge_bills`,
//! and adds `documents.receipt_charge_id` with one-receipt-per-charge and
//! filing-target invariants — running as the app role with no org selected.

use sqlx::{Connection, Executor, PgConnection, Row};
use uuid::Uuid;

#[tokio::test]
async fn card_charge_bills_backfills_and_forces_rls_without_an_org_selected() {
    let (Ok(admin_url), Ok(app_url)) = (
        std::env::var("PAYVY_TEST_ADMIN_URL"),
        std::env::var("PAYVY_TEST_APP_URL"),
    ) else {
        eprintln!("skipping: PAYVY_TEST_ADMIN_URL / PAYVY_TEST_APP_URL not set");
        return;
    };
    let name = format!("payvy_test_{}", Uuid::new_v4().simple());
    let mut admin = PgConnection::connect(&admin_url).await.unwrap();
    admin
        .execute(sqlx::AssertSqlSafe(format!(
            "CREATE DATABASE {name} OWNER payvy"
        )))
        .await
        .unwrap();
    let url = format!("{app_url}/{name}");
    let pool = sqlx::PgPool::connect(&url).await.unwrap();
    let migrator = sqlx::migrate!("../payvy-store/migrations");
    migrator.run_to(88, &pool).await.unwrap();

    let org = payvy_store::DEFAULT_ORG;
    let connection = Uuid::new_v4();
    let vendor = Uuid::new_v4();
    let card = Uuid::new_v4();
    let bill_paired = Uuid::new_v4();
    let bill_unpaired = Uuid::new_v4();
    let charge_paired = Uuid::new_v4();
    let charge_unpaired = Uuid::new_v4();

    let mut conn = pool.acquire().await.unwrap();
    conn.execute(
        "SELECT set_config('payvy.org_id', '00000000-0000-0000-0000-000000000001', false)",
    )
    .await
    .unwrap();
    for sql in [
        format!("INSERT INTO vendors (id, org_id, name) VALUES ('{vendor}', '{org}', 'North Haulers')"),
        format!(
            "INSERT INTO bank_connections (id, org_id, provider, environment, mode, account_id, account_name, token_sealed, created_at, created_by)
             VALUES ('{connection}', '{org}', 'mercury', 'sandbox', 'direct', 'acct', 'Main', '\\x00', '2026-01-01T00:00:00Z', 'seed')"
        ),
        format!(
            "INSERT INTO vendor_cards (id, org_id, vendor_id, connection_id, card_id, last_four, kind, charges_from, status, linked_by, linked_at, funding)
             VALUES ('{card}', '{org}', '{vendor}', '{connection}', 'card-seed', '4242', 'credit', '2026-01-01', 'active', 'seed', '2026-06-01T00:00:00Z', 'open')"
        ),
        format!(
            "INSERT INTO bills (id, org_id, vendor_id, invoice_number, invoice_key, invoice_date, amount_cents, currency, state, created_by, received_at)
             VALUES ('{bill_paired}', '{org}', '{vendor}', 'INV-PAIRED', 'invpaired', '2026-06-10', 22995, 'USD', 'paid', 'seed', '2026-06-10T00:00:00Z')"
        ),
        format!(
            "INSERT INTO bills (id, org_id, vendor_id, invoice_number, invoice_key, invoice_date, amount_cents, currency, state, created_by, received_at)
             VALUES ('{bill_unpaired}', '{org}', '{vendor}', 'INV-OPEN', 'invopen', '2026-06-11', 15000, 'USD', 'open', 'seed', '2026-06-11T00:00:00Z')"
        ),
        format!(
            "INSERT INTO card_charges (id, org_id, connection_id, vendor_card_id, vendor_id, transaction_id, amount_cents, status, charged_at, posted_at, bill_id, rule, matched_by, matched_at, created_at, updated_at)
             VALUES ('{charge_paired}', '{org}', '{connection}', '{card}', '{vendor}', 'txn-paired', 22995, 'posted', '2026-06-12T00:00:00Z', '2026-06-13T00:00:00Z', '{bill_paired}', 'amount', 'bank', '2026-06-13T01:00:00Z', '2026-06-12T00:00:00Z', '2026-06-13T01:00:00Z')"
        ),
        format!(
            "INSERT INTO card_charges (id, org_id, connection_id, vendor_card_id, vendor_id, transaction_id, amount_cents, status, charged_at, posted_at, created_at, updated_at)
             VALUES ('{charge_unpaired}', '{org}', '{connection}', '{card}', '{vendor}', 'txn-open', 15000, 'posted', '2026-06-14T00:00:00Z', '2026-06-15T00:00:00Z', '2026-06-14T00:00:00Z', '2026-06-15T00:00:00Z')"
        ),
    ] {
        conn.execute(sqlx::AssertSqlSafe(sql)).await.unwrap();
    }
    drop(conn);

    // Run 0089+ on pool connections with no org selected, as deploys do.
    migrator.run(&pool).await.unwrap();

    // Verify forced RLS hides rows when no org is selected.
    let mut no_org = pool.acquire().await.unwrap();
    no_org
        .execute("SELECT set_config('payvy.org_id', '', false)")
        .await
        .unwrap();
    let hidden_count: i64 = sqlx::query_scalar("SELECT count(*) FROM card_charge_bills")
        .fetch_one(&mut *no_org)
        .await
        .unwrap();
    assert_eq!(hidden_count, 0, "forced RLS must hide rows without an org");

    for table in ["card_charge_bills", "card_charges", "bills", "documents"] {
        let row = sqlx::query(
            "SELECT relrowsecurity, relforcerowsecurity FROM pg_class WHERE relname = $1",
        )
        .bind(table)
        .fetch_one(&mut *no_org)
        .await
        .unwrap();
        let enabled: bool = row.get("relrowsecurity");
        let forced: bool = row.get("relforcerowsecurity");
        assert!(enabled && forced, "{table} must have forced RLS");
    }
    drop(no_org);

    // Verify backfill under the tenant.
    let mut conn = pool.acquire().await.unwrap();
    conn.execute(
        "SELECT set_config('payvy.org_id', '00000000-0000-0000-0000-000000000001', false)",
    )
    .await
    .unwrap();
    let rows = sqlx::query(
        "SELECT charge_id, bill_id, amount_cents, rule, matched_by, matched_at FROM card_charge_bills",
    )
    .fetch_all(&mut *conn)
    .await
    .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].get::<Uuid, _>("charge_id"), charge_paired);
    assert_eq!(rows[0].get::<Uuid, _>("bill_id"), bill_paired);
    assert_eq!(rows[0].get::<i64, _>("amount_cents"), 22995);
    assert_eq!(rows[0].get::<String, _>("rule"), "amount");
    assert_eq!(rows[0].get::<String, _>("matched_by"), "bank");
    assert_eq!(
        rows[0].get::<chrono::DateTime<chrono::Utc>, _>("matched_at"),
        "2026-06-13T01:00:00Z"
            .parse::<chrono::DateTime<chrono::Utc>>()
            .unwrap()
    );

    // One bill cannot be paid by a second live charge.
    let dup_bill = format!(
        "INSERT INTO card_charge_bills (org_id, charge_id, bill_id, amount_cents, rule, matched_by, matched_at)
         VALUES ('{org}', '{charge_unpaired}', '{bill_paired}', 22995, 'person', 'seed', '2026-06-15T00:00:00Z')"
    );
    assert!(
        conn.execute(sqlx::AssertSqlSafe(dup_bill)).await.is_err(),
        "a bill must not belong to two live charges"
    );

    // documents.receipt_charge_id enforces filing_target and one-receipt-per-charge.
    let doc_ok = Uuid::new_v4();
    let doc_dup = Uuid::new_v4();
    let doc_bad = Uuid::new_v4();
    conn.execute(sqlx::AssertSqlSafe(format!(
        "INSERT INTO documents (id, org_id, filename, content_type, size_bytes, sha256, storage_key, source, status, receipt_charge_id, supporting_upload, created_by, received_at)
         VALUES ('{doc_ok}', '{org}', 'r1.pdf', 'application/pdf', 10, 'aaaa', 'k1', 'upload', 'filed', '{charge_paired}', true, 'seed', '2026-06-13T00:00:00Z')"
    )))
    .await
    .unwrap();
    assert!(
        conn.execute(sqlx::AssertSqlSafe(format!(
            "INSERT INTO documents (id, org_id, filename, content_type, size_bytes, sha256, storage_key, source, status, receipt_charge_id, supporting_upload, created_by, received_at)
             VALUES ('{doc_dup}', '{org}', 'r2.pdf', 'application/pdf', 10, 'bbbb', 'k2', 'upload', 'filed', '{charge_paired}', true, 'seed', '2026-06-13T00:00:00Z')"
        )))
        .await
        .is_err(),
        "second receipt on same charge must fail unique index"
    );
    assert!(
        conn.execute(sqlx::AssertSqlSafe(format!(
            "INSERT INTO documents (id, org_id, filename, content_type, size_bytes, sha256, storage_key, source, status, receipt_charge_id, supporting_upload, created_by, received_at)
             VALUES ('{doc_bad}', '{org}', 'r3.pdf', 'application/pdf', 10, 'cccc', 'k3', 'upload', 'inbox', '{charge_unpaired}', true, 'seed', '2026-06-13T00:00:00Z')"
        )))
        .await
        .is_err(),
        "inbox document with receipt_charge_id must fail documents_filing_target"
    );

    drop(conn);
    pool.close().await;
    let sql = format!("DROP DATABASE IF EXISTS {name} WITH (FORCE)");
    let _ = admin.execute(sqlx::AssertSqlSafe(sql)).await;
}
