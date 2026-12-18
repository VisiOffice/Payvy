use crate::common::TestDb;
use payvy_server::secrets::Sealer;
use payvy_store::{self as store, DEFAULT_ORG, NewLedgerConnection, NewLedgerRecord};
use serde_json::json;
use uuid::Uuid;

/// Set up the local adapter's connection, vendor link and expense account.
pub async fn connect(
    db: &TestDb,
    state: &payvy_server::AppState,
    vendor_id: Uuid,
    post_when: &str,
) -> Uuid {
    let now = *db.clock.lock().unwrap();
    let connection = Uuid::new_v4();
    let sealed = Sealer::from_hex(&"ab".repeat(32))
        .unwrap()
        .seal(
            DEFAULT_ORG,
            &payvy_ledger::seal_purpose("netsuite"),
            "unused",
        )
        .unwrap();
    let mut tx = state.store.begin(DEFAULT_ORG).await.unwrap();
    store::insert_ledger_connection(
        &mut tx,
        DEFAULT_ORG,
        &NewLedgerConnection {
            id: connection,
            origin: None,
            provider: "netsuite",
            environment: "production",
            account_id: "1234567",
            entity_name: None,
            subsidiary_id: Some("1"),
            subsidiary_name: Some("Main"),
            currency: "USD",
            status: "active",
            auth_kind: "client_credentials",
            token_sealed: &sealed,
            post_when,
            ap_account_id: Some("25"),
            defaults: &json!({ "expense_account_id": "65" }),
            bank_account_map: &json!({}),
            created_at: now,
            created_by: "ada",
        },
    )
    .await
    .unwrap();
    store::put_ledger_link(
        &mut tx,
        DEFAULT_ORG,
        &store::PutLedgerLink {
            connection_id: connection,
            entity: "vendor",
            payvy_id: vendor_id,
            external_id: Some("77"),
            external_key: "vendor",
            status: "linked",
            error_code: None,
            error_detail: None,
            request_hash: None,
            posted_at: None,
        },
    )
    .await
    .unwrap();
    store::insert_ledger_record(
        &mut tx,
        DEFAULT_ORG,
        &NewLedgerRecord {
            connection_id: connection,
            kind: "account",
            external_id: "65",
            name: "Repairs",
            parent_external_id: None,
            inactive: false,
            detail: &json!({ "type": "expense" }),
        },
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    connection
}
