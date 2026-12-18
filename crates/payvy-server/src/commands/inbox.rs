//! What is waiting on a person: bills to approve or release, and payee and
//! workflow proposals to accept. One call for the web app's inbox and for an
//! agent asking what to nudge people about. Bills waiting on the caller that
//! the approval rules keep them from approving come back with action `look`
//! and an `approval` saying who else can; they aren't in `count`.

use std::collections::HashMap;

use payvy_store as store;
use serde_json::{Value, json};
use uuid::Uuid;

use super::{CommandError, Cx, bills};

pub async fn get(cx: &mut Cx<'_>) -> Result<Value, CommandError> {
    let (requests, requests_sent_back) = super::requests::waiting_on_me(cx).await?;
    let request_count = requests.len() + requests_sent_back.len();
    // A Vendor owner alone sees only their requests: no bills, payees or
    // workflows, which are the company's business.
    if !super::requests::company_wide(cx) {
        return Ok(json!({
            "bills": [], "payee_changes": [], "workflow_proposals": [],
            "rule_proposals": [], "pay_by_notices": [],
            "request_workflow_proposals": [],
            "uncharged_bills":[],"site_notices":[],"funding_withdrawn": [],
            "stale_nacha_batches": [], "bank_notices": [], "ledger_notices": [], "directory_notices": [], "portal_payment_details": [],
            "vendor_payee_changes": [],
            "requests": requests, "requests_sent_back": requests_sent_back,
            "count": request_count,
        }));
    }
    let bills: Vec<Value> = bills::inbox_rows(cx)
        .await?
        .into_iter()
        .map(|mut b| {
            // A bill the approval rules keep you from approving waits on
            // someone else: shown, with who, but not counted as yours.
            let action = match b["progress"]["status"].as_str() {
                Some("awaiting_approval") if b["approval"]["can_approve"] == false => "look",
                Some("awaiting_approval") => "approve",
                Some("awaiting_release") if b["can_release"] == false => "look",
                Some("awaiting_release") => "release",
                _ => "look",
            };
            b["action"] = json!(action);
            b
        })
        .collect();
    let yours = bills.iter().filter(|b| b["action"] != "look").count();

    let mut names: HashMap<Uuid, String> = HashMap::new();
    let mut name_of = async |tx: &mut store::Tx, id: Uuid| -> Result<String, CommandError> {
        if let Some(n) = names.get(&id) {
            return Ok(n.clone());
        }
        let n = store::get_vendor(tx, id)
            .await?
            .map(|v| v.name)
            .unwrap_or_default();
        names.insert(id, n.clone());
        Ok(n)
    };

    // Several paying banks may be live (#242): each proposal is for its
    // own bank, and replaces only that bank's payee.
    let paying = store::live_paying_connections(&mut cx.tx).await?;
    let mut payees = Vec::new();
    let open_payees = if cx.can("vendor.accept_payee") {
        store::open_payee_proposals(&mut cx.tx).await?
    } else {
        vec![]
    };
    let accepters = if open_payees.is_empty() {
        vec![]
    } else {
        super::bank::payee_accepters(cx).await?
    };
    for p in open_payees {
        let vendor_name = name_of(&mut cx.tx, p.vendor_id).await?;
        let current = store::active_payee_on(&mut cx.tx, p.vendor_id, p.connection_id).await?;
        let bank = paying.iter().find(|c| c.id == p.connection_id);
        let mut proposal = super::bank::payee_view(cx, &p, &accepters);
        proposal["change_notice_to"] = json!(super::portal_payee::notice_recipients(cx, &p).await?);
        payees.push(
            json!({ "proposal": proposal, "vendor_name": vendor_name, "current": current,
                "is_current_connection": bank.is_some(),
                "current_is_current_connection": current.is_some() && bank.is_some(),
                "bank": bank.map(|c| json!({ "connection_id": c.id, "account_name": c.account_name,
                                             "provider": c.provider, "is_default": c.is_default })),
            }),
        );
    }
    let actionable_payees = payees
        .iter()
        .filter(|p| p["proposal"]["can_accept"] == true)
        .count();

    let mut workflows = Vec::new();
    for w in if cx.can("workflow.accept") {
        store::open_workflow_proposals(&mut cx.tx).await?
    } else {
        vec![]
    } {
        let vendor_name = match w.vendor_id {
            Some(id) => Some(name_of(&mut cx.tx, id).await?),
            None => None,
        };
        let current = store::active_workflow(&mut cx.tx, w.vendor_id).await?;
        workflows.push(json!({
            "proposal": w, "vendor_name": vendor_name,
            "current": current.map(|c| c.workflow),
        }));
    }

    let mut request_workflow_proposals = Vec::new();
    if cx.can("request_workflow.accept") {
        for proposal in store::requests::open_proposals(&mut cx.tx).await? {
            let current = match proposal.family_id {
                Some(family) => store::requests::active_workflow(&mut cx.tx, family).await?,
                None => None,
            };
            request_workflow_proposals.push(json!({
                "proposal": super::requests::proposal_view(&proposal),
                "current": current.map(|w| super::requests::workflow_view(&w)),
            }));
        }
    }

    // Funding withdrawn after release: a notice with no action, for
    // people who can release, on bills released and not yet paid.
    let mut funding_withdrawn = Vec::new();
    if cx.can("bill.release") {
        for bill in store::released_unpaid_bills(&mut cx.tx).await? {
            if let Some(funding) =
                super::purchase_orders::funding_withdrawn_notice(cx, &bill).await?
            {
                let vendor_name = name_of(&mut cx.tx, bill.vendor_id).await?;
                funding_withdrawn.push(json!({
                    "bill_id": bill.id, "vendor_id": bill.vendor_id,
                    "vendor_name": vendor_name,
                    "invoice_number": bill.invoice_number,
                    "amount_cents": bill.amount_cents,
                    "released_at": bill.released_at,
                    "reason": funding.withdrawal_reason,
                    "unfunded_pos": funding.po_funded.iter()
                        .filter(|(_, _, f, _)| !f)
                        .map(|(id, n, _, state)| json!({ "po_id": id, "po_number": n, "funding_state": state }))
                        .collect::<Vec<_>>(),
                }));
            }
        }
    }

    // Exported NACHA batches whose effective date passed more than 5 days ago
    // and still have unsettled payments: nudge payment releasers to mark paid
    // or cancel them.
    let mut stale_nacha_batches = Vec::new();
    if cx.can("nacha.batch_mark_paid") {
        let today_et = super::nacha::us_eastern(cx.now).0;
        let cutoff = today_et - chrono::Duration::days(5);
        for batch in store::nacha::stale_batches(&mut cx.tx, cutoff).await? {
            stale_nacha_batches.push(super::nacha::batch_summary(
                &batch,
                payvy_domain::nacha::BatchStatus::Exported,
            ));
        }
    }

    // Airwallex payments a person should look at: no clear answer for a
    // day (Payvy won't create them again), or a wallet that can't fund one.
    let bank_notices = if cx.can("bill.release") {
        super::airwallex::notices(cx).await?
    } else {
        Vec::new()
    };

    // Ledger duplicate-invoice / DocNumber collisions surfaced clearly so a
    // person can reconcile them in the books instead of seeing a generic error.
    let ledger_notices = if cx.can("ledger.post_bill") {
        super::ledger::duplicate_invoice_notices(cx).await?
    } else {
        Vec::new()
    };

    // Active organisation directory alerts (last-Admin removal blocked, or
    // reconciliation safety guard tripped) surfaced to Admins.
    let directory_notices = if cx.can("suite.get") {
        super::suite::directory_notices_for_inbox(cx).await?
    } else {
        Vec::new()
    };

    let uncharged_bills = if cx.can("bill.release") {
        store::cards::funding::overdue(&mut cx.tx, cx.org, cx.now).await?
    } else {
        Vec::new()
    };
    let site_notices = super::sites::waiting(cx).await?;
    let portal_payment_details = super::portal_payee::waiting(cx).await?;
    let vendor_payee_changes = super::portal_payee::changes_to_see(cx).await?;
    let rule_proposals = super::rules::open_proposals_for_inbox(cx).await?;
    let pay_by_notices = super::rules::pay_by_notices(cx).await?;
    Ok(
        json!({"uncharged_bills":uncharged_bills,"site_notices":site_notices,
            "bills": bills,
            "payee_changes": payees,
            "workflow_proposals": workflows,
            "rule_proposals": rule_proposals,
            "pay_by_notices": pay_by_notices,
            "request_workflow_proposals": request_workflow_proposals,
            "funding_withdrawn": funding_withdrawn,
            "stale_nacha_batches": stale_nacha_batches,
            "bank_notices": bank_notices,
            "ledger_notices": ledger_notices,
            "directory_notices": directory_notices,
            "portal_payment_details": portal_payment_details,
            "vendor_payee_changes": vendor_payee_changes,
            "requests": requests,
            "requests_sent_back": requests_sent_back,
            "count": yours + actionable_payees + workflows.len() + rule_proposals.len() + pay_by_notices.len()
                + request_workflow_proposals.len() + funding_withdrawn.len()
                + stale_nacha_batches.len() + bank_notices.len() + ledger_notices.len() + directory_notices.len() + uncharged_bills.len() + site_notices.len() + portal_payment_details.len() + vendor_payee_changes.len() + request_count,
        }),
    )
}
