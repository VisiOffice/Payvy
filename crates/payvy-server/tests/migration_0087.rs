//! Migration 0087 backfills `per_bill_since` on a database that already
//! has per-bill cards — as the app role with no org selected, which is
//! how migrations run. Forced RLS must not hide the rows from the
//! backfill or its `events` / `card_fundings` subqueries.

use sqlx::{Connection, Executor, PgConnection, Row};
use uuid::Uuid;

#[tokio::test]
async fn per_bill_since_is_backfilled_as_the_app_role_without_an_org_selected() {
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
    migrator.run_to(86, &pool).await.unwrap();

    let org = payvy_store::DEFAULT_ORG;
    let connection = Uuid::new_v4();
    let (vendor_a, card_a) = (Uuid::new_v4(), Uuid::new_v4());
    let (vendor_b, card_b) = (Uuid::new_v4(), Uuid::new_v4());
    let mut conn = pool.acquire().await.unwrap();
    conn.execute(
        "SELECT set_config('payvy.org_id', '00000000-0000-0000-0000-000000000001', false)",
    )
    .await
    .unwrap();
    for sql in [
        format!("INSERT INTO vendors (id, org_id, name) VALUES ('{vendor_a}', '{org}', 'Seed A')"),
        format!("INSERT INTO vendors (id, org_id, name) VALUES ('{vendor_b}', '{org}', 'Seed B')"),
        format!(
            "INSERT INTO bank_connections (id, org_id, provider, environment, mode, account_id, account_name, token_sealed, created_at, created_by) VALUES ('{connection}', '{org}', 'mercury', 'sandbox', 'direct', 'acct', 'Main', '\\x00', '2026-01-01T00:00:00Z', 'seed')"
        ),
        format!(
            "INSERT INTO vendor_cards (id, org_id, vendor_id, connection_id, card_id, last_four, kind, charges_from, status, linked_by, linked_at, funding) VALUES ('{card_a}', '{org}', '{vendor_a}', '{connection}', 'card-a', '4242', 'credit', '2026-01-01', 'active', 'seed', '2026-06-01T00:00:00Z', 'per_bill')"
        ),
        format!(
            "INSERT INTO vendor_cards (id, org_id, vendor_id, connection_id, card_id, last_four, kind, charges_from, status, linked_by, linked_at, funding) VALUES ('{card_b}', '{org}', '{vendor_b}', '{connection}', 'card-b', '4243', 'credit', '2026-01-01', 'active', 'seed', '2026-06-01T00:00:00Z', 'per_bill')"
        ),
        // Card A started following at its latest funding_changed event.
        format!(
            "INSERT INTO events (org_id, kind, entity_id, actor, payload, created_at) VALUES ('{org}', 'card.funding_changed', '{card_a}', 'seed', '{{\"to\":\"per_bill\"}}', '2026-07-01T00:00:00Z')"
        ),
        // Card B has no such event; its issue funding row is the source.
        format!(
            "INSERT INTO card_fundings (id, org_id, vendor_card_id, purpose, old_target, new_target, old_interval, state, created_by, created_at) VALUES ('{}', '{org}', '{card_b}', 'issue', 0, 0, 'yearly', 'applied', 'seed', '2026-08-01T00:00:00Z')",
            Uuid::new_v4()
        ),
    ] {
        conn.execute(sqlx::AssertSqlSafe(sql)).await.unwrap();
    }
    drop(conn);

    // The rest of the migrations run on pool connections with no org
    // selected, exactly as a deploy runs them.
    migrator.run(&pool).await.unwrap();

    let mut conn = pool.acquire().await.unwrap();
    conn.execute(
        "SELECT set_config('payvy.org_id', '00000000-0000-0000-0000-000000000001', false)",
    )
    .await
    .unwrap();
    for (card, expected) in [
        (card_a, "2026-07-01T00:00:00Z"),
        (card_b, "2026-08-01T00:00:00Z"),
    ] {
        let row = sqlx::query("SELECT per_bill_since FROM vendor_cards WHERE id = $1")
            .bind(card)
            .fetch_one(&mut *conn)
            .await
            .unwrap();
        let since: Option<chrono::DateTime<chrono::Utc>> = row.get("per_bill_since");
        assert_eq!(
            since,
            Some(expected.parse().unwrap()),
            "card {card} must carry its backfilled per_bill_since"
        );
    }
    // The CHECK added after the backfill holds: a per-bill card
    // without a recorded start is refused, while an open card
    // without one and a per-bill card with one are accepted.
    let bad = format!(
        "INSERT INTO vendor_cards (id, org_id, vendor_id, connection_id, card_id, last_four, kind, charges_from, status, linked_by, linked_at, funding) VALUES ('{}', '{org}', '{vendor_a}', '{connection}', 'card-bad', '0000', 'credit', '2026-01-01', 'removed', 'seed', '2026-06-01T00:00:00Z', 'per_bill')",
        Uuid::new_v4()
    );
    assert!(
        conn.execute(sqlx::AssertSqlSafe(bad)).await.is_err(),
        "a per_bill card with no per_bill_since must fail the CHECK"
    );
    for (card_id, funding, since) in [
        ("card-open", "open", "NULL"),
        ("card-good", "per_bill", "'2026-09-01T00:00:00Z'"),
    ] {
        let ok = format!(
            "INSERT INTO vendor_cards (id, org_id, vendor_id, connection_id, card_id, last_four, kind, charges_from, status, linked_by, linked_at, funding, per_bill_since) VALUES ('{}', '{org}', '{vendor_a}', '{connection}', '{card_id}', '0001', 'credit', '2026-01-01', 'removed', 'seed', '2026-06-01T00:00:00Z', '{funding}', {since})",
            Uuid::new_v4()
        );
        conn.execute(sqlx::AssertSqlSafe(ok))
            .await
            .unwrap_or_else(|e| panic!("{funding} card must pass the CHECK: {e}"));
    }
    // Updating an open card to per_bill without a start is refused too.
    let bad_update = format!(
        "UPDATE vendor_cards SET funding = 'per_bill' WHERE card_id = 'card-open' AND org_id = '{org}'"
    );
    assert!(
        conn.execute(sqlx::AssertSqlSafe(bad_update)).await.is_err(),
        "updating to per_bill with no per_bill_since must fail the CHECK"
    );
    drop(conn);
    pool.close().await;
    let sql = format!("DROP DATABASE IF EXISTS {name} WITH (FORCE)");
    let _ = admin.execute(sqlx::AssertSqlSafe(sql)).await;
}
