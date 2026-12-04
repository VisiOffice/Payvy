//! Server integration tests for custom fields across bills, purchase orders,
//! and vendors: definitions, validation, bank-detail refusals, required-field
//! rules, PO sender metadata, filtering + paging, audit events, RLS, and roles.

mod common;
use common::{TestDb, agent, commit, person, status, vendor};
use payvy_domain::permissions::Role;
use payvy_server::Actor;
use payvy_server::commands::CommandError;
use payvy_store::{ActorKind, DEFAULT_ORG};
use serde_json::{Value, json};
use uuid::Uuid;

async fn po_on(db: &TestDb) {
    commit(
        &db.state,
        &person("admin"),
        "po.configure",
        json!({ "enabled": true }),
    )
    .await
    .unwrap();
}

async fn add_person(db: &TestDb, name: &str, roles: Value) -> Actor {
    commit(
        &db.state,
        &person("admin"),
        "person.add",
        json!({
            "name": name,
            "actor": name,
            "email": format!("{name}@example.com"),
            "roles": roles,
        }),
    )
    .await
    .unwrap();
    Actor::person(DEFAULT_ORG, name)
}

async fn events_for(db: &TestDb, who: &Actor, entity_id: &str) -> Vec<Value> {
    let r = commit(
        &db.state,
        who,
        "event.list",
        json!({ "entity_id": entity_id, "limit": 100 }),
    )
    .await
    .unwrap();
    r["result"]["events"]
        .as_array()
        .cloned()
        .unwrap_or_default()
}

#[tokio::test]
async fn define_update_retire_reactivate_and_30_limit() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let admin = person("admin");

    // Define a choice field.
    let created = commit(
        &db.state,
        &admin,
        "custom_field.define",
        json!({
            "key": "cost_centre",
            "label": "Cost centre",
            "applies_to": ["bill", "vendor"],
            "kind": "choice",
            "choices": [
                { "value": "Eng", "retired": false },
                { "value": "Ops", "retired": false }
            ],
            "required": { "bill": false, "purchase_order": false, "vendor": false }
        }),
    )
    .await
    .unwrap();
    let field_id = created["result"]["custom_field"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(created["result"]["custom_field"]["key"], "cost_centre");

    // Duplicate live key is refused.
    let dup = commit(
        &db.state,
        &admin,
        "custom_field.define",
        json!({
            "key": "cost_centre",
            "label": "Duplicate",
            "applies_to": ["bill"],
            "kind": "text"
        }),
    )
    .await
    .unwrap_err();
    assert!(matches!(dup, CommandError::Conflict(_)), "{dup}");

    // Bank-detail words and card/account numbers are refused at define.
    for bad in [
        json!({ "key": "routing_number", "label": "Code", "applies_to": ["bill"], "kind": "text" }),
        json!({ "key": "bank_info", "label": "Bank account", "applies_to": ["bill"], "kind": "text" }),
        json!({
            "key": "dept",
            "label": "Department",
            "applies_to": ["bill"],
            "kind": "choice",
            "choices": [{ "value": "routing number", "retired": false }]
        }),
    ] {
        let err = commit(&db.state, &admin, "custom_field.define", bad)
            .await
            .unwrap_err();
        assert!(matches!(err, CommandError::Invalid(_)), "{err}");
    }

    // No-op update is refused.
    let noop = commit(
        &db.state,
        &admin,
        "custom_field.update",
        json!({ "field_id": field_id, "label": "Cost centre" }),
    )
    .await
    .unwrap_err();
    assert!(matches!(noop, CommandError::Conflict(_)), "{noop}");

    // Renaming or deleting an existing choice value is refused.
    let renamed = commit(
        &db.state,
        &admin,
        "custom_field.update",
        json!({
            "field_id": field_id,
            "choices": [
                { "value": "Engineering", "retired": false },
                { "value": "Ops", "retired": false }
            ]
        }),
    )
    .await
    .unwrap_err();
    assert!(matches!(renamed, CommandError::Invalid(_)), "{renamed}");

    // Adding a choice value and retiring an existing one succeeds.
    let updated = commit(
        &db.state,
        &admin,
        "custom_field.update",
        json!({
            "field_id": field_id,
            "label": "Cost Centre",
            "choices": [
                { "value": "Eng", "retired": false },
                { "value": "Ops", "retired": true },
                { "value": "Sales", "retired": false }
            ]
        }),
    )
    .await
    .unwrap();
    assert_eq!(updated["result"]["custom_field"]["label"], "Cost Centre");

    // Fill up to 30 live definitions; the 31st is refused.
    for i in 1..30 {
        commit(
            &db.state,
            &admin,
            "custom_field.define",
            json!({
                "key": format!("field_{i}"),
                "label": format!("Field {i}"),
                "applies_to": ["bill"],
                "kind": "text"
            }),
        )
        .await
        .unwrap();
    }
    let over = commit(
        &db.state,
        &admin,
        "custom_field.define",
        json!({
            "key": "field_31",
            "label": "Field 31",
            "applies_to": ["bill"],
            "kind": "text"
        }),
    )
    .await
    .unwrap_err();
    assert!(matches!(over, CommandError::Conflict(_)), "{over}");

    // Retiring one frees a slot; editing a retired field is refused; retiring twice is refused.
    commit(
        &db.state,
        &admin,
        "custom_field.retire",
        json!({ "field_id": field_id }),
    )
    .await
    .unwrap();
    let edit_retired = commit(
        &db.state,
        &admin,
        "custom_field.update",
        json!({ "field_id": field_id, "label": "Changed" }),
    )
    .await
    .unwrap_err();
    assert!(
        matches!(edit_retired, CommandError::Conflict(_)),
        "{edit_retired}"
    );
    let retire_again = commit(
        &db.state,
        &admin,
        "custom_field.retire",
        json!({ "field_id": field_id }),
    )
    .await
    .unwrap_err();
    assert!(
        matches!(retire_again, CommandError::Conflict(_)),
        "{retire_again}"
    );

    // Now the 30th slot is free again.
    let f30 = commit(
        &db.state,
        &admin,
        "custom_field.define",
        json!({
            "key": "field_30",
            "label": "Field 30",
            "applies_to": ["bill"],
            "kind": "text"
        }),
    )
    .await
    .unwrap();
    let f30_id = f30["result"]["custom_field"]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    // Reactivating while at 30 live fields is refused; retiring field_30 allows reactivation.
    let reactivate_full = commit(
        &db.state,
        &admin,
        "custom_field.reactivate",
        json!({ "field_id": field_id }),
    )
    .await
    .unwrap_err();
    assert!(
        matches!(reactivate_full, CommandError::Conflict(_)),
        "{reactivate_full}"
    );

    commit(
        &db.state,
        &admin,
        "custom_field.retire",
        json!({ "field_id": f30_id }),
    )
    .await
    .unwrap();
    let reactivated = commit(
        &db.state,
        &admin,
        "custom_field.reactivate",
        json!({ "field_id": field_id }),
    )
    .await
    .unwrap();
    assert!(reactivated["result"]["custom_field"]["retired_at"].is_null());

    db.drop().await;
}

#[tokio::test]
async fn values_validation_retired_reads_bank_refusals_and_events_across_entities() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    po_on(&db).await;
    let admin = person("admin");
    let ap = agent("claude-ap");

    // Define all 5 kinds applying to all 3 entity types, with explicit positions.
    let defs_input = [
        json!({ "key": "job_code", "label": "Job code", "applies_to": ["bill", "purchase_order", "vendor"], "kind": "text", "position": 1 }),
        json!({ "key": "budget_ref", "label": "Budget ref", "applies_to": ["bill", "purchase_order", "vendor"], "kind": "number", "position": 2 }),
        json!({ "key": "service_date", "label": "Service date", "applies_to": ["bill", "purchase_order", "vendor"], "kind": "date", "position": 3 }),
        json!({ "key": "billable", "label": "Billable", "applies_to": ["bill", "purchase_order", "vendor"], "kind": "boolean", "position": 4 }),
        json!({
            "key": "department",
            "label": "Department",
            "applies_to": ["bill", "purchase_order", "vendor"],
            "kind": "choice",
            "choices": [
                { "value": "Eng", "retired": false },
                { "value": "Legacy", "retired": true }
            ],
            "position": 5
        }),
    ];
    let mut def_ids = std::collections::HashMap::new();
    for d in defs_input {
        let r = commit(&db.state, &admin, "custom_field.define", d)
            .await
            .unwrap();
        def_ids.insert(
            r["result"]["custom_field"]["key"]
                .as_str()
                .unwrap()
                .to_owned(),
            r["result"]["custom_field"]["id"]
                .as_str()
                .unwrap()
                .to_owned(),
        );
    }

    // Create vendor with all 5 kinds (by agent with prepare scope).
    let v = commit(
        &db.state,
        &ap,
        "vendor.create",
        json!({
            "name": "Acme Corp",
            "terms_days": 30,
            "custom": {
                "job_code": "JOB-4100",
                "budget_ref": "1250.50",
                "service_date": "2027-01-15",
                "billable": true,
                "department": "Eng"
            }
        }),
    )
    .await
    .unwrap();
    let vendor_id = v["result"]["id"].as_str().unwrap().to_owned();
    assert_eq!(v["result"]["custom"]["job_code"], "JOB-4100");
    assert_eq!(v["result"]["custom"]["billable"], true);
    let ordered_keys: Vec<&str> = v["result"]["custom_fields"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["key"].as_str().unwrap())
        .collect();
    assert_eq!(
        ordered_keys,
        vec![
            "job_code",
            "budget_ref",
            "service_date",
            "billable",
            "department"
        ]
    );

    // Invalid writes are refused: unknown key, wrong types, retired choice, bank words, card/account numbers.
    for bad in [
        json!({ "unknown_key": "x" }),
        json!({ "budget_ref": "not-a-number" }),
        json!({ "service_date": "01/15/2027" }),
        json!({ "billable": "yes" }),
        json!({ "department": "Legacy" }),
        json!({ "department": "Unknown" }),
        json!({ "job_code": "routing number 123" }),
        json!({ "job_code": "4111-1111-1111-1111" }),
        json!({ "budget_ref": "021000021" }),
    ] {
        let err = commit(
            &db.state,
            &admin,
            "vendor.update",
            json!({ "vendor_id": vendor_id, "custom": bad }),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, CommandError::Invalid(_)), "{err}");
    }

    // Changing only custom fields on vendor emits vendor.custom_changed with from/to; no-op refused.
    commit(
        &db.state,
        &admin,
        "vendor.update",
        json!({ "vendor_id": vendor_id, "custom": { "job_code": "JOB-4200" } }),
    )
    .await
    .unwrap();
    let v_events = events_for(&db, &admin, &vendor_id).await;
    let v_changed = v_events
        .iter()
        .find(|e| e["kind"] == "vendor.custom_changed")
        .expect("vendor.custom_changed event");
    assert_eq!(v_changed["payload"]["from"]["job_code"], "JOB-4100");
    assert_eq!(v_changed["payload"]["to"]["job_code"], "JOB-4200");

    let v_noop = commit(
        &db.state,
        &admin,
        "vendor.update",
        json!({ "vendor_id": vendor_id, "custom": { "job_code": "JOB-4200" } }),
    )
    .await
    .unwrap_err();
    assert!(matches!(v_noop, CommandError::Conflict(_)), "{v_noop}");

    // Bill: create with custom values, update only custom values -> bill.custom_changed, no-op refused.
    let b = commit(
        &db.state,
        &admin,
        "bill.create",
        json!({
            "vendor_id": vendor_id,
            "invoice_number": "INV-100",
            "invoice_date": "2027-01-15",
            "amount_cents": 10000,
            "custom": {
                "job_code": "JOB-100",
                "department": "Eng",
                "billable": false
            }
        }),
    )
    .await
    .unwrap();
    let bill_id = b["result"]["bill"]["id"].as_str().unwrap().to_owned();
    assert_eq!(b["result"]["custom"]["department"], "Eng");

    commit(
        &db.state,
        &ap,
        "bill.update",
        json!({ "bill_id": bill_id, "custom": { "job_code": "JOB-101" } }),
    )
    .await
    .unwrap();
    let b_events = events_for(&db, &admin, &bill_id).await;
    let b_changed = b_events
        .iter()
        .find(|e| e["kind"] == "bill.custom_changed")
        .expect("bill.custom_changed event");
    assert_eq!(b_changed["payload"]["from"]["job_code"], "JOB-100");
    assert_eq!(b_changed["payload"]["to"]["job_code"], "JOB-101");

    let b_noop = commit(
        &db.state,
        &admin,
        "bill.update",
        json!({ "bill_id": bill_id, "custom": { "job_code": "JOB-101" } }),
    )
    .await
    .unwrap_err();
    assert!(matches!(b_noop, CommandError::Conflict(_)), "{b_noop}");

    // PO: create with custom values, update only custom values -> po.custom_changed.
    let po = commit(
        &db.state,
        &admin,
        "po.create",
        json!({
            "vendor_id": vendor_id,
            "po_number": "PO-100",
            "authorized_cents": 50000,
            "custom": { "job_code": "JOB-PO-1", "department": "Eng" }
        }),
    )
    .await
    .unwrap();
    let po_id = po["result"]["id"].as_str().unwrap().to_owned();
    assert_eq!(po["result"]["custom"]["job_code"], "JOB-PO-1");

    commit(
        &db.state,
        &admin,
        "po.update",
        json!({ "po_id": po_id, "custom": { "job_code": "JOB-PO-2" } }),
    )
    .await
    .unwrap();
    let po_events = events_for(&db, &admin, &po_id).await;
    let po_changed = po_events
        .iter()
        .find(|e| e["kind"] == "po.custom_changed")
        .expect("po.custom_changed event");
    assert_eq!(po_changed["payload"]["from"]["job_code"], "JOB-PO-1");
    assert_eq!(po_changed["payload"]["to"]["job_code"], "JOB-PO-2");

    // Retire `department`: writing it is refused, reading still shows stored value as retired.
    commit(
        &db.state,
        &admin,
        "custom_field.retire",
        json!({ "field_id": def_ids["department"] }),
    )
    .await
    .unwrap();
    let write_retired = commit(
        &db.state,
        &admin,
        "bill.update",
        json!({ "bill_id": bill_id, "custom": { "department": "Eng" } }),
    )
    .await
    .unwrap_err();
    assert!(
        matches!(write_retired, CommandError::Invalid(_)),
        "{write_retired}"
    );
    let read_bill = commit(&db.state, &admin, "bill.get", json!({ "bill_id": bill_id }))
        .await
        .unwrap();
    assert_eq!(read_bill["result"]["custom"]["department"], "Eng");
    let dept_field = read_bill["result"]["custom_fields"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["key"] == "department")
        .unwrap();
    assert_eq!(dept_field["retired"], true);
    assert_eq!(dept_field["value"], "Eng");

    db.drop().await;
}

#[tokio::test]
async fn required_enforced_for_person_only_and_never_changes_bill_status_or_payment() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    po_on(&db).await;
    let admin = person("admin");
    let ap = agent("claude-ap");

    commit(
        &db.state,
        &admin,
        "custom_field.define",
        json!({
            "key": "project",
            "label": "Project",
            "applies_to": ["bill", "purchase_order", "vendor"],
            "kind": "text",
            "required": { "bill": true, "purchase_order": true, "vendor": true }
        }),
    )
    .await
    .unwrap();

    // Person cannot create vendor, PO, or bill without `project`.
    let v_err = commit(
        &db.state,
        &admin,
        "vendor.create",
        json!({ "name": "No Project Vendor" }),
    )
    .await
    .unwrap_err();
    assert!(matches!(v_err, CommandError::Invalid(_)), "{v_err}");

    // Agent CAN create vendor without `project`, and read flags `missing_required_custom`.
    let v_agent = commit(
        &db.state,
        &ap,
        "vendor.create",
        json!({ "name": "Agent Vendor", "terms_days": 30 }),
    )
    .await
    .unwrap();
    let vendor_id = v_agent["result"]["id"].as_str().unwrap().to_owned();
    assert_eq!(
        v_agent["result"]["missing_required_custom"],
        json!([{ "key": "project", "label": "Project" }])
    );

    // Person cannot create PO without `project`; agent and PO sender CAN.
    let po_err = commit(
        &db.state,
        &admin,
        "po.create",
        json!({ "vendor_id": vendor_id, "po_number": "PO-REQ-1", "authorized_cents": 10000 }),
    )
    .await
    .unwrap_err();
    assert!(matches!(po_err, CommandError::Invalid(_)), "{po_err}");

    let po_agent = commit(
        &db.state,
        &ap,
        "po.create",
        json!({ "vendor_id": vendor_id, "po_number": "PO-REQ-2", "authorized_cents": 10000 }),
    )
    .await
    .unwrap();
    assert_eq!(
        po_agent["result"]["missing_required_custom"],
        json!([{ "key": "project", "label": "Project" }])
    );

    // Person cannot create bill without `project`.
    let bill_err = commit(
        &db.state,
        &admin,
        "bill.create",
        json!({
            "vendor_id": vendor_id,
            "invoice_number": "INV-REQ-1",
            "invoice_date": "2027-01-15",
            "amount_cents": 5000
        }),
    )
    .await
    .unwrap_err();
    assert!(matches!(bill_err, CommandError::Invalid(_)), "{bill_err}");

    // Agent CAN create bill without `project` (simulating agent/email-extraction creation).
    let bill_missing = commit(
        &db.state,
        &ap,
        "bill.create",
        json!({
            "vendor_id": vendor_id,
            "invoice_number": "INV-MISSING",
            "invoice_date": "2027-01-15",
            "amount_cents": 5000
        }),
    )
    .await
    .unwrap();
    let missing_id = bill_missing["result"]["bill"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(
        bill_missing["result"]["missing_required_custom"],
        json!([{ "key": "project", "label": "Project" }])
    );

    // Identical bill WITH `project` filled has the exact same evaluated workflow status!
    let bill_filled = commit(
        &db.state,
        &admin,
        "bill.create",
        json!({
            "vendor_id": vendor_id,
            "invoice_number": "INV-FILLED",
            "invoice_date": "2027-01-15",
            "amount_cents": 5000,
            "custom": { "project": "Alpha" }
        }),
    )
    .await
    .unwrap();
    let filled_id = bill_filled["result"]["bill"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(
        status(&db.state, &admin, &missing_id).await,
        status(&db.state, &admin, &filled_id).await
    );

    // Person cannot clear a required field via bill.update.
    let clear_err = commit(
        &db.state,
        &admin,
        "bill.update",
        json!({ "bill_id": filled_id, "custom": { "project": null } }),
    )
    .await
    .unwrap_err();
    assert!(matches!(clear_err, CommandError::Invalid(_)), "{clear_err}");

    // Missing required field never holds a payment: approve + release (paid elsewhere) succeeds!
    if status(&db.state, &admin, &missing_id).await == "awaiting_approval" {
        commit(
            &db.state,
            &admin,
            "bill.approve",
            json!({ "bill_id": missing_id }),
        )
        .await
        .unwrap();
    }
    let released = common::confirm(
        &db.state,
        &admin,
        "bill.release",
        json!({ "bill_id": missing_id, "pay_elsewhere": true }),
    )
    .await
    .unwrap();
    assert_eq!(released["result"]["bill"]["state"], "open");
    assert_eq!(status(&db.state, &admin, &missing_id).await, "released");

    db.drop().await;
}

#[tokio::test]
async fn po_sender_metadata_wrong_type_kept_and_promote_key_works() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    po_on(&db).await;
    let admin = person("admin");
    let vendor_id = vendor(&db.state, &admin, "Quarry Supply").await;

    // Define a required `date` field on purchase_order BEFORE the sender sends metadata.
    commit(
        &db.state,
        &admin,
        "custom_field.define",
        json!({
            "key": "target_date",
            "label": "Target date",
            "applies_to": ["purchase_order"],
            "kind": "date",
            "required": { "bill": false, "purchase_order": true, "vendor": false }
        }),
    )
    .await
    .unwrap();

    // Authorize a sender key.
    add_person(&db, "robert", json!([Role::Admin])).await;
    let key_id = db
        .state
        .store
        .insert_api_key(
            DEFAULT_ORG,
            "quarry",
            ActorKind::Agent,
            &payvy_server::hash_key("quarry-cf-key"),
        )
        .await
        .unwrap();
    commit(
        &db.state,
        &person("robert"),
        "po.source_authorize",
        json!({
            "source": "quarry",
            "key_id": key_id,
            "vendor_ids": [vendor_id],
            "max_cents": 100000,
            "owner": "robert"
        }),
    )
    .await
    .unwrap();
    let sender = agent("quarry").with_key(key_id);

    // Sender sends wrong-type `target_date` AND undefined `dispatch_code` -> NEVER refused!
    let upserted = commit(
        &db.state,
        &sender,
        "po.upsert",
        json!({
            "vendor_id": vendor_id,
            "po_number": "PO-SEND-1",
            "external_source": "quarry",
            "external_id": "ext-1",
            "authorized_cents": 20000,
            "metadata": {
                "target_date": "next-tuesday",
                "dispatch_code": "DSP-77"
            },
            "lines": [{ "description": "Gravel", "amount_cents": 20000 }]
        }),
    )
    .await
    .unwrap();
    let po_id = upserted["result"]["id"].as_str().unwrap().to_owned();
    assert_eq!(upserted["result"]["custom"]["target_date"], "next-tuesday");
    assert_eq!(
        upserted["result"]["custom_unrecognised"],
        json!(["target_date"])
    );
    assert_eq!(
        upserted["result"]["other_metadata"],
        json!({ "dispatch_code": "DSP-77" })
    );

    // Admin fixes `target_date` via po.update; undefined `dispatch_code` stays untouched in other_metadata!
    let fixed = commit(
        &db.state,
        &admin,
        "po.update",
        json!({ "po_id": po_id, "custom": { "target_date": "2027-02-01" } }),
    )
    .await
    .unwrap();
    assert_eq!(fixed["result"]["custom"]["target_date"], "2027-02-01");
    assert_eq!(fixed["result"]["custom_unrecognised"], json!([]));
    assert_eq!(
        fixed["result"]["other_metadata"],
        json!({ "dispatch_code": "DSP-77" })
    );

    // "Make this a field": define `dispatch_code`, then reading the PO shows it in `custom` and no longer in `other_metadata`.
    commit(
        &db.state,
        &admin,
        "custom_field.define",
        json!({
            "key": "dispatch_code",
            "label": "Dispatch code",
            "applies_to": ["purchase_order"],
            "kind": "text"
        }),
    )
    .await
    .unwrap();
    let after_promote = commit(&db.state, &admin, "po.get", json!({ "po_id": po_id }))
        .await
        .unwrap();
    assert_eq!(after_promote["result"]["custom"]["dispatch_code"], "DSP-77");
    assert_eq!(after_promote["result"]["other_metadata"], json!({}));

    // A person fills in a field the sender never sends. The sender's next
    // change replaces its own keys and leaves the person's value alone.
    commit(
        &db.state,
        &admin,
        "custom_field.define",
        json!({ "key": "job", "label": "Job", "applies_to": ["purchase_order"], "kind": "text" }),
    )
    .await
    .unwrap();
    // An agent sets it (people need Admin; `po.update` stays person-only).
    commit(
        &db.state,
        &agent("helper"),
        "po.set_custom",
        json!({ "po_id": po_id, "custom": { "job": "J-12" } }),
    )
    .await
    .unwrap();
    let resent = commit(
        &db.state,
        &sender,
        "po.upsert",
        json!({
            "vendor_id": vendor_id,
            "po_number": "PO-SEND-1",
            "external_source": "quarry",
            "external_id": "ext-1",
            "authorized_cents": 20000,
            "metadata": { "target_date": "2027-03-01", "dispatch_code": "DSP-78" },
            "lines": [{ "description": "Gravel", "amount_cents": 20000 }]
        }),
    )
    .await
    .unwrap();
    assert_eq!(resent["result"]["custom"]["job"], "J-12");
    assert_eq!(resent["result"]["custom"]["dispatch_code"], "DSP-78");
    assert_eq!(resent["result"]["custom"]["target_date"], "2027-03-01");

    db.drop().await;
}

#[tokio::test]
async fn filters_q_search_combined_filters_paging_and_3_slot_cap() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    po_on(&db).await;
    let admin = person("admin");

    for d in [
        json!({ "key": "job", "label": "Job", "applies_to": ["bill", "purchase_order", "vendor"], "kind": "text" }),
        json!({
            "key": "dept",
            "label": "Department",
            "applies_to": ["bill", "purchase_order", "vendor"],
            "kind": "choice",
            "choices": [
                { "value": "Eng", "retired": false },
                { "value": "Ops", "retired": false },
                { "value": "HR", "retired": false }
            ]
        }),
        json!({ "key": "billable", "label": "Billable", "applies_to": ["bill", "purchase_order", "vendor"], "kind": "boolean" }),
        json!({ "key": "quarter", "label": "Quarter", "applies_to": ["bill", "purchase_order", "vendor"], "kind": "text" }),
    ] {
        commit(&db.state, &admin, "custom_field.define", d)
            .await
            .unwrap();
    }

    let v1 = commit(
        &db.state,
        &admin,
        "vendor.create",
        json!({
            "name": "Alpha Inc",
            "terms_days": 30,
            "custom": { "job": "Bridge North", "dept": "Eng", "billable": true, "quarter": "Q1" }
        }),
    )
    .await
    .unwrap()["result"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let v2 = commit(
        &db.state,
        &admin,
        "vendor.create",
        json!({
            "name": "Beta LLC",
            "terms_days": 30,
            "custom": { "job": "Tunnel South", "dept": "Ops", "billable": false, "quarter": "Q2" }
        }),
    )
    .await
    .unwrap()["result"]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    // 4 custom filter slots are refused on all three list commands.
    let too_many = json!({
        "job": "Bridge North",
        "dept": "Eng",
        "billable": true,
        "quarter": "Q1"
    });
    for cmd in ["bill.list", "po.list", "vendor.list"] {
        let err = commit(&db.state, &admin, cmd, json!({ "custom": too_many }))
            .await
            .unwrap_err();
        assert!(matches!(err, CommandError::Invalid(_)), "{cmd}: {err}");
    }

    // vendor.list: filter by custom + q matching text custom field.
    let v_by_q = commit(&db.state, &admin, "vendor.list", json!({ "q": "tunnel" }))
        .await
        .unwrap();
    assert_eq!(v_by_q["result"]["vendors"].as_array().unwrap().len(), 1);
    assert_eq!(v_by_q["result"]["vendors"][0]["id"], v2);

    let v_by_3 = commit(
        &db.state,
        &admin,
        "vendor.list",
        json!({ "custom": { "dept": ["Eng", "HR"], "billable": true, "quarter": "Q1" } }),
    )
    .await
    .unwrap();
    assert_eq!(v_by_3["result"]["vendors"].as_array().unwrap().len(), 1);
    assert_eq!(v_by_3["result"]["vendors"][0]["id"], v1);

    // po.list: create 2 POs, filter by custom & q.
    commit(
        &db.state,
        &admin,
        "po.create",
        json!({
            "vendor_id": v1,
            "po_number": "PO-A",
            "authorized_cents": 10000,
            "custom": { "job": "Solar Grid", "dept": "Eng", "billable": true }
        }),
    )
    .await
    .unwrap();
    commit(
        &db.state,
        &admin,
        "po.create",
        json!({
            "vendor_id": v2,
            "po_number": "PO-B",
            "authorized_cents": 20000,
            "custom": { "job": "Wind Farm", "dept": "Ops", "billable": false }
        }),
    )
    .await
    .unwrap();
    let po_q = commit(&db.state, &admin, "po.list", json!({ "q": "solar" }))
        .await
        .unwrap();
    assert_eq!(
        po_q["result"]["purchase_orders"].as_array().unwrap().len(),
        1
    );
    assert_eq!(po_q["result"]["purchase_orders"][0]["po_number"], "PO-A");

    let po_cf = commit(
        &db.state,
        &admin,
        "po.list",
        json!({ "custom": { "dept": "Ops", "billable": false } }),
    )
    .await
    .unwrap();
    assert_eq!(
        po_cf["result"]["purchase_orders"].as_array().unwrap().len(),
        1
    );
    assert_eq!(po_cf["result"]["purchase_orders"][0]["po_number"], "PO-B");

    // bill.list: create 3 bills, test custom filter + existing filters + q + cursor paging.
    let mut matching_ids = Vec::new();
    for (idx, (vid, num, cents, job, dept, billable)) in [
        (&v1, "INV-1", 10000, "Skyline Tower", "Eng", true),
        (&v1, "INV-2", 25000, "Skyline Annex", "Ops", true),
        (&v2, "INV-3", 30000, "Harbor Pier", "HR", false),
    ]
    .into_iter()
    .enumerate()
    {
        let r = commit(
            &db.state,
            &admin,
            "bill.create",
            json!({
                "vendor_id": vid,
                "invoice_number": num,
                "invoice_date": format!("2027-01-1{}", idx + 1),
                "amount_cents": cents,
                "custom": { "job": job, "dept": dept, "billable": billable }
            }),
        )
        .await
        .unwrap();
        if idx < 2 {
            matching_ids.push(r["result"]["bill"]["id"].as_str().unwrap().to_owned());
        }
    }

    // q matches text custom field `job`.
    let b_q = commit(&db.state, &admin, "bill.list", json!({ "q": "harbor" }))
        .await
        .unwrap();
    assert_eq!(b_q["result"]["bills"].as_array().unwrap().len(), 1);
    assert_eq!(b_q["result"]["bills"][0]["bill"]["invoice_number"], "INV-3");

    // Combined custom filter (multi-value + boolean) + vendor_ids + min_cents + keyset paging (limit: 1).
    let filter = json!({
        "vendor_ids": [v1],
        "min_cents": 5000,
        "custom": { "dept": ["Eng", "Ops"], "billable": true },
        "limit": 1
    });
    let page1 = commit(&db.state, &admin, "bill.list", filter.clone())
        .await
        .unwrap();
    assert_eq!(page1["result"]["total"]["count"], 2);
    assert_eq!(page1["result"]["bills"].as_array().unwrap().len(), 1);
    let cursor = page1["result"]["next_cursor"].as_str().unwrap().to_owned();
    let first_id = page1["result"]["bills"][0]["bill"]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    let mut page2_input = filter;
    page2_input["cursor"] = json!(cursor);
    let page2 = commit(&db.state, &admin, "bill.list", page2_input)
        .await
        .unwrap();
    assert_eq!(page2["result"]["bills"].as_array().unwrap().len(), 1);
    assert!(page2["result"]["next_cursor"].is_null());
    let second_id = page2["result"]["bills"][0]["bill"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_ne!(first_id, second_id);
    assert!(matching_ids.contains(&first_id));
    assert!(matching_ids.contains(&second_id));

    db.drop().await;
}

#[tokio::test]
async fn permissions_rls_and_vendor_owner_isolation() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let admin = person("admin");
    let clerk = add_person(&db, "clerk", json!([Role::ApClerk])).await;
    let owner = add_person(&db, "owner", json!([Role::VendorOwner])).await;
    let ap = agent("claude-ap");

    // Non-Admin and Agent cannot define custom fields.
    let def_payload = json!({
        "key": "site_code",
        "label": "Site code",
        "applies_to": ["bill"],
        "kind": "text"
    });
    assert!(matches!(
        commit(
            &db.state,
            &clerk,
            "custom_field.define",
            def_payload.clone()
        )
        .await,
        Err(CommandError::Forbidden(_))
    ));
    assert!(matches!(
        commit(
            &db.state,
            &owner,
            "custom_field.define",
            def_payload.clone()
        )
        .await,
        Err(CommandError::Forbidden(_))
    ));
    assert!(matches!(
        commit(&db.state, &ap, "custom_field.define", def_payload).await,
        Err(CommandError::PersonOnly(_))
    ));

    // Define one bill-only field and one vendor field in Org A.
    let bill_def = commit(
        &db.state,
        &admin,
        "custom_field.define",
        json!({ "key": "gl_tag", "label": "GL tag", "applies_to": ["bill"], "kind": "text" }),
    )
    .await
    .unwrap();
    let vendor_def = commit(
        &db.state,
        &admin,
        "custom_field.define",
        json!({ "key": "tier", "label": "Tier", "applies_to": ["vendor"], "kind": "text" }),
    )
    .await
    .unwrap();
    let vendor_def_id = vendor_def["result"]["custom_field"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let _bill_def_id = bill_def["result"]["custom_field"]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    // Vendor owner calling custom_field.list sees ONLY vendor definitions.
    let owner_defs = commit(&db.state, &owner, "custom_field.list", json!({}))
        .await
        .unwrap();
    let owner_keys: Vec<&str> = owner_defs["result"]["custom_fields"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d["key"].as_str().unwrap())
        .collect();
    assert_eq!(owner_keys, vec!["tier"]);

    // Create two vendors: one owned by `owner`, one owned by nobody.
    let owned_v = commit(
        &db.state,
        &admin,
        "vendor.create",
        json!({ "name": "Owned Vendor", "custom": { "tier": "Gold" } }),
    )
    .await
    .unwrap()["result"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    commit(
        &db.state,
        &admin,
        "vendor.update",
        json!({ "vendor_id": owned_v, "owner_actor": "owner" }),
    )
    .await
    .unwrap();
    let other_v = commit(
        &db.state,
        &admin,
        "vendor.create",
        json!({ "name": "Other Vendor", "custom": { "tier": "Gold" } }),
    )
    .await
    .unwrap()["result"]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    // Vendor owner sees custom fields on their own vendor, and filtering by custom returns ONLY their vendor.
    let owner_get = commit(
        &db.state,
        &owner,
        "vendor.get",
        json!({ "vendor_id": owned_v }),
    )
    .await
    .unwrap();
    assert_eq!(owner_get["result"]["custom"]["tier"], "Gold");
    assert!(matches!(
        commit(
            &db.state,
            &owner,
            "vendor.get",
            json!({ "vendor_id": other_v })
        )
        .await,
        Err(CommandError::NotFound(_))
    ));
    let owner_list = commit(
        &db.state,
        &owner,
        "vendor.list",
        json!({ "custom": { "tier": "Gold" } }),
    )
    .await
    .unwrap();
    assert_eq!(owner_list["result"]["vendors"].as_array().unwrap().len(), 1);
    assert_eq!(owner_list["result"]["vendors"][0]["id"], owned_v);
    assert_eq!(owner_list["result"]["vendors"][0]["custom"]["tier"], "Gold");

    // Cross-org RLS: Org B cannot see, update, or retire Org A's definitions, and can define the same key independently.
    let org_b: Uuid = db.add_org().await;
    let admin_b = Actor::administrator(org_b, "admin_b");
    let list_b = commit(
        &db.state,
        &admin_b,
        "custom_field.list",
        json!({ "include_retired": true }),
    )
    .await
    .unwrap();
    assert!(
        list_b["result"]["custom_fields"]
            .as_array()
            .unwrap()
            .is_empty()
    );

    assert!(matches!(
        commit(
            &db.state,
            &admin_b,
            "custom_field.retire",
            json!({ "field_id": vendor_def_id })
        )
        .await,
        Err(CommandError::NotFound(_))
    ));

    // Org B can define the exact same key `tier`.
    commit(
        &db.state,
        &admin_b,
        "custom_field.define",
        json!({ "key": "tier", "label": "Org B Tier", "applies_to": ["vendor"], "kind": "text" }),
    )
    .await
    .unwrap();

    db.drop().await;
}

#[tokio::test]
async fn email_import_not_blocked_by_required_custom_field() {
    use base64::Engine;
    let Some(db) = TestDb::with_storage().await else {
        return;
    };
    let admin = person("admin");
    let ap = agent("claude-ap");

    commit(
        &db.state,
        &admin,
        "custom_field.define",
        json!({
            "key": "job_number",
            "label": "Job number",
            "applies_to": ["bill"],
            "kind": "text",
            "required": { "bill": true, "purchase_order": false, "vendor": false }
        }),
    )
    .await
    .unwrap();

    let pdf_bytes = format!("%PDF-1.4\n% {}\n%%EOF\n", Uuid::new_v4()).into_bytes();
    let b64_pdf = base64::engine::general_purpose::STANDARD.encode(&pdf_bytes);
    let raw_eml = format!(
        "From: Vendor <ar@example.com>\r\nTo: ap@company.example\r\nSubject: Invoice 55\r\n\
         Message-ID: <{}@example.com>\r\nContent-Type: multipart/mixed; boundary=\"b\"\r\n\r\n\
         --b\r\nContent-Type: text/plain\r\n\r\nAttached.\r\n\
         --b\r\nContent-Type: application/pdf\r\nContent-Disposition: attachment; filename=\"inv55.pdf\"\r\n\
         Content-Transfer-Encoding: base64\r\n\r\n{b64_pdf}\r\n--b--\r\n",
        Uuid::new_v4()
    );
    let imported = commit(
        &db.state,
        &ap,
        "email.import",
        json!({ "raw_base64": base64::engine::general_purpose::STANDARD.encode(raw_eml.as_bytes()) }),
    )
    .await
    .unwrap();
    let doc_id = imported["result"]["documents"][0]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    // Agent files the emailed document as a bill with no custom field -> succeeds and flags missing required field.
    let v_id = vendor(&db.state, &admin, "Emailed Vendor").await;
    let b = commit(
        &db.state,
        &ap,
        "bill.create",
        json!({
            "vendor_id": v_id,
            "invoice_number": "INV-55",
            "invoice_date": "2027-01-15",
            "amount_cents": 7500,
            "document_id": doc_id
        }),
    )
    .await
    .unwrap();
    assert_eq!(
        b["result"]["missing_required_custom"],
        json!([{ "key": "job_number", "label": "Job number" }])
    );

    db.drop().await;
}
