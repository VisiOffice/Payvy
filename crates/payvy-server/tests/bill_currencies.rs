//! Bills in other currencies (#215): a EUR bill end to end up to the
//! refusal to pay, mixing refused, JPY minor units, USD unchanged.

mod common;

use common::*;
use payvy_server::commands::CommandError;
use serde_json::json;

async fn eur_bill(
    db: &TestDb,
    who: &payvy_server::Actor,
    vendor_id: &str,
    number: &str,
    minor: i64,
) -> String {
    let b = commit(
        &db.state,
        who,
        "bill.create",
        json!({ "vendor_id": vendor_id, "invoice_number": number, "invoice_date": "2027-01-15",
                "amount_cents": minor, "currency": "EUR" }),
    )
    .await
    .unwrap();
    assert_eq!(b["result"]["bill"]["currency"], "EUR");
    assert_eq!(b["result"]["bill"]["amount_cents"], minor);
    b["result"]["bill"]["id"].as_str().unwrap().to_owned()
}

#[tokio::test]
async fn eur_bill_flows_until_paying_is_refused() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let robert = person("robert");
    let v = vendor(&db.state, &robert, "Berlin Parts GmbH").await;
    // USD approval threshold ($5,000) must not skip approval for a EUR bill.
    set_workflow(
        &db.state,
        &robert,
        Some(&v),
        json!([
            { "id": "controller", "type": "approve", "approvers": ["robert"], "min_amount_cents": 500_000 },
            { "id": "pay", "type": "pay", "release": "auto" }
        ]),
    )
    .await;
    let eur = eur_bill(&db, &agent("claude-ap"), &v, "RE-100", 100).await;
    assert_eq!(status(&db.state, &robert, &eur).await, "awaiting_approval");
    // A USD bill of the same minor amount skips the USD threshold as before
    // and goes straight to its automatic pay step.
    let usd = bill(&db.state, &agent("claude-ap"), &v, "RE-USD", 100).await;
    assert_eq!(status(&db.state, &robert, &usd).await, "ready_to_pay");
    // Approve the EUR bill; it then waits for a person (never auto-pays).
    commit(
        &db.state,
        &robert,
        "bill.approve",
        json!({ "bill_id": eur }),
    )
    .await
    .unwrap();
    let eur_status = status(&db.state, &robert, &eur).await;
    assert_eq!(
        eur_status, "awaiting_release",
        "EUR bill must never be ready_to_pay"
    );
    // Auto-pay refuses clearly.
    let e = commit(
        &db.state,
        &agent("workflow"),
        "bill.auto_pay",
        json!({ "bill_id": eur }),
    )
    .await
    .unwrap_err();
    assert!(
        e.to_string().contains("Paying in EUR is not supported yet"),
        "{e}"
    );
    // Paying together refuses clearly too.
    let eur2 = eur_bill(&db, &agent("claude-ap"), &v, "RE-101", 200).await;
    commit(
        &db.state,
        &robert,
        "bill.approve",
        json!({ "bill_id": eur2 }),
    )
    .await
    .unwrap();
    let e = confirm(
        &db.state,
        &robert,
        "bill.release_together",
        json!({ "bill_ids": [eur, eur2] }),
    )
    .await
    .unwrap_err();
    assert!(
        e.to_string().contains("Paying in EUR is not supported yet"),
        "{e}"
    );
    // Paying outside Payvy and recording it stays possible.
    confirm(
        &db.state,
        &robert,
        "bill.release",
        json!({ "bill_id": eur, "pay_elsewhere": true }),
    )
    .await
    .unwrap();
    confirm(
        &db.state,
        &robert,
        "bill.mark_paid",
        json!({ "bill_id": eur, "paid_on": "2027-01-20", "method": "wire" }),
    )
    .await
    .unwrap();
    let got = commit(&db.state, &robert, "bill.get", json!({ "bill_id": eur }))
        .await
        .unwrap();
    assert_eq!(got["result"]["bill"]["state"], "paid");
    assert_eq!(got["result"]["bill"]["currency"], "EUR");
    db.drop().await;
}

#[tokio::test]
async fn mixing_currencies_is_refused_and_totals_group_by_currency() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let robert = person("robert");
    let v = vendor(&db.state, &robert, "Mixed Vendor").await;
    let usd = bill(&db.state, &agent("claude-ap"), &v, "M-USD", 10_000).await;
    let eur = eur_bill(&db, &agent("claude-ap"), &v, "M-EUR", 10_000).await;

    // Credits only pay down bills in their own currency.
    let credit = commit(
        &db.state,
        &agent("claude-ap"),
        "credit.create",
        json!({ "vendor_id": v, "credit_number": "CM-EUR", "credit_date": "2027-01-10",
                "amount_cents": 5_000, "currency": "EUR" }),
    )
    .await
    .unwrap();
    let credit_id = credit["result"]["credit"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(credit["result"]["credit"]["currency"], "EUR");
    let e = commit(
        &db.state,
        &robert,
        "credit.apply",
        json!({ "credit_id": credit_id, "bill_id": usd, "amount_cents": 1_000 }),
    )
    .await
    .unwrap_err();
    assert!(matches!(e, CommandError::Conflict(_)), "{e}");
    assert!(
        e.to_string().contains("EUR") && e.to_string().contains("USD"),
        "{e}"
    );
    // Same-currency application works.
    commit(
        &db.state,
        &robert,
        "credit.apply",
        json!({ "credit_id": credit_id, "bill_id": eur, "amount_cents": 1_000 }),
    )
    .await
    .unwrap();

    // Totals are grouped, never summed across currencies.
    let listed = commit(
        &db.state,
        &robert,
        "bill.list",
        json!({ "state": "open", "counts": true, "limit": 500 }),
    )
    .await
    .unwrap();
    let total = &listed["result"]["total"];
    let by = listed["result"]["total_by_currency"].as_array().unwrap();
    assert_eq!(by.len(), 2, "totals must group by currency: {total}");
    assert!(
        by.iter()
            .any(|r| r["currency"] == "EUR" && r["total_cents"] == 9_000),
        "EUR payable total must be 9000 after the credit: {total}"
    );
    assert!(
        by.iter()
            .any(|r| r["currency"] == "USD" && r["total_cents"] == 10_000),
        "USD total must stay 10000: {total}"
    );
    db.drop().await;
}

#[tokio::test]
async fn po_matching_only_compares_the_same_currency() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    commit(
        &db.state,
        &person("admin"),
        "po.configure",
        json!({ "enabled": true }),
    )
    .await
    .unwrap();
    let robert = person("robert");
    // robert must exist as a person for PO activation.
    let _ = commit(
        &db.state,
        &person("admin"),
        "person.add",
        json!({ "email": "robert@example.com", "name": "Robert", "actor": "robert" }),
    )
    .await;
    let v = vendor(&db.state, &robert, "PO Vendor").await;
    let po = commit(
        &db.state,
        &agent("claude-ap"),
        "po.create",
        json!({ "vendor_id": v, "po_number": "PO-EUR", "currency": "EUR",
                "owner": "robert", "authorized_cents": 100_000 }),
    )
    .await
    .unwrap();
    assert_eq!(po["result"]["currency"], "EUR");
    let po_id = po["result"]["id"].as_str().unwrap().to_owned();
    commit(&db.state, &robert, "po.activate", json!({ "po_id": po_id }))
        .await
        .unwrap();
    // A USD bill naming the EUR PO does not auto-match and cannot be matched by hand.
    let usd = commit(
        &db.state,
        &agent("claude-ap"),
        "bill.create",
        json!({ "vendor_id": v, "invoice_number": "PO-USD-1", "invoice_date": "2027-01-15",
                "amount_cents": 5_000, "po_number": "PO-EUR" }),
    )
    .await
    .unwrap();
    assert!(
        usd["result"]["auto_matched"].is_null(),
        "USD bill must not match EUR PO: {usd}"
    );
    let usd_id = usd["result"]["bill"]["id"].as_str().unwrap().to_owned();
    let e = confirm(
        &db.state,
        &robert,
        "po.match_apply",
        json!({ "bill_id": usd_id, "allocations": [{ "po_id": po_id, "amount_cents": 5_000 }] }),
    )
    .await
    .unwrap_err();
    assert!(
        e.to_string().contains("EUR") && e.to_string().contains("USD"),
        "{e}"
    );
    // A EUR bill naming it matches.
    let eur = commit(
        &db.state,
        &agent("claude-ap"),
        "bill.create",
        json!({ "vendor_id": v, "invoice_number": "PO-EUR-1", "invoice_date": "2027-01-15",
                "amount_cents": 5_000, "currency": "EUR", "po_number": "PO-EUR" }),
    )
    .await
    .unwrap();
    assert!(
        eur["result"]["auto_matched"].is_object(),
        "EUR bill should match EUR PO: {eur}"
    );
    db.drop().await;
}

#[tokio::test]
async fn eur_release_through_a_bank_is_refused_at_preview() {
    use axum::Json;
    use axum::http::StatusCode;
    use axum::routing::get;
    use payvy_server::Bank;
    use payvy_server::secrets::Sealer;

    let Some(mut db) = TestDb::new().await else {
        return;
    };
    async fn accounts() -> (StatusCode, Json<serde_json::Value>) {
        (
            StatusCode::OK,
            Json(json!({ "accounts": [
                { "id": "acc-1", "name": "Ops Checking", "status": "active", "type": "mercury",
                  "kind": "checking", "availableBalance": 1000.0 }
            ] })),
        )
    }
    async fn recipients() -> (StatusCode, Json<serde_json::Value>) {
        (
            StatusCode::OK,
            Json(json!({ "recipients": [
                { "id": "rcp-1", "name": "Berlin Parts GmbH", "status": "active",
                  "electronicRoutingInfo": { "accountNumber": "000123456789", "routingNumber": "121000248" } }
            ] })),
        )
    }
    async fn recipient() -> (StatusCode, Json<serde_json::Value>) {
        (
            StatusCode::OK,
            Json(
                json!({ "id": "rcp-1", "name": "Berlin Parts GmbH", "status": "active",
                  "electronicRoutingInfo": { "accountNumber": "000123456789", "routingNumber": "121000248" } }),
            ),
        )
    }
    let app = axum::Router::new()
        .route("/accounts", get(accounts))
        .route("/recipients", get(recipients))
        .route("/recipient/{id}", get(recipient));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    db.state = db.state.clone().with_bank(Bank {
        ramp: None,
        sealer: Sealer::from_hex(&"5a".repeat(32)).unwrap(),
        mercury_production: base.clone(),
        mercury_sandbox: base.clone(),
        rho_production: base.clone(),
        rho_sandbox: base,
        airwallex: payvy_server::AirwallexConfig::default(),
        webhook_base: None,
        outbound_ips: vec![],
    });
    let robert = person("robert");
    commit(
        &db.state,
        &robert,
        "bank.connect",
        json!({ "provider": "mercury", "token": "secret-token:mercury_sandbox_good",
                "mode": "request", "environment": "sandbox", "account_id": "acc-1" }),
    )
    .await
    .unwrap();
    let v = vendor(&db.state, &robert, "Berlin Parts GmbH").await;
    set_workflow(
        &db.state,
        &robert,
        Some(&v),
        json!([{ "id": "pay", "type": "pay", "release": "manual" }]),
    )
    .await;
    let proposal = commit(
        &db.state,
        &agent("claude-ap"),
        "vendor.propose_payee",
        json!({ "vendor_id": v, "recipient_id": "rcp-1", "method": "ach" }),
    )
    .await
    .unwrap();
    let proposal_id = proposal["result"]["proposal"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    commit(
        &db.state,
        &robert,
        "vendor.accept_payee",
        json!({ "proposal_id": proposal_id }),
    )
    .await
    .unwrap();
    let eur = eur_bill(&db, &agent("claude-ap"), &v, "BANK-EUR-1", 12_000).await;
    assert_eq!(status(&db.state, &robert, &eur).await, "awaiting_release");
    let e = confirm(
        &db.state,
        &robert,
        "bill.release",
        json!({ "bill_id": eur }),
    )
    .await
    .unwrap_err();
    assert!(
        e.to_string().contains("Paying in EUR is not supported yet"),
        "{e}"
    );
    // Nothing was released or paid.
    assert_eq!(status(&db.state, &robert, &eur).await, "awaiting_release");
    db.drop().await;
}

#[tokio::test]
async fn jpy_amounts_are_whole_minor_units() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let robert = person("robert");
    let v = vendor(&db.state, &robert, "Tokyo Supplies").await;
    let b = commit(
        &db.state,
        &agent("claude-ap"),
        "bill.create",
        json!({ "vendor_id": v, "invoice_number": "JP-1", "invoice_date": "2027-01-15",
                "amount_cents": 5000, "currency": "JPY",
                "lines": [{ "description": "Parts", "amount_cents": 5000 }] }),
    )
    .await
    .unwrap();
    assert_eq!(b["result"]["bill"]["currency"], "JPY");
    assert_eq!(b["result"]["bill"]["amount_cents"], 5000);
    // Reader conversion: JPY has exponent 0, KWD exponent 3, EUR exponent 2.
    assert_eq!(
        payvy_domain::extraction::parse_money_for("JPY", "5,000"),
        Ok(5000)
    );
    assert!(payvy_domain::extraction::parse_money_for("JPY", "5000.50").is_err());
    assert_eq!(
        payvy_domain::extraction::parse_money_for("KWD", "1.234"),
        Ok(1234)
    );
    assert_eq!(
        payvy_domain::extraction::parse_money_for("EUR", "12.34"),
        Ok(1234)
    );
    assert_eq!(
        payvy_domain::currency::format_money(5000, "JPY"),
        "JPY 5,000"
    );
    // Unknown currency is refused at bill.create.
    let e = commit(
        &db.state,
        &agent("claude-ap"),
        "bill.create",
        json!({ "vendor_id": v, "invoice_number": "XX-1", "invoice_date": "2027-01-15",
                "amount_cents": 100, "currency": "XXX" }),
    )
    .await
    .unwrap_err();
    assert!(matches!(e, CommandError::Invalid(_)), "{e}");
    db.drop().await;
}

#[tokio::test]
async fn reader_keeps_the_invoices_currency() {
    let Some(db) = TestDb::new().await else {
        return;
    };
    let robert = person("robert");
    let v = vendor(&db.state, &robert, "Lyon Office SARL").await;
    // Domain reading: a EUR invoice reads ready and suggests a EUR bill.
    let read: payvy_domain::extraction::Read = serde_json::from_value(json!({
        "kind": "invoice", "vendor_name": "Lyon Office SARL", "invoice_number": "FR-9",
        "invoice_date": "2027-01-10", "due_date": "2027-02-09", "currency": "EUR",
        "total": "120.00", "subtotal": "100.00", "tax": "20.00",
        "lines": [{ "description": "Rent", "amount": "100.00" }]
    }))
    .unwrap();
    let (draft, checks) = payvy_domain::extraction::interpret(&read, &[1]);
    assert_eq!(draft.currency.as_deref(), Some("EUR"));
    assert_eq!(draft.total_cents, Some(12_000));
    assert!(
        checks.iter().all(|c| c.ok),
        "EUR reading should pass its checks: {checks:?}"
    );
    // A JPY reading: the total is whole yen, not yen x 100.
    let read_jp: payvy_domain::extraction::Read = serde_json::from_value(json!({
        "kind": "invoice", "vendor_name": "Tokyo Supplies", "invoice_number": "JP-9",
        "invoice_date": "2027-01-10", "currency": "JPY", "total": "5000",
        "lines": [{ "description": "Parts", "amount": "5000" }]
    }))
    .unwrap();
    let (draft_jp, _) = payvy_domain::extraction::interpret(&read_jp, &[1]);
    assert_eq!(draft_jp.total_cents, Some(5000));
    let _ = v;
    let _ = robert;
    db.drop().await;
}
