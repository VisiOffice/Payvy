//! The period_rule policy: nearest_start matching per period, the
//! agent gate on po.policy_set, and pinned bills. Through commands only.

use payvy_server::commands::CommandError;
use serde_json::{Value, json};

mod common;
use common::{TestDb, agent, commit, confirm, person, vendor};

async fn po_on(db: &TestDb) {
    commit(
        &db.state,
        &person("admin"),
        "po.configure",
        json!({ "enabled": true }),
    )
    .await
    .unwrap();
    let r = commit(&db.state, &person("admin"), "person.add",
                   json!({ "email": "robert@example.com", "name": "Robert", "actor": "robert", "roles": ["admin"] })).await;
    if let Err(e) = r {
        assert!(matches!(e, CommandError::Conflict(_)), "{e}");
    }
}

/// A PO for one 28-day period at one address, $99.
async fn period_po(
    db: &TestDb,
    v: &str,
    number: &str,
    start: &str,
    end: &str,
    activate: bool,
) -> String {
    let created = commit(
        &db.state,
        &agent("setup"),
        "po.create",
        json!({
            "vendor_id": v, "po_number": number, "owner": "robert", "authorized_cents": 9_900,
            "service_address": "1 Site Rd, Springfield", "period_start": start, "period_end": end,
        }),
    )
    .await
    .unwrap();
    let id = created["result"]["id"].as_str().unwrap().to_owned();
    if activate {
        commit(
            &db.state,
            &person("robert"),
            "po.activate",
            json!({ "po_id": id }),
        )
        .await
        .unwrap();
    }
    id
}

async fn dated_bill(db: &TestDb, v: &str, number: &str, date: &str, addr: bool) -> String {
    let mut input = json!({
        "vendor_id": v, "invoice_number": number, "invoice_date": date, "amount_cents": 9_900,
    });
    if addr {
        input["service_address"] = json!("1 Site Rd, Springfield");
    }
    let b = commit(&db.state, &agent("setup"), "bill.create", input)
        .await
        .unwrap();
    b["result"]["bill"]["id"].as_str().unwrap().to_owned()
}

async fn set_rule(db: &TestDb, v: &str, rule: &str) {
    commit(
        &db.state,
        &person("robert"),
        "po.policy_set",
        json!({ "vendor_id": v, "period_rule": rule }),
    )
    .await
    .unwrap();
}

async fn allocations(db: &TestDb, bill_id: &str) -> Vec<Value> {
    let got = commit(
        &db.state,
        &agent("reader"),
        "bill.get",
        json!({ "bill_id": bill_id }),
    )
    .await
    .unwrap();
    got["result"]["purchase_orders"]["allocations"]
        .as_array()
        .unwrap()
        .clone()
}

async fn diagnosis(db: &TestDb, bill_id: &str) -> Value {
    let got = commit(
        &db.state,
        &agent("reader"),
        "bill.get",
        json!({ "bill_id": bill_id }),
    )
    .await
    .unwrap();
    got["result"]["purchase_orders"]["diagnosis"].clone()
}

#[tokio::test]
async fn the_rent_in_advance_table_under_nearest_start_and_default() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    po_on(&db).await;
    let robert = person("robert");

    // Two per-period POs at one address; the bills of the table.
    let v = vendor(&db.state, &robert, "Acme Rent").await;
    set_rule(&db, &v, "nearest_start").await;
    let p15 = period_po(&db, &v, "P15A", "2026-11-03", "2026-11-30", true).await;
    let p16 = period_po(&db, &v, "P16A", "2026-12-01", "2026-12-28", true).await;

    let b_nov = dated_bill(&db, &v, "INV-NOV", "2026-11-05", true).await;
    let b_dec = dated_bill(&db, &v, "INV-DEC", "2026-11-25", true).await;
    let a_nov = allocations(&db, &b_nov).await;
    let a_dec = allocations(&db, &b_dec).await;
    assert_eq!(a_nov.len(), 1, "{a_nov:?}");
    assert_eq!(a_nov[0]["po_id"], p15);
    assert_eq!(a_dec.len(), 1, "{a_dec:?}");
    assert_eq!(a_dec[0]["po_id"], p16);

    // Reversed arrival gives the same result.
    let v2 = vendor(&db.state, &robert, "Acme Rent Two").await;
    set_rule(&db, &v2, "nearest_start").await;
    let q15 = period_po(&db, &v2, "P15B", "2026-11-03", "2026-11-30", true).await;
    let q16 = period_po(&db, &v2, "P16B", "2026-12-01", "2026-12-28", true).await;
    let c_dec = dated_bill(&db, &v2, "INV-DEC", "2026-11-25", true).await;
    let c_nov = dated_bill(&db, &v2, "INV-NOV", "2026-11-05", true).await;
    assert_eq!(allocations(&db, &c_dec).await[0]["po_id"], q16);
    assert_eq!(allocations(&db, &c_nov).await[0]["po_id"], q15);

    // The same under the default policy behaves as today: one matched,
    // one not covered.
    let v3 = vendor(&db.state, &robert, "Acme Default").await;
    let _d15 = period_po(&db, &v3, "P15C", "2026-11-03", "2026-11-30", true).await;
    let _d16 = period_po(&db, &v3, "P16C", "2026-12-01", "2026-12-28", true).await;
    let e_nov = dated_bill(&db, &v3, "INV-NOV", "2026-11-05", true).await;
    let e_dec = dated_bill(&db, &v3, "INV-DEC", "2026-11-25", true).await;
    assert_eq!(allocations(&db, &e_nov).await.len(), 1);
    assert!(allocations(&db, &e_dec).await.is_empty());
    let diag = diagnosis(&db, &e_dec).await;
    assert_eq!(diag["reason"], "not_covered", "{diag}");
    db.drop().await;
}

#[tokio::test]
async fn a_third_bill_for_a_billed_period_waits_with_the_full_po_named() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    po_on(&db).await;
    let robert = person("robert");
    // The second PO becomes active only after both bills exist.
    let v = vendor(&db.state, &robert, "Acme Late Po").await;
    set_rule(&db, &v, "nearest_start").await;
    let p15 = period_po(&db, &v, "P15D", "2026-11-03", "2026-11-30", true).await;
    let p16 = period_po(&db, &v, "P16D", "2026-12-01", "2026-12-28", false).await;

    let b_nov = dated_bill(&db, &v, "INV-NOV", "2026-11-05", true).await;
    let b_dec = dated_bill(&db, &v, "INV-DEC", "2026-11-25", true).await;
    // Before P16 is active, 11/25 belongs to no active period that can
    // take it... it is outside P15's dates entirely, so it waits.
    assert!(allocations(&db, &b_dec).await.is_empty());
    commit(&db.state, &robert, "po.activate", json!({ "po_id": p16 }))
        .await
        .unwrap();
    // Activation re-runs matching for the vendor's open bills.
    assert_eq!(allocations(&db, &b_nov).await[0]["po_id"], p15);
    assert_eq!(allocations(&db, &b_dec).await[0]["po_id"], p16);

    // A third bill for the December period: P16 is fully billed.
    let b_third = dated_bill(&db, &v, "INV-DEC2", "2026-11-26", true).await;
    assert!(allocations(&db, &b_third).await.is_empty());
    let diag = diagnosis(&db, &b_third).await;
    assert_eq!(diag["reason"], "nearest_no_room", "{diag}");
    assert_eq!(diag["po_number"], "P16D");
    assert_eq!(diag["unbilled_cents"], 0);
    db.drop().await;
}

#[tokio::test]
async fn over_period_counts_as_covering_only_under_nearest_start() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    po_on(&db).await;
    let robert = person("robert");

    for (rule, flagged) in [("nearest_start", false), ("invoice_date", true)] {
        let v = vendor(&db.state, &robert, &format!("Cover {rule}")).await;
        commit(
            &db.state,
            &robert,
            "po.policy_set",
            json!({ "vendor_id": v, "over_period": "require_full_cover" }),
        )
        .await
        .unwrap();
        if rule != "invoice_date" {
            set_rule(&db, &v, rule).await;
        }
        let po = period_po(
            &db,
            &v,
            &format!("PX-{rule}"),
            "2026-12-01",
            "2026-12-28",
            true,
        )
        .await;
        // Dated 6 days before the period: inside the lead under
        // nearest_start, outside the period under invoice_date.
        let b = dated_bill(&db, &v, "INV-X", "2026-11-25", false).await;
        confirm(
            &db.state,
            &agent("setup"),
            "po.match_apply",
            json!({ "bill_id": b, "allocations": [{ "po_id": po, "amount_cents": 9_900 }] }),
        )
        .await
        .unwrap();
        let got = commit(
            &db.state,
            &agent("reader"),
            "bill.get",
            json!({ "bill_id": b }),
        )
        .await
        .unwrap();
        let exc = &got["result"]["purchase_orders"]["exception"];
        if flagged {
            assert_eq!(exc["kind"], "over_period", "{rule}: {exc}");
        } else {
            assert!(exc.is_null(), "{rule}: {exc}");
        }
    }
    db.drop().await;
}

#[tokio::test]
async fn the_policy_is_pinned_and_retry_uses_the_pin() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    po_on(&db).await;
    let robert = person("robert");
    let v = vendor(&db.state, &robert, "Pinned Co").await;
    // 11/25 is after P15's period ends and before P16's begins: under
    // invoice_date it matches nothing; under nearest_start it is P16's
    // (6 days before its start, inside the lead).
    period_po(&db, &v, "P15E", "2026-11-03", "2026-11-24", true).await;
    let p16 = period_po(&db, &v, "P16E", "2026-12-01", "2026-12-28", true).await;
    let b1 = dated_bill(&db, &v, "INV-PIN1", "2026-11-25", true).await;
    assert!(allocations(&db, &b1).await.is_empty());

    set_rule(&db, &v, "nearest_start").await;
    // The pinned bill still reads invoice_date, even on retry.
    commit(
        &db.state,
        &agent("setup"),
        "po.match_retry",
        json!({ "bill_id": b1 }),
    )
    .await
    .unwrap();
    assert!(
        allocations(&db, &b1).await.is_empty(),
        "the pin must not move"
    );

    // A bill created after the change matches under nearest_start.
    let b2 = dated_bill(&db, &v, "INV-PIN2", "2026-11-25", true).await;
    let a2 = allocations(&db, &b2).await;
    assert_eq!(a2.len(), 1, "{a2:?}");
    assert_eq!(a2[0]["po_id"], p16);
    db.drop().await;
}

#[tokio::test]
async fn agent_gate_on_policy_set() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    po_on(&db).await;
    let robert = person("robert");
    commit(&db.state, &robert, "person.add",
           json!({ "email": "clerk@example.com", "name": "Clerk", "actor": "clerk", "roles": ["ap_clerk"] })).await.unwrap();
    let v = vendor(&db.state, &robert, "Agent Gate Co").await;

    // With a reason, an agent may set period_rule.
    let set = commit(
        &db.state,
        &agent("claude-ap"),
        "po.policy_set",
        json!({ "vendor_id": v, "period_rule": "nearest_start", "reason": "invoices ahead" }),
    )
    .await
    .unwrap();
    assert_eq!(set["result"]["period_rule"], "nearest_start");
    assert_eq!(set["result"]["version"], 1);
    // The created-by is the agent's name; an event records from/to/reason.
    assert_eq!(set["result"]["updated_by"], "claude-ap");
    let ev = commit(
        &db.state,
        &agent("reader"),
        "event.list",
        json!({ "limit": 100 }),
    )
    .await
    .unwrap();
    let found = ev["result"]["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| {
            e["kind"] == "po.policy_changed" && e["payload"]["to"]["period_rule"] == "nearest_start"
        })
        .expect("policy event");
    assert_eq!(found["payload"]["reason"], "invoices ahead");
    assert_eq!(found["payload"]["from"]["over_period"], "flag_only");

    // Without a reason: refused.
    let e = commit(
        &db.state,
        &agent("claude-ap"),
        "po.policy_set",
        json!({ "vendor_id": v, "period_rule": "invoice_date" }),
    )
    .await
    .unwrap_err();
    assert!(e.to_string().contains("reason"), "{e}");

    // Naming any other policy in the same call: refused, nothing changes.
    let before = commit(
        &db.state,
        &robert,
        "po.policy_get",
        json!({ "vendor_id": v }),
    )
    .await
    .unwrap();
    let e = commit(&db.state, &agent("claude-ap"), "po.policy_set",
                   json!({ "vendor_id": v, "period_rule": "invoice_date", "over_period": "flag_only", "reason": "sneak" })).await.unwrap_err();
    assert!(matches!(e, CommandError::Forbidden(_)), "{e}");
    let after = commit(
        &db.state,
        &robert,
        "po.policy_get",
        json!({ "vendor_id": v }),
    )
    .await
    .unwrap();
    assert_eq!(after["result"]["version"], before["result"]["version"]);
    assert_eq!(after["result"]["period_rule"], "nearest_start");

    // A person without the permission is refused.
    let e = commit(
        &db.state,
        &payvy_server::Actor::person(payvy_store::DEFAULT_ORG, "clerk"),
        "po.policy_set",
        json!({ "vendor_id": v, "period_rule": "invoice_date", "reason": "x" }),
    )
    .await
    .unwrap_err();
    assert!(matches!(e, CommandError::Forbidden(_)), "{e}");

    // Another company sees nothing.
    let other = db.add_org().await;
    let outsider = payvy_server::Actor::administrator(other, "outsider");
    let e = commit(
        &db.state,
        &outsider,
        "po.policy_get",
        json!({ "vendor_id": v }),
    )
    .await
    .unwrap_err();
    assert!(matches!(e, CommandError::NotFound(_)), "{e}");
    db.drop().await;
}

#[tokio::test]
async fn agent_created_version_carries_every_other_policy_over() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    po_on(&db).await;
    let robert = person("robert");
    let v = vendor(&db.state, &robert, "Carry Over Co").await;
    commit(
        &db.state,
        &robert,
        "po.policy_set",
        json!({ "vendor_id": v, "over_period": "require_full_cover", "matching": "plain" }),
    )
    .await
    .unwrap();
    let set = commit(
        &db.state,
        &agent("claude-ap"),
        "po.policy_set",
        json!({ "vendor_id": v, "period_rule": "nearest_start", "reason": "ahead" }),
    )
    .await
    .unwrap();
    assert_eq!(set["result"]["over_period"], "require_full_cover");
    assert_eq!(set["result"]["matching"], "plain");
    assert_eq!(set["result"]["period_rule"], "nearest_start");
    assert_eq!(set["result"]["version"], 2);
    db.drop().await;
}
