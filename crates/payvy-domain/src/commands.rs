//! The command registry. Every action in Payvy is one of these commands, and
//! the web app, REST API and MCP server are all callers of it. Nothing is
//! UI-only, and nothing writes around it.

use crate::permissions::Permission;
use serde::Serialize;

/// How much ceremony a command needs before it runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RiskTier {
    /// Runs freely.
    Read,
    /// Runs and is logged.
    Routine,
    /// Money and irreversible actions: `preview` returns the exact effect and
    /// a token bound to it; `commit` must quote that token.
    Confirmed,
}

#[derive(Debug, Clone, Copy, Serialize)]
pub struct CommandSpec {
    pub name: &'static str,
    pub summary: &'static str,
    pub tier: RiskTier,
    /// Only a person may run it: agents can prepare the ground (propose a
    /// workflow, gather an approval packet) but not sign off.
    pub person_only: bool,
    pub permission: Permission,
    /// JSON Schema for the input, served as-is to MCP clients.
    pub input_schema: &'static str,
}

/// One workflow step, as JSON Schema. Kept in step with `workflow::StepKind`
/// by a test.
macro_rules! step_schema {
    () => {
        r#"{"type":"object","required":["id","type"],"properties":{"id":{"type":"string","description":"Stable step id, a-z 0-9 _ -"},"type":{"type":"string","enum":["approve","hold","wait_for","pay"]},"approvers":{"type":"array","items":{"type":"string"},"description":"approve: people who may sign off; empty means anyone"},"require":{"type":"string","enum":["any","all"],"description":"approve: one approver or every one"},"min_amount_cents":{"type":"integer","minimum":0,"description":"approve: bills under this skip the step"},"days":{"type":"integer","minimum":1,"maximum":365,"description":"hold: days to wait after the previous step"},"signal":{"type":"string","description":"wait_for: the signal key, e.g. customer_funded"},"label":{"type":"string","description":"wait_for: what the signal means, for people"},"release":{"type":"string","enum":["manual","auto"],"description":"pay: wait for a person to release, or pay as soon as the bill gets here"},"by":{"type":"array","items":{"type":"string"},"description":"pay (manual): who may release; empty means anyone"}}}"#
    };
}

pub const COMMANDS: &[CommandSpec] = &[
    CommandSpec {
        name: "invoice_review.settings",
        summary: "Read whether new document line reviews are enabled.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":[],"properties":{}}"#,
    },
    CommandSpec {
        name: "invoice_review.configure",
        summary: "Enable line review for new documents. Turning it off retains validation on previously reviewed documents.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Admin,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["enabled"],"properties":{"enabled":{"type":"boolean"},"extraction_v2_enabled":{"type":"boolean","description":"Opt in to richer extraction with source checks. Requires line review enabled. Off by default."}}}"#,
    },
    CommandSpec {
        name: "document.review_get",
        summary: "Read review revisions, immutable extraction seed and validation, independent of vendor matching.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["document_id"],"properties":{"document_id":{"type":"string","format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "document.review_save",
        summary: "Save an incomplete or complete invoice review. Preserve source rows; exclude with a reason. Request IDs replay identical writes; stale versions conflict. Edits invalidate summary acceptance.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Prepare,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["document_id","extraction_id","expected_version","arrangement_version","request_id","payload"],"properties":{"document_id":{"type":"string","format":"uuid"},"extraction_id":{"type":["string","null"],"format":"uuid"},"expected_version":{"type":"integer","minimum":0},"arrangement_version":{"type":"integer","minimum":0},"request_id":{"type":"string","format":"uuid"},"payload":{"type":"object","additionalProperties":false,"required":["vendor_id","invoice_number","invoice_date","due_date","total","currency","memo","rows","tax","tax_basis","source_checked"],"properties":{"vendor_id":{"type":["string","null"]},"invoice_number":{"type":"string"},"invoice_date":{"type":["string","null"]},"due_date":{"type":["string","null"]},"total":{"type":"string"},"currency":{"type":"string"},"memo":{"type":"string"},"tax":{"type":"string"},"tax_basis":{"type":"string","enum":["included","additional","unknown"]},"source_checked":{"type":"boolean"},"rows":{"type":"array","maxItems":1000,"items":{"type":"object","additionalProperties":false,"required":["id","description","amount","source_index","excluded_reason"],"properties":{"id":{"type":"string"},"description":{"type":"string"},"amount":{"type":"string"},"source_index":{"type":["integer","null"],"minimum":0},"excluded_reason":{"type":["string","null"]},"details":{"type":["object","null"],"additionalProperties":false,"properties":{"quantity":{"type":["string","null"]},"unit":{"type":["string","null"]},"unit_price":{"type":["string","null"]},"tax_amount":{"type":["string","null"]},"tax_rate":{"type":["string","null"]},"item_code":{"type":["string","null"]},"service_start":{"type":["string","null"]},"service_end":{"type":["string","null"]},"states":{"type":"object","additionalProperties":false,"properties":{"description":{"type":"string","enum":["present","absent","unreadable","conflicting"]},"amount":{"type":"string","enum":["present","absent","unreadable","conflicting"]},"quantity":{"type":"string","enum":["present","absent","unreadable","conflicting"]},"unit":{"type":"string","enum":["present","absent","unreadable","conflicting"]},"unit_price":{"type":"string","enum":["present","absent","unreadable","conflicting"]},"tax_amount":{"type":"string","enum":["present","absent","unreadable","conflicting"]},"tax_rate":{"type":"string","enum":["present","absent","unreadable","conflicting"]},"item_code":{"type":"string","enum":["present","absent","unreadable","conflicting"]},"service_start":{"type":"string","enum":["present","absent","unreadable","conflicting"]},"service_end":{"type":"string","enum":["present","absent","unreadable","conflicting"]}}},"evidence":{"type":"array","maxItems":30,"items":{"type":"object","additionalProperties":false,"required":["field","page","quote"],"properties":{"field":{"type":"string","enum":["description","amount","quantity","unit","unit_price","tax_amount","tax_rate","item_code","service_start","service_end"]},"page":{"type":"integer","minimum":1},"quote":{"type":"string","maxLength":2000}}}}}},"source_resolution":{"type":["string","null"]},"quantity_resolution":{"type":["string","null"]}}}},"coverage_resolution":{"type":["string","null"]}}}}}"#,
    },
    CommandSpec {
        name: "document.review_preview",
        summary: "Validate review fields without saving, reserving or approving anything.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Prepare,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["document_id","extraction_id","expected_version","arrangement_version","request_id","payload"],"properties":{"document_id":{"type":"string","format":"uuid"},"extraction_id":{"type":["string","null"],"format":"uuid"},"expected_version":{"type":"integer","minimum":0},"arrangement_version":{"type":"integer","minimum":0},"request_id":{"type":"string","format":"uuid"},"payload":{"type":"object","additionalProperties":false,"required":["vendor_id","invoice_number","invoice_date","due_date","total","currency","memo","rows","tax","tax_basis","source_checked"],"properties":{"vendor_id":{"type":["string","null"]},"invoice_number":{"type":"string"},"invoice_date":{"type":["string","null"]},"due_date":{"type":["string","null"]},"total":{"type":"string"},"currency":{"type":"string"},"memo":{"type":"string"},"tax":{"type":"string"},"tax_basis":{"type":"string","enum":["included","additional","unknown"]},"source_checked":{"type":"boolean"},"rows":{"type":"array","maxItems":1000,"items":{"type":"object","additionalProperties":false,"required":["id","description","amount","source_index","excluded_reason"],"properties":{"id":{"type":"string"},"description":{"type":"string"},"amount":{"type":"string"},"source_index":{"type":["integer","null"],"minimum":0},"excluded_reason":{"type":["string","null"]},"details":{"type":["object","null"],"additionalProperties":false,"properties":{"quantity":{"type":["string","null"]},"unit":{"type":["string","null"]},"unit_price":{"type":["string","null"]},"tax_amount":{"type":["string","null"]},"tax_rate":{"type":["string","null"]},"item_code":{"type":["string","null"]},"service_start":{"type":["string","null"]},"service_end":{"type":["string","null"]},"states":{"type":"object","additionalProperties":false,"properties":{"description":{"type":"string","enum":["present","absent","unreadable","conflicting"]},"amount":{"type":"string","enum":["present","absent","unreadable","conflicting"]},"quantity":{"type":"string","enum":["present","absent","unreadable","conflicting"]},"unit":{"type":"string","enum":["present","absent","unreadable","conflicting"]},"unit_price":{"type":"string","enum":["present","absent","unreadable","conflicting"]},"tax_amount":{"type":"string","enum":["present","absent","unreadable","conflicting"]},"tax_rate":{"type":"string","enum":["present","absent","unreadable","conflicting"]},"item_code":{"type":"string","enum":["present","absent","unreadable","conflicting"]},"service_start":{"type":"string","enum":["present","absent","unreadable","conflicting"]},"service_end":{"type":"string","enum":["present","absent","unreadable","conflicting"]}}},"evidence":{"type":"array","maxItems":30,"items":{"type":"object","additionalProperties":false,"required":["field","page","quote"],"properties":{"field":{"type":"string","enum":["description","amount","quantity","unit","unit_price","tax_amount","tax_rate","item_code","service_start","service_end"]},"page":{"type":"integer","minimum":1},"quote":{"type":"string","maxLength":2000}}}}}},"source_resolution":{"type":["string","null"]},"quantity_resolution":{"type":["string","null"]}}}},"coverage_resolution":{"type":["string","null"]}}}}}"#,
    },
    CommandSpec {
        name: "document.review_accept_summary",
        summary: "Accept a summary-only bill from the saved review with a reason. Preserves all rows in history; requires reviewed headers and source. Never approves or releases payment.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Prepare,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["document_id","expected_version","arrangement_version","request_id","reason"],"properties":{"document_id":{"type":"string","format":"uuid"},"expected_version":{"type":"integer"},"arrangement_version":{"type":"integer"},"request_id":{"type":"string","format":"uuid"},"reason":{"type":"string","minLength":1,"maxLength":1000}}}"#,
    },
    CommandSpec {
        name: "notification.settings",
        summary: "Notification settings and whether a real email sender is configured.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","properties":{}}"#,
    },
    CommandSpec {
        name: "notification.configure",
        summary: "Enable workflow email notices for currently actionable bills. Approval reminders start after 48 hours, daily thereafter, at most three.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Admin,
        input_schema: r#"{"type":"object","required":["enabled","reminders"],"properties":{"enabled":{"type":"boolean"},"reminders":{"type":"boolean"}}}"#,
    },
    CommandSpec {
        name: "notification.list",
        summary: "Delivery history for one bill. Sent means accepted by the provider, not confirmed delivery.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","required":["bill_id"],"properties":{"bill_id":{"type":"string","format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "remittance.settings",
        summary: "Whether remittance emails to vendors are on for the company, the optional reply-to address, and whether a real email sender is configured. Off by default.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","properties":{}}"#,
    },
    CommandSpec {
        name: "remittance.configure",
        summary: "Turn remittance emails to vendors on or off for the company, and set or clear the reply-to address a vendor's reply reaches. Takes effect for payments recorded paid from now on; a payment already paid is never emailed about later.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Admin,
        input_schema: r#"{"type":"object","required":["enabled"],"properties":{"enabled":{"type":"boolean"},"reply_to":{"type":["string","null"],"description":"The address a vendor's reply reaches; null clears it"}}}"#,
    },
    CommandSpec {
        name: "remittance.list",
        summary: "Remittance delivery history for one bill: queued, sent, not sent with its reason (company off, vendor off, no address, a person choosing not to send), and when the payment later failed or was returned.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","required":["bill_id"],"properties":{"bill_id":{"type":"string","format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "remittance.deliver",
        summary: "Deliver a queued remittance after rechecking the company switch, the vendor override, the remittance address and that the payment is still paid. No arbitrary recipient or content. Uncertain delivery is never automatically retried.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Admin,
        input_schema: r#"{"type":"object","required":["remittance_id"],"properties":{"remittance_id":{"type":"string","format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "vendor.set_remittance_email",
        summary: "Set where a vendor's remittance emails go. Only a person sets it: the vendor's ordinary email can be written by agents and extraction, so it is never used automatically. The event records old and new.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Pay,
        input_schema: r#"{"type":"object","required":["vendor_id","email"],"properties":{"vendor_id":{"type":"string","format":"uuid"},"email":{"type":"string","format":"email"}}}"#,
    },
    CommandSpec {
        name: "vendor.clear_remittance_email",
        summary: "Clear a vendor's remittance address: no remittance emails go to it until a person sets one again.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Pay,
        input_schema: r#"{"type":"object","required":["vendor_id"],"properties":{"vendor_id":{"type":"string","format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "vendor.set_remittance_mode",
        summary: "Whether a vendor's remittances follow the company setting (default), are always sent, or are never sent, whatever the company setting says.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Pay,
        input_schema: r#"{"type":"object","required":["vendor_id","mode"],"properties":{"vendor_id":{"type":"string","format":"uuid"},"mode":{"type":"string","enum":["follow","always","never"]}}}"#,
    },
    CommandSpec {
        name: "notification.queue",
        summary: "Queue only due notifications for eligible people on the current pinned workflow step. Company opt-in required; deduplicated.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Admin,
        input_schema: r#"{"type":"object","required":["bill_id"],"properties":{"bill_id":{"type":"string","format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "notification.deliver",
        summary: "Deliver a queued workflow notification after rechecking eligibility. No arbitrary recipient or content. Uncertain delivery is never automatically retried.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Admin,
        input_schema: r#"{"type":"object","required":["notification_id"],"properties":{"notification_id":{"type":"string","format":"uuid"}}}"#,
    },
    // ── Vendors ─────────────────────────────────────────────────────────────
    CommandSpec {
        name: "vendor.create",
        summary: "Create a vendor.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Prepare,
        input_schema: r#"{"type":"object","required":["name"],"properties":{"name":{"type":"string"},"email":{"type":"string","format":"email"},"terms_days":{"type":"integer","minimum":0,"maximum":365,"description":"Payment terms, e.g. 30 for net 30"}}}"#,
    },
    CommandSpec {
        name: "vendor.link_external",
        summary: "Link a vendor to its id in another system, once per source. The same link again changes nothing. A different id for this vendor, or this id already on another vendor, is refused. An admin does this once, by hand.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Admin,
        input_schema: r#"{"type":"object","required":["vendor_id","source","external_id"],"properties":{"vendor_id":{"type":"string","format":"uuid"},"source":{"type":"string"},"external_id":{"type":"string"}}}"#,
    },
    CommandSpec {
        name: "vendor.update",
        summary: "Change a vendor's name, email or payment terms. Send null to clear email or terms; leave a field out to keep it. Only a person can change name or email, since they decide which invoices match the vendor and where payment-detail invitations go.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Prepare,
        input_schema: r#"{"type":"object","required":["vendor_id"],"properties":{"vendor_id":{"type":"string","format":"uuid"},"name":{"type":"string"},"email":{"type":["string","null"],"format":"email"},"terms_days":{"type":["integer","null"],"minimum":0,"maximum":365,"description":"Payment terms, e.g. 30 for net 30"},"owner_actor":{"type":["string","null"],"description":"Who owns the relationship; a Vendor owner sees only vendors they own. Null clears it. Only a person can change it."}}}"#,
    },
    CommandSpec {
        name: "vendor.page_rule_add",
        summary: "Add a rule to automatically hide pages of a given kind (statement, remittance, terms or cover — never invoice or other) on incoming files matched to this vendor. Person-only. Refused if an active rule for the same kind already exists.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Prepare,
        input_schema: r#"{"type":"object","required":["vendor_id","page_kind"],"properties":{"vendor_id":{"type":"string","format":"uuid"},"page_kind":{"type":"string","enum":["statement","remittance","terms","cover"]}}}"#,
    },
    CommandSpec {
        name: "vendor.page_rule_retire",
        summary: "Retire an active vendor page rule so future readings stop hiding that kind of page for the vendor. Person-only. Already-hidden pages on existing documents stay as they are.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Prepare,
        input_schema: r#"{"type":"object","required":["rule_id"],"properties":{"rule_id":{"type":"string","format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "vendor.list",
        summary: "List vendors with their open bill count and amount, whether each has its own workflow (else it follows the organization default), and how many workflow proposals wait for a person.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Request,
        input_schema: r#"{"type":"object","properties":{}}"#,
    },
    CommandSpec {
        name: "vendor.get",
        summary: "A vendor with its account numbers, the workflow its bills follow and any open workflow proposals.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Request,
        input_schema: r#"{"type":"object","required":["vendor_id"],"properties":{"vendor_id":{"type":"string","format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "vendor.payments",
        summary: "What has been paid to a vendor, newest first: payments sent through the bank, charges on its cards on file, and bills recorded as paid another way. Each names the bill it paid, if any.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","required":["vendor_id"],"properties":{"vendor_id":{"type":"string","format":"uuid"},"limit":{"type":"integer","minimum":1,"maximum":500}}}"#,
    },
    CommandSpec {
        name: "vendor.add_account",
        summary: "Record an account number this vendor uses for you, optionally tied to a location (a job site, a store). Invoices quoting it are matched to this vendor and location.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Prepare,
        input_schema: r#"{"type":"object","required":["vendor_id","account_number"],"properties":{"vendor_id":{"type":"string","format":"uuid"},"account_number":{"type":"string"},"location":{"type":"string","description":"e.g. 1420 Elm St site"}}}"#,
    },
    CommandSpec {
        name: "vendor.remove_account",
        summary: "Remove an account number from a vendor, e.g. one recorded by mistake. Invoices quoting it no longer match this vendor by it.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Prepare,
        input_schema: r#"{"type":"object","required":["vendor_id","account_id"],"properties":{"vendor_id":{"type":"string","format":"uuid"},"account_id":{"type":"string","format":"uuid","description":"The account's id from vendor.get"}}}"#,
    },
    CommandSpec {
        name: "vendor.invite_payee",
        summary: "Ask Mercury to email this vendor an invitation to supply payment details. Only a person may send it. Preview sends nothing. Completion proposes a payee; a person must still accept it. Uncertain delivery is never automatically retried.",
        tier: RiskTier::Confirmed,
        person_only: true,
        permission: Permission::Pay,
        input_schema: r#"{"type":"object","required":["vendor_id","email","method"],"properties":{"vendor_id":{"type":"string","format":"uuid"},"email":{"type":"string","format":"email"},"method":{"type":"string","enum":["ach","check","domestic_wire","real_time_payment"]}}}"#,
    },
    CommandSpec {
        name: "vendor.refresh_payee_invite",
        summary: "Check a Mercury invitation. Once completed, propose its recipient for the vendor without accepting it. Payvy also checks open invitations itself every few minutes. If delivery was uncertain, a person can recover it by supplying the invitation ID from Mercury; the email and method must match.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Pay,
        input_schema: r#"{"type":"object","required":["invite_id"],"properties":{"invite_id":{"type":"string","format":"uuid"},"mercury_invite_id":{"type":"string","description":"Only for recovering an invitation whose delivery was uncertain"}}}"#,
    },
    CommandSpec {
        name: "vendor.propose_payee",
        summary: "Propose who this vendor's bills are paid to: a recipient already set up in the connected bank (see bank.recipients) and a method. The account's last four digits are shown for checking. Nothing changes until a person accepts it with vendor.accept_payee. Use this when a vendor's bank details change.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Prepare,
        input_schema: r#"{"type":"object","required":["vendor_id","recipient_id","method"],"properties":{"vendor_id":{"type":"string","format":"uuid"},"recipient_id":{"type":"string","description":"The recipient's id in the bank"},"method":{"type":"string","enum":["ach","check","domestic_wire","real_time_payment"]},"reason":{"type":"string","description":"Why, for the person reviewing it, e.g. where the new details came from"},"connection_id":{"type":"string","format":"uuid"},"instrument_id":{"type":"string","format":"uuid"},"instrument_fingerprint":{"type":"string"}}}"#,
    },
    CommandSpec {
        name: "vendor.create_recipient",
        summary: "Create this vendor as a recipient in the connected Mercury account from bank details a person has, and propose it as the vendor's payee (a person still accepts it). Only a person may run it. Preview shows the last four and sends nothing. The numbers go to Mercury and are never stored. Prefer vendor.invite_payee, which keeps the numbers out of Payvy entirely. An unclear answer is never retried: check Mercury's recipients first.",
        tier: RiskTier::Confirmed,
        person_only: true,
        permission: Permission::Pay,
        input_schema: r#"{"type":"object","required":["vendor_id","method","address"],"properties":{"vendor_id":{"type":"string","format":"uuid"},"method":{"type":"string","enum":["ach","check","domestic_wire","real_time_payment"]},"name":{"type":"string","description":"Defaults to the vendor's name"},"email":{"type":"string","format":"email","description":"Defaults to the vendor's email"},"account_number":{"type":"string","description":"Not for check"},"routing_number":{"type":"string","description":"9-digit ABA routing number; not for check"},"account_type":{"type":"string","enum":["business_checking","business_savings","personal_checking","personal_savings"],"description":"ACH only; default business_checking"},"address":{"type":"object","required":["address1","city","region","postal_code"],"description":"The vendor's legal address (the mailing address for a check)","properties":{"address1":{"type":"string"},"address2":{"type":"string"},"city":{"type":"string"},"region":{"type":"string","description":"State, e.g. AZ"},"postal_code":{"type":"string"},"country":{"type":"string","description":"ISO 3166 alpha-2; default US"}}}}}"#,
    },
    CommandSpec {
        name: "nacha.recipient_create",
        summary: "Store encrypted ACH bank details for a vendor under the live NACHA connection as an immutable recipient and propose it as the vendor's payee for two-person acceptance. Only a person with Pay permission may run it; requires PAYVY_NACHA_KEY. Account numbers are strictly validated (never stripped), sealed before storage, and never returned in a result, event, error or log.",
        tier: RiskTier::Confirmed,
        person_only: true,
        permission: Permission::Pay,
        input_schema: r#"{"type":"object","required":["vendor_id","routing_number","account_number","account_type"],"properties":{"vendor_id":{"type":"string","format":"uuid"},"beneficiary_name":{"type":"string","description":"ASCII name shown on the ACH entry (max 22 chars; defaults to vendor name)"},"routing_number":{"type":"string","description":"Exact 9-digit ABA routing number"},"account_number":{"type":"string","description":"Exact 4 to 17 letters, digits or hyphens (no spaces)"},"account_type":{"type":"string","enum":["checking","savings"]},"sec_code":{"type":"string","enum":["CCD","PPD"],"description":"Defaults to the NACHA connection's default_sec_code"}}}"#,
    },
    CommandSpec {
        name: "vendor.accept_payee",
        summary: "Accept a payee proposal: this vendor's bills are paid to it from now on. Check the destination with the vendor first; changed bank details are the most common way AP fraud happens.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Pay,
        input_schema: r#"{"type":"object","required":["proposal_id"],"properties":{"proposal_id":{"type":"string","format":"uuid"},"reason":{"type":"string"}}}"#,
    },
    CommandSpec {
        name: "vendor.decline_payee",
        summary: "Decline a payee proposal.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Pay,
        input_schema: r#"{"type":"object","required":["proposal_id"],"properties":{"proposal_id":{"type":"string","format":"uuid"},"reason":{"type":"string"}}}"#,
    },
    // ── Workflows ───────────────────────────────────────────────────────────
    CommandSpec {
        name: "workflow.get",
        summary: "The workflow a vendor's bills follow (or, without vendor_id, the organization default): its steps, a Mermaid chart, where it comes from, and open proposals.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","properties":{"vendor_id":{"type":"string","format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "workflow.propose",
        summary: "Propose a workflow for a vendor, or without vendor_id for the organization default. Nothing changes until a person accepts it with workflow.accept. Steps run in order and the last is the only pay step. Bills already received keep the workflow they arrived under.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Admin,
        input_schema: concat!(
            r#"{"type":"object","required":["workflow"],"properties":{"vendor_id":{"type":"string","format":"uuid"},"reason":{"type":"string","description":"Why, for the person reviewing it"},"workflow":{"type":"object","required":["steps"],"properties":{"steps":{"type":"array","minItems":1,"items":"#,
            step_schema!(),
            r#"}}}}}"#
        ),
    },
    CommandSpec {
        name: "workflow.accept",
        summary: "Accept a workflow proposal. It applies to bills received from now on.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Admin,
        input_schema: r#"{"type":"object","required":["proposal_id"],"properties":{"proposal_id":{"type":"string","format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "workflow.decline",
        summary: "Decline a workflow proposal.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Admin,
        input_schema: r#"{"type":"object","required":["proposal_id"],"properties":{"proposal_id":{"type":"string","format":"uuid"},"reason":{"type":"string"}}}"#,
    },
    // ── Bills ───────────────────────────────────────────────────────────────
    CommandSpec {
        name: "bill.create",
        summary: "Enter a bill, optionally from an inbox document, or from some of its pages (pages): those are split into a new document filed with the bill, atomically, and the rest stays in the inbox. It follows the vendor's current workflow from now on. If this vendor already has a bill with the same invoice number (ignoring case, spaces, punctuation and leading zeros), the copy stacks on that bill instead of becoming a second payable one: same amount is a recorded resend, a different amount is a revision that blocks payment until a person accepts or rejects it. allow_duplicate instead makes a separate bill, and that choice is recorded.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Prepare,
        input_schema: r#"{"type":"object","required":["vendor_id","invoice_number","invoice_date","amount_cents"],"properties":{"vendor_id":{"type":"string","format":"uuid"},"invoice_number":{"type":"string"},"invoice_date":{"type":"string","format":"date"},"due_date":{"type":"string","format":"date","description":"Defaults to invoice_date plus the vendor's terms"},"amount_cents":{"type":"integer","minimum":1},"memo":{"type":"string"},"external_ref":{"type":"string","description":"Your own id for this bill (a PO or order number), so other systems can signal it"},"lines":{"type":"array","items":{"type":"object","required":["description","amount_cents"],"properties":{"description":{"type":"string"},"amount_cents":{"type":"integer"},"account":{"type":"string"},"quantity":{"type":"string","description":"As printed, e.g. 2.5; quantity-checked against PO lines when allocated"},"unit":{"type":"string"},"unit_price_cents":{"type":"integer"}}},"description":"If given, they must add up to amount_cents"},"allow_duplicate":{"type":"boolean"},"document_id":{"type":"string","format":"uuid","description":"The inbox document this bill was read from; it is filed with the bill, which pins its current page arrangement"},"review_id":{"type":"string","format":"uuid","description":"Current saved invoice review; required for enrolled source documents. Bill lines are derived server-side."},"extraction_id":{"type":"string","format":"uuid","description":"The document.extract result this bill was entered from (its bill_input carries it). The audit log records which fields were corrected."},"po_number":{"type":"string","description":"The purchase order number printed on the invoice. Left out, it is taken from the extraction, if any. With purchase orders on, a bill whose PO number names one active PO of its vendor that covers it is reserved against that PO automatically."},"service_address":{"type":"string","description":"Where the work was done, as the invoice prints it. Left out, it is taken from the extraction, if any. With no PO number, a bill whose address is that of exactly one active PO of its vendor in period that covers it is reserved against that PO automatically."},"pages":{"type":"array","minItems":1,"items":{"type":"integer","minimum":1},"description":"Only these pages of document_id (page numbers of the original, in this order) are this bill: they are split into a new document filed with the bill, in the same change, and the rest stays in the inbox. Naming every visible page files the whole document."},"expected_version":{"type":"integer","minimum":0,"description":"The document's pages.version you saw; refused if the pages changed since"}}}"#,
    },
    CommandSpec {
        name: "bill.list",
        summary: "List bills, newest first by default. Search, filter by payable amount or date, and page with next_cursor. Total covers all matches; counts adds totals per workflow tab. Filter by state (open, rejected, void, paid), by where open bills stand (status: awaiting_approval, held, waiting_for, awaiting_release, ready_to_pay, released), by vendor, by invoice_number (compared the way duplicates are: ignoring case, spaces, punctuation and leading zeros), or to bills waiting on you (mine). Each bill says received_count (how many copies of its invoice arrived) and pending_revision_amount_cents when a revised copy awaits a decision.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","properties":{"state":{"type":"string","enum":["open","rejected","void","paid"]},"status":{"type":"string","enum":["awaiting_approval","held","waiting_for","awaiting_release","ready_to_pay","released"]},"vendor_id":{"type":"string","format":"uuid"},"invoice_number":{"type":"string","description":"Bills with this invoice number, compared the way duplicates are"},"mine":{"type":"boolean","description":"Only bills a step is waiting on you for"},"limit":{"type":"integer","minimum":1,"maximum":500},"q":{"type":"string"},"vendor_ids":{"type":"array","items":{"type":"string","format":"uuid"}},"states":{"type":"array","items":{"type":"string","enum":["open","rejected","void","paid"]}},"statuses":{"type":"array","items":{"type":"string","enum":["awaiting_approval","held","waiting_for","awaiting_release","ready_to_pay","released","paid","rejected","void"]}},"date_field":{"type":"string","enum":["invoice","due","paid","received"]},"date_from":{"type":"string","format":"date"},"date_to":{"type":"string","format":"date"},"min_cents":{"type":"integer","minimum":0},"max_cents":{"type":"integer","minimum":0},"sort":{"type":"string","enum":["received_desc","due_asc","amount_desc","paid_desc","released_desc","vendor_asc"]},"cursor":{"type":"string"},"counts":{"type":"boolean"}}}"#,
    },
    CommandSpec {
        name: "bill.get",
        summary: "A bill with its lines, its workflow progress step by step, approvals, signals and history, every copy of the invoice received for it (arrivals, oldest first, with received_count and any pending_revision awaiting a person's decision), and the page arrangement of its document it pinned. While it waits for approval, approval says whether you can give it and, if not, why and who else can.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","required":["bill_id"],"properties":{"bill_id":{"type":"string","format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "bill.dispute",
        summary: "Dispute part of a bill (person only): the bill keeps the invoiced amount and Payvy pays the rest, until the dispute is closed. Only on an open, unreleased bill with no live payment and no pending revision. The reason is required and shown to the vendor with the payment.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Approve,
        input_schema: r#"{"type":"object","required":["bill_id","disputed_cents","reason"],"properties":{"bill_id":{"type":"string","format":"uuid"},"disputed_cents":{"type":"integer","minimum":1,"description":"Cents withheld: part of the bill, never all of it"},"reason":{"type":"string"},"evidence_document_id":{"type":"string","format":"uuid","description":"A document of this company, as evidence"}}}"#,
    },
    CommandSpec {
        name: "bill.dispute_close",
        summary: "Close a bill's dispute (person only): withdrawn (the full amount is owed again; after a short payment a balance bill is created for the rest; refused while the bill is released and not yet paid), credited (the vendor credited it; a note is required), or written_off (the vendor let it go; a note is required). A corrected invoice closes the dispute itself when it is accepted (bill.revision_accept). Closing a closed dispute is an error.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Approve,
        input_schema: r#"{"type":"object","required":["dispute_id","outcome"],"properties":{"dispute_id":{"type":"string","format":"uuid"},"outcome":{"type":"string","enum":["withdrawn","credited","written_off"]},"note":{"type":"string"}}}"#,
    },
    CommandSpec {
        name: "bill.disputes",
        summary: "Disputes across bills, newest first: who opened each, why, and how it closed. Filter by vendor and open/closed status.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","properties":{"vendor_id":{"type":"string","format":"uuid"},"status":{"type":"string","enum":["open","closed"]},"limit":{"type":"integer","minimum":1,"maximum":500}}}"#,
    },
    CommandSpec {
        name: "bill.revision_accept",
        summary: "Accept a revised invoice stacked on this bill (person only): the latest copy's amount and lines become the payable ones, and the bill can be paid again. The prior version stays in the bill's stack, not payable. This prepares the bill; it is not approval.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Prepare,
        input_schema: r#"{"type":"object","required":["bill_id"],"properties":{"bill_id":{"type":"string","format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "bill.revision_reject",
        summary: "Reject a revised invoice stacked on this bill (person only): the bill keeps the amount it already carries, the revised copy stays in its stack, and the bill can be paid again.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Prepare,
        input_schema: r#"{"type":"object","required":["bill_id"],"properties":{"bill_id":{"type":"string","format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "bill.approve",
        summary: "Approve a bill at its current approval step. You must be one of that step's approvers. One person gives a bill one approval, so you can't approve a second step, or a step a later one needs you for; and when approval_rules has submitter_cannot_approve on, whoever entered the bill or uploaded its document can't approve it. A refusal says who else can. bill.get shows it in approval before you try.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Approve,
        input_schema: r#"{"type":"object","required":["bill_id"],"properties":{"bill_id":{"type":"string","format":"uuid"},"note":{"type":"string"}}}"#,
    },
    CommandSpec {
        name: "bill.reject",
        summary: "Reject a bill: it will not be paid. Final.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Approve,
        input_schema: r#"{"type":"object","required":["bill_id","reason"],"properties":{"bill_id":{"type":"string","format":"uuid"},"reason":{"type":"string"}}}"#,
    },
    CommandSpec {
        name: "bill.signal",
        summary: "Report that something outside Payvy happened for a bill, e.g. customer_funded when the customer has paid for this cost. A workflow's wait_for step waits for its signal. Name the bill by bill_id or by the external_ref it was created with.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Prepare,
        input_schema: r#"{"type":"object","required":["signal"],"properties":{"bill_id":{"type":"string","format":"uuid"},"external_ref":{"type":"string"},"signal":{"type":"string","description":"a-z 0-9 _, e.g. customer_funded"},"note":{"type":"string"}}}"#,
    },
    CommandSpec {
        name: "bill.release_together",
        summary: "Release 2 to 50 bills of one vendor as ONE bank payment for the sum of their payable amounts. Person only, confirmed tier: preview shows one payment and the bills in it, and the token is bound to the exact set of bills (order doesn't matter). All or nothing: every bill must be releasable through the bank by this person right now, with no card on file, no outside-payment declaration in play, and no live payment. Automatic payments never group.",
        tier: RiskTier::Confirmed,
        person_only: true,
        permission: Permission::Pay,
        input_schema: r#"{"type":"object","required":["bill_ids"],"properties":{"bill_ids":{"type":"array","items":{"type":"string","format":"uuid"},"minItems":2,"maxItems":50},"send_remittance":{"type":"boolean","description":"Set false to not email a remittance for this payment"}}}"#,
    },
    CommandSpec {
        name: "bill.release",
        summary: "Release a bill for payment at its pay step. With a bank connected, this sends the payment through it to the vendor's accepted payee; the preview shows exactly what will be sent. Preview first; commit with the returned token.",
        tier: RiskTier::Confirmed,
        person_only: true,
        permission: Permission::Pay,
        input_schema: r#"{"type":"object","required":["bill_id"],"properties":{"bill_id":{"type":"string","format":"uuid"},"pay_elsewhere":{"type":"boolean","description":"Release without paying through the connected bank; record the payment later with bill.mark_paid"},"send_remittance":{"type":"boolean","description":"Set false to not email a remittance for this payment"}}}"#,
    },
    CommandSpec {
        name: "bill.auto_pay",
        summary: "Pay a bill whose workflow pays automatically (status ready_to_pay) through the connected Mercury account, to the vendor's accepted payee. Payvy does this on its own within a minute of the bill getting there; run it to pay one now. A bill over the auto-pay limit (auto_pay.limits) is never paid this way; it waits for a person to release it. If the payment doesn't go, the bill waits for a person to release it and is never retried automatically.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Pay,
        input_schema: r#"{"type":"object","required":["bill_id"],"properties":{"bill_id":{"type":"string","format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "bill.mark_paid",
        summary: "Record that a released or ready bill was paid outside Payvy (a check, a payment made in the bank's own app). Payments sent through the connected bank are recorded on their own. Preview first; commit with the returned token.",
        tier: RiskTier::Confirmed,
        person_only: false,
        permission: Permission::Pay,
        input_schema: r#"{"type":"object","required":["bill_id","paid_on","method"],"properties":{"bill_id":{"type":"string","format":"uuid"},"paid_on":{"type":"string","format":"date"},"method":{"type":"string","enum":["ach","check","wire","card","other"]},"reference":{"type":"string","description":"Check number, transfer id"},"send_remittance":{"type":"boolean","description":"Set false to not email a remittance for this payment"}}}"#,
    },
    CommandSpec {
        name: "bill.void",
        summary: "Void a bill entered by mistake. It no longer counts for duplicate detection. Preview first; commit with the returned token.",
        tier: RiskTier::Confirmed,
        person_only: true,
        permission: Permission::Admin,
        input_schema: r#"{"type":"object","required":["bill_id","reason"],"properties":{"bill_id":{"type":"string","format":"uuid"},"reason":{"type":"string"}}}"#,
    },
    // ── Auto-pay limits ─────────────────────────────────────────────────────
    CommandSpec {
        name: "auto_pay.limits",
        summary: "The ceiling on automatic payments: the company's limit (the $5,000.00 default until a person sets one) and each vendor's own limit, which overrides the company's in either direction. A bill over the limit in force (the vendor's if set, else the company's) never pays automatically: it waits for a person to release it, whatever its workflow says.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","properties":{}}"#,
    },
    CommandSpec {
        name: "auto_pay.lower_limit",
        summary: "Lower the company's auto-pay limit, or with vendor_id set, lower or remove one vendor's own limit, as long as the limit in force for it doesn't go up (removing an override is allowed here when the company's limit is no higher). Lowering the company's limit doesn't change vendors with their own. Bills over the new limit wait for a person to release them. Only a person may change a limit. Anything that raises the limit in force needs auto_pay.raise_limit.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Admin,
        input_schema: r#"{"type":"object","required":["limit_cents"],"properties":{"vendor_id":{"type":"string","format":"uuid","description":"Leave out for the company's limit"},"limit_cents":{"type":["integer","null"],"minimum":0,"maximum":100000000000,"description":"null (with vendor_id only) removes the vendor's own limit"},"reason":{"type":"string"}}}"#,
    },
    CommandSpec {
        name: "auto_pay.raise_limit",
        summary: "Raise the company's auto-pay limit (vendors with their own limit keep it), or with vendor_id set a vendor's own limit above what applies to it now (it may be above the company's), or remove a vendor's own limit when the company's is higher (limit_cents null). Only a person may change a limit. The preview lists the bills that would start paying automatically; commit with the returned token.",
        tier: RiskTier::Confirmed,
        person_only: true,
        permission: Permission::Admin,
        input_schema: r#"{"type":"object","required":["limit_cents"],"properties":{"vendor_id":{"type":"string","format":"uuid","description":"Leave out for the company's limit"},"limit_cents":{"type":["integer","null"],"minimum":0,"maximum":100000000000,"description":"null (with vendor_id only) removes the vendor's own limit"},"reason":{"type":"string"}}}"#,
    },
    // ── Purchase orders ─────────────────────────────────────────────────
    CommandSpec {
        name: "po.settings",
        summary: "Whether purchase orders are on for this company. Off (the default) refuses every po.* write and never blocks a payment; reads still work.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","properties":{}}"#,
    },
    CommandSpec {
        name: "po.configure",
        summary: "Turn purchase orders on or off for the company (person only). When on, each vendor's settings decide whether its bills require a PO, applying at once to bills in flight. Turning them off lifts the payment gate; allocations stay on record.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Admin,
        input_schema: r#"{"type":"object","required":["enabled"],"properties":{"enabled":{"type":"boolean"}}}"#,
    },
    CommandSpec {
        name: "po.create",
        summary: "Create a draft purchase order for a vendor. Nothing matches against it until a person activates it with po.activate. Once a source has a standing authorization, only that key can create a purchase order under it.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Prepare,
        input_schema: r#"{"type":"object","required":["vendor_id","po_number"],"properties":{"vendor_id":{"type":"string","format":"uuid"},"po_number":{"type":"string"},"owner":{"type":"string"},"authorized_cents":{"type":"integer","minimum":1},"service_address":{"type":"string"},"period_start":{"type":"string","format":"date"},"period_end":{"type":"string","format":"date"},"external_source":{"type":"string"},"external_id":{"type":"string"},"lines":{"type":"array","items":{"type":"object","required":["description","amount_cents"],"properties":{"description":{"type":"string"},"quantity":{"type":"number"},"unit":{"type":"string"},"unit_price_cents":{"type":"integer"},"amount_cents":{"type":"integer","minimum":1},"account":{"type":"string"}}}}}}"#,
    },
    CommandSpec {
        name: "po.update",
        summary: "Change a purchase order (person only). Editing a draft sets it up; editing an active PO creates a new revision and never releases existing allocations. Vendor, number and currency cannot change. A later sync cannot change a PO a person has edited until po.release_hold.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Admin,
        input_schema: r#"{"type":"object","required":["po_id"],"properties":{"po_id":{"type":"string","format":"uuid"},"owner":{"type":["string","null"]},"authorized_cents":{"type":"integer","minimum":1},"reason":{"type":"string"},"service_address":{"type":["string","null"]},"period_start":{"type":["string","null"],"format":"date"},"period_end":{"type":["string","null"],"format":"date"},"lines":{"type":"array","items":{"type":"object","required":["description","amount_cents"],"properties":{"description":{"type":"string"},"quantity":{"type":"number"},"unit":{"type":"string"},"unit_price_cents":{"type":"integer"},"amount_cents":{"type":"integer","minimum":1},"account":{"type":"string"}}}}}}"#,
    },
    CommandSpec {
        name: "po.release_hold",
        summary: "Clear the hold a person's edit placed on a purchase order (person only), so a later sync can change it. A PO that is not on hold is unchanged. The sync does not clear the hold, and an unchanged body stays unchanged.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Admin,
        input_schema: r#"{"type":"object","required":["po_id"],"properties":{"po_id":{"type":"string","format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "po.activate",
        summary: "Activate a draft purchase order (person only). Requires an owner and an authorized amount. Imported POs arrive as drafts and are activated this way; an import never activates.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Admin,
        input_schema: r#"{"type":"object","required":["po_id"],"properties":{"po_id":{"type":"string","format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "po.close",
        summary: "Close an active purchase order, with a reason: fulfilled, expired, settled outside Payvy, or superseded. A person passes po_id; an agent cannot. The agent key on the standing authorization passes external_source and external_id, and only for that authorization's source and one of its vendors. That path is refused while allocations are reserved so a sync leaves the PO for a person. A person's close leaves allocations standing; nothing is released implicitly.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Admin,
        input_schema: r#"{"type":"object","required":["reason"],"properties":{"po_id":{"type":"string","format":"uuid"},"external_source":{"type":"string"},"external_id":{"type":"string"},"reason":{"type":"string"}}}"#,
    },
    CommandSpec {
        name: "po.cancel",
        summary: "Cancel a draft or active purchase order, with a reason. A person passes po_id; an agent cannot. The agent key on the standing authorization passes external_source and external_id, and only for that authorization's source and one of its vendors. That path is refused while allocations are reserved so a sync leaves the PO for a person. A person's cancel leaves allocations standing; nothing is released implicitly.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Admin,
        input_schema: r#"{"type":"object","required":["reason"],"properties":{"po_id":{"type":"string","format":"uuid"},"external_source":{"type":"string"},"external_id":{"type":"string"},"reason":{"type":"string"}}}"#,
    },
    CommandSpec {
        name: "po.suspend",
        summary: "Suspend an active purchase order (person only), with a reason: allocations already made stand, new ones are refused, and its bills wait (suspended_po) until po.reactivate or a scoped po.override.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Admin,
        input_schema: r#"{"type":"object","required":["po_id","reason"],"properties":{"po_id":{"type":"string","format":"uuid"},"reason":{"type":"string"}}}"#,
    },
    CommandSpec {
        name: "po.reactivate",
        summary: "Reactivate a suspended purchase order (person only): it takes allocations again and its bills stop waiting on the suspension.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Admin,
        input_schema: r#"{"type":"object","required":["po_id"],"properties":{"po_id":{"type":"string","format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "po.get",
        summary: "A purchase order, by po_id or by the source system's external_source + external_id (exactly one form): lifecycle, billing progress, authorized/reserved/consumed/available, its current lines, revisions and allocation history, plus bills: each bill standing on it with its allocated share, evaluated status and, when paid now, paid_on/method/reference/via (bank, card, declaration with declaration_id, or mark_paid); paid_cents and paid_in_full follow. po.get is the truth about payment; event.list is only the prompt to re-read it.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","properties":{"po_id":{"type":"string","format":"uuid"},"external_source":{"type":"string","description":"The source system's name, with external_id: the PO's key in that system"},"external_id":{"type":"string"}}}"#,
    },
    CommandSpec {
        name: "po.list",
        summary: "Purchase orders, optionally for one vendor, each with authorized/reserved/consumed/available (none on a closed or canceled PO) and billing progress.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","properties":{"vendor_id":{"type":"string","format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "po.upsert",
        summary: "Create or update a purchase order by external source/id. Only the key on the standing authorization can create a PO for that source, and only for a vendor on it. Only that key can change a draft, or revise an active or suspended PO. A revision is a decrease that still covers reserved and consumed amounts, a period or address change, or an increase within the limit. Anyone else's change is left for a person. A decrease under amounts already reserved or consumed, an increase above the limit, or any change after a person has edited the PO, is refused. Vendor, number and currency cannot change. A closed or cancelled PO is refused. The same body changes nothing, including while a person hold is set, and an omitted owner leaves the stored owner. The authorization activates a new or draft PO within its per-PO limit; activated_by is the person who granted it. Over the limit, the PO stays a draft.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Prepare,
        input_schema: r#"{"type":"object","required":["vendor_id","po_number","external_source","external_id","authorized_cents","lines"],"properties":{"vendor_id":{"type":"string","format":"uuid"},"po_number":{"type":"string"},"external_source":{"type":"string"},"external_id":{"type":"string"},"authorized_cents":{"type":"integer","minimum":1},"owner":{"type":"string"},"service_address":{"type":"string"},"period_start":{"type":"string","format":"date"},"period_end":{"type":"string","format":"date"},"vendor_reference":{"type":"string"},"final_period":{"type":"boolean"},"metadata":{"type":"object"},"lines":{"type":"array","items":{"type":"object","required":["description","amount_cents"],"properties":{"description":{"type":"string"},"quantity":{"type":"number"},"unit":{"type":"string"},"unit_price_cents":{"type":"integer"},"amount_cents":{"type":"integer","minimum":1},"account":{"type":"string"}}}}}}"#,
    },
    CommandSpec {
        name: "po.source_authorize",
        summary: "Authorize one agent key, by its key id, to create, revise, activate, and externally close or cancel purchase orders for one source and named vendors, up to a per-PO amount. The source is stored here. The owner is the person recorded on those POs when the sync names none, and activated_by is the admin who grants this. Over the limit, a PO stays a draft. Another key with the same actor name is not this grant. Revoke with po.source_revoke. An operator key cannot grant it.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Admin,
        input_schema: r#"{"type":"object","required":["source","key_id","vendor_ids","max_cents","owner"],"properties":{"source":{"type":"string"},"key_id":{"type":"string","format":"uuid","description":"id of the agent key"},"vendor_ids":{"type":"array","minItems":1,"items":{"type":"string","format":"uuid"}},"max_cents":{"type":"integer","minimum":1},"owner":{"type":"string"}}}"#,
    },
    CommandSpec {
        name: "po.source_list",
        summary: "List standing purchase-order authorizations (po.source_authorize): source, agent key, named vendors, per-PO limit, owner, who granted it, and whether it or its key was revoked. Standing ones first.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Admin,
        input_schema: r#"{"type":"object","properties":{}}"#,
    },
    CommandSpec {
        name: "po.source_revoke",
        summary: "Revoke a standing purchase-order authorization. Later syncs stop activating POs under it. POs already activated stay as they are.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Admin,
        input_schema: r#"{"type":"object","required":["authorization_id"],"properties":{"authorization_id":{"type":"string","format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "po.source_add_vendors",
        summary: "Add vendors to a standing purchase-order authorization (po.source_authorize), so its key may send POs for them too. All-or-nothing: a vendor already named on this authorization, or on another standing authorization of the same source, refuses the whole call. Returns the authorization as po.source_list shows it.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Admin,
        input_schema: r#"{"type":"object","required":["authorization_id","vendor_ids"],"properties":{"authorization_id":{"type":"string","format":"uuid"},"vendor_ids":{"type":"array","minItems":1,"items":{"type":"string","format":"uuid"}}}}"#,
    },
    CommandSpec {
        name: "po.source_remove_vendors",
        summary: "Remove vendors from a standing purchase-order authorization: its key can no longer create, revise, activate, close or cancel that vendor's POs for the source; POs already sent and their allocations stand. Removing the last vendor is refused: revoke the authorization instead. Returns the authorization as po.source_list shows it, plus removed_po_count: how many of the source's POs that are not closed or canceled belong to the removed vendors.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Admin,
        input_schema: r#"{"type":"object","required":["authorization_id","vendor_ids"],"properties":{"authorization_id":{"type":"string","format":"uuid"},"vendor_ids":{"type":"array","minItems":1,"items":{"type":"string","format":"uuid"}}}}"#,
    },
    CommandSpec {
        name: "po.import",
        summary: "Import a purchase order from another system by external source/id (idempotent). Always lands as a draft: a person activates it with po.activate. opening_consumed_cents records amounts already billed in the source system and is not counted twice on a re-import. Once a source has a standing authorization, only that key can import an id under it.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Prepare,
        input_schema: r#"{"type":"object","required":["vendor_id","po_number","external_source","external_id"],"properties":{"vendor_id":{"type":"string","format":"uuid"},"po_number":{"type":"string"},"owner":{"type":"string"},"authorized_cents":{"type":"integer","minimum":1},"opening_consumed_cents":{"type":"integer","minimum":0},"source_allocation_id":{"type":"string"},"service_address":{"type":"string"},"period_start":{"type":"string","format":"date"},"period_end":{"type":"string","format":"date"},"lines":{"type":"array","items":{"type":"object","required":["description","amount_cents"],"properties":{"description":{"type":"string"},"quantity":{"type":"number"},"unit":{"type":"string"},"unit_price_cents":{"type":"integer"},"amount_cents":{"type":"integer","minimum":1},"account":{"type":"string"}}}}}}"#,
    },
    CommandSpec {
        name: "po.vendor_settings",
        summary: "A vendor's purchase-order settings: whether its bills require a PO, and its overage caps (dollar and/or percentage in basis points). Caps are pinned onto each PO revision when it is made.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","required":["vendor_id"],"properties":{"vendor_id":{"type":"string","format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "po.set_vendor_settings",
        summary: "Set a vendor's purchase-order settings (person only): whether its bills require a PO, and overage caps. Zero overage is the default; an absent cap is not configured, a cap of 0 is zero. Existing PO revisions keep the allowance pinned on them.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Admin,
        input_schema: r#"{"type":"object","required":["vendor_id","require_po"],"properties":{"vendor_id":{"type":"string","format":"uuid"},"require_po":{"type":"boolean"},"require_funding":{"type":"boolean","description":"Explicitly enabled: an unsatisfied customer_funded signal blocks release and auto-pay"}, "overage_cents_cap":{"type":["integer","null"],"minimum":0},"overage_percent_bp":{"type":["integer","null"],"minimum":0,"maximum":10000}}}"#,
    },
    CommandSpec {
        name: "po.policy_get",
        summary: "A vendor's PO policies in force (the enumerated registry): over_period (flag_only or require_full_cover), quantity_matching (flag_only or enforce), paid_outside (person_confirms or accept_from_source), period_rule (invoice_date or nearest_start), and the version. Version 0 is the defaults: flag; do not silently match; person confirms outside payments.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","required":["vendor_id"],"properties":{"vendor_id":{"type":"string","format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "po.policy_set",
        summary: "Set a vendor's PO policies: a new immutable version supersedes the old; bills already created keep the version they pinned. Asking for what is already in force is refused. Person-only for every policy except one: an AGENT may set period_rule, and only period_rule (naming any other policy refuses the whole call), and must give a reason.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Admin,
        input_schema: r#"{"type":"object","required":["vendor_id"],"properties":{"vendor_id":{"type":"string","format":"uuid"},"over_period":{"type":"string","enum":["flag_only","require_full_cover"]},"quantity_matching":{"type":"string","enum":["flag_only","enforce"],"description":"enforce: quantity_over and rate_mismatch block payment"},"paid_outside":{"type":"string","enum":["person_confirms","accept_from_source"],"description":"person_confirms (default): a paid-outside declaration needs confirmation by someone else; accept_from_source: a declaration from the standing-authorization source key is effective at once"},"matching":{"type":"string","enum":["plain","suggest","auto"],"description":"plain: no model call; suggest (default): model locates printed text and suggests a PO for a person; auto: verified model-located hint reserves at once"},"period_rule":{"type":"string","enum":["invoice_date","nearest_start"],"description":"invoice_date (default): the period the invoice date falls in; nearest_start: the period starting nearest the invoice date, for vendors that invoice ahead. The only policy an agent may set"},"reason":{"type":"string"}}}"#,
    },
    CommandSpec {
        name: "po.declare_paid",
        summary: "Record that a purchase order (or one of its invoices) was paid outside Payvy (card by phone, check, cash, etc.). A person passes po_id; the agent key on the standing authorization passes external_source and external_id for its own source and vendors; any other agent is refused. Allowed on an active or suspended PO. An exact repeat is refused with po_already_declared:. Blocks automatic payment of matching bills right away; the bill is marked paid once the declaration is effective and a person releases it. Never put a card number, account number or routing number in reference (at most 64 characters: check number, auth code, or bank trace only).",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Prepare,
        input_schema: r#"{"type":"object","required":["amount_cents","method","paid_on","note"],"properties":{"po_id":{"type":"string","format":"uuid"},"external_source":{"type":"string"},"external_id":{"type":"string"},"amount_cents":{"type":"integer","minimum":1},"method":{"type":"string","enum":["card","check","ach","wire","cash","other"]},"paid_on":{"type":"string","format":"date"},"note":{"type":"string","description":"What it paid for and who agreed to it"},"reference":{"type":"string","maxLength":64,"description":"Optional check number, auth code, or bank trace (at most 64 chars). Never put a card number, account number, or routing number here."},"invoice_number":{"type":"string","description":"Optional vendor invoice number it paid, when known"}}}"#,
    },
    CommandSpec {
        name: "po.declare_funded",
        summary: "Record that the customer has paid for what a purchase order covers, in full or in part. A person with Prepare passes po_id; the agent key on the standing authorization passes external_source and external_id for its own source and vendors; any other agent is refused. Allowed on any PO that isn't canceled. event_key is the caller's own stable id for the customer payment: a new key inserts, the same key with different details updates (full can correct to partial, which un-funds like a withdrawal), an exact repeat is refused with po_funding_unchanged:, and a withdrawn key is never revived. received_cents/due_cents are the customer's amounts and are never compared with PO or bill amounts. A bill counts as funded when every PO it is matched to is funded, or it carries a customer_funded signal. Never put a card number, account number or routing number in reference (at most 64 characters).",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Prepare,
        input_schema: r#"{"type":"object","required":["event_key","status","received_cents","funded_on"],"properties":{"po_id":{"type":"string","format":"uuid"},"external_source":{"type":"string"},"external_id":{"type":"string"},"event_key":{"type":"string","minLength":1,"maxLength":120,"description":"The caller's stable id for this customer payment"},"status":{"type":"string","enum":["full","partial"]},"received_cents":{"type":"integer","minimum":1},"due_cents":{"type":["integer","null"],"minimum":1},"funded_on":{"type":"string","format":"date"},"method":{"type":["string","null"],"enum":["card","check","ach","wire","cash","other",null]},"reference":{"type":"string","maxLength":64,"description":"At most 64 chars. Never a card number, account number, or routing number."},"note":{"type":"string"}}}"#,
    },
    CommandSpec {
        name: "po.withdraw_funded",
        summary: "Withdraw customer funding recorded on a purchase order (the customer's payment was refunded or returned), with a reason. A person with Prepare passes po_id; the agent key on the standing authorization passes external_source and external_id for its own source — on purpose, unlike po.withdraw_paid: the sending system learns of a refund, and withdrawing can only stop a payment. Withdrawing an unknown or already withdrawn event_key is an error; rows are never deleted.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Prepare,
        input_schema: r#"{"type":"object","required":["event_key","reason"],"properties":{"po_id":{"type":"string","format":"uuid"},"external_source":{"type":"string"},"external_id":{"type":"string"},"event_key":{"type":"string","minLength":1,"maxLength":120},"reason":{"type":"string"}}}"#,
    },
    CommandSpec {
        name: "po.confirm_paid",
        summary: "Confirm a paid-outside declaration on a purchase order (person only, Pay permission). Refused for the person who declared it. Once confirmed, a paired bill that is already released is marked paid at once.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Pay,
        input_schema: r#"{"type":"object","required":["declaration_id"],"properties":{"declaration_id":{"type":"string","format":"uuid"},"send_remittance":{"type":"boolean","description":"Set false to not email a remittance if confirming settles a bill now"}}}"#,
    },
    CommandSpec {
        name: "po.withdraw_paid",
        summary: "Withdraw a paid-outside declaration on a purchase order (person only, Pay permission), with a reason. Allowed only while no bill has been marked paid by it.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Pay,
        input_schema: r#"{"type":"object","required":["declaration_id","reason"],"properties":{"declaration_id":{"type":"string","format":"uuid"},"reason":{"type":"string"}}}"#,
    },
    CommandSpec {
        name: "po.match_preview",
        summary: "Which of a bill's vendor's active POs it could go against: available amounts, a proposed allocation and any exception (no PO, over available). Writes and reserves nothing.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","required":["bill_id"],"properties":{"bill_id":{"type":"string","format":"uuid"},"po_number":{"type":"string","description":"A PO reference read from the invoice, verified against the vendor's POs"}}}"#,
    },
    CommandSpec {
        name: "po.match_apply",
        summary: "Reserve bill amounts against purchase orders. Atomic across every PO in the call: all affected POs are locked in a consistent order, the whole set is validated (active, vendor, available plus the revision's pinned allowance, total not over the bill), then everything reserves together or nothing does. Reserving is preparation, not approval. Optional evidence tags what on the invoice tied it to the PO.",
        tier: RiskTier::Confirmed,
        person_only: false,
        permission: Permission::Prepare,
        input_schema: r#"{"type":"object","required":["bill_id","allocations"],"properties":{"bill_id":{"type":"string","format":"uuid"},"allocations":{"type":"array","minItems":1,"items":{"type":"object","required":["po_id","amount_cents"],"properties":{"po_id":{"type":"string","format":"uuid"},"amount_cents":{"type":"integer","minimum":1}}}},"evidence":{"type":"array","items":{"type":"object","required":["field","quote"],"properties":{"field":{"type":"string","enum":["po_reference","service_address","vendor_reference"]},"quote":{"type":"string"},"page":{"type":"integer","minimum":1}}}}}}"#,
    },
    CommandSpec {
        name: "po.match_retry",
        summary: "Fill any missing PO number or service address on an open, unmatched bill from its stored reading, then retry the plain automatic-matching rule. Always returns a structured diagnosis explaining why the bill matched or did not match.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Prepare,
        input_schema: r#"{"type":"object","required":["bill_id"],"properties":{"bill_id":{"type":"string","format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "po.match_tag",
        summary: "Record what on an invoice tied an already-allocated bill to its purchase order (person only). Each quote must normalize to the allocated PO's number, vendor reference, or service address; fills missing hints on the bill and saves a vendor field example.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Prepare,
        input_schema: r#"{"type":"object","required":["bill_id","evidence"],"properties":{"bill_id":{"type":"string","format":"uuid"},"evidence":{"type":"array","minItems":1,"items":{"type":"object","required":["field","quote"],"properties":{"field":{"type":"string","enum":["po_reference","service_address","vendor_reference"]},"quote":{"type":"string"},"page":{"type":"integer","minimum":1}}}}}}"#,
    },
    CommandSpec {
        name: "po.example_retire",
        summary: "Retire a learned vendor field example with a reason (person only, Admin).",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Admin,
        input_schema: r#"{"type":"object","required":["example_id","reason"],"properties":{"example_id":{"type":"string","format":"uuid"},"reason":{"type":"string"}}}"#,
    },
    CommandSpec {
        name: "po.match_suggest",
        summary: "Try deterministic PO matching first; if that does not match and the vendor's matching policy allows a model, ask the model to locate printed PO references or service addresses on the invoice, ground each quote against the document, and run the plain rule. Under suggest, records an open suggestion for a person; under auto, reserves verified matches as workflow (rule model_located) and records unverified ones as suggestions.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Prepare,
        input_schema: r#"{"type":"object","required":["bill_id"],"properties":{"bill_id":{"type":"string","format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "po.suggestion_accept",
        summary: "Accept an open PO match suggestion (person only, confirmed): reserves the bill against the suggested PO through the same path as po.match_apply and saves grounded matching quotes as vendor field examples.",
        tier: RiskTier::Confirmed,
        person_only: true,
        permission: Permission::Prepare,
        input_schema: r#"{"type":"object","required":["suggestion_id"],"properties":{"suggestion_id":{"type":"string","format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "po.suggestion_reject",
        summary: "Reject an open PO match suggestion (person only, confirmed), optionally with a reason and/or chosen_po_id to apply a different PO instead.",
        tier: RiskTier::Confirmed,
        person_only: true,
        permission: Permission::Prepare,
        input_schema: r#"{"type":"object","required":["suggestion_id"],"properties":{"suggestion_id":{"type":"string","format":"uuid"},"reason":{"type":"string"},"chosen_po_id":{"type":"string","format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "po.override",
        summary: "Permit one bill's PO exception (person only, separate from vendor approval): bound to this bill, its current POs and allocations, the exception and an authorized excess amount, with a required reason. Relevant changes void it and need a new override. It does not create PO capacity or hide the excess.",
        tier: RiskTier::Confirmed,
        person_only: true,
        permission: Permission::Admin,
        input_schema: r#"{"type":"object","required":["bill_id","authorized_excess_cents","reason"],"properties":{"bill_id":{"type":"string","format":"uuid"},"authorized_excess_cents":{"type":"integer","minimum":0},"reason":{"type":"string"}}}"#,
    },
    CommandSpec {
        name: "po.allocation_accept",
        summary: "Accept a reserved allocation as part of preparing a bill: the amount moves from reserved to consumed. This is not bill approval.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Prepare,
        input_schema: r#"{"type":"object","required":["allocation_id"],"properties":{"allocation_id":{"type":"string","format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "po.allocation_reverse",
        summary: "Release a reserved or consumed allocation with a reason (match rejected, bill rejected, bill voided). Capacity returns by this reversal record; allocations are never deleted. A PO revision never releases an allocation.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Prepare,
        input_schema: r#"{"type":"object","required":["allocation_id","reason"],"properties":{"allocation_id":{"type":"string","format":"uuid"},"reason":{"type":"string"}}}"#,
    },
    // ── Inbox ───────────────────────────────────────────────────────────────
    CommandSpec {
        name: "inbox.get",
        summary: "What is waiting on the caller: bills a step needs them to approve or release (action approve or release), and payee changes and workflow proposals a person must accept or decline. Agents see it too, to remind people.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Request,
        input_schema: r#"{"type":"object","properties":{}}"#,
    },
    // ── Approval rules ──────────────────────────────────────────────────────
    CommandSpec {
        name: "approval_rules.get",
        summary: "The company's approval rules. submitter_cannot_approve: whoever entered a bill or uploaded its document can't approve it (bills an agent entered are unaffected). One approval per person per bill always applies.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","properties":{}}"#,
    },
    CommandSpec {
        name: "approval_rules.set",
        summary: "Turn submitter_cannot_approve on or off for the whole company. It applies to approvals from now on, including bills already waiting.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Admin,
        input_schema: r#"{"type":"object","required":["submitter_cannot_approve"],"properties":{"submitter_cannot_approve":{"type":"boolean"},"reason":{"type":"string"}}}"#,
    },
    // ── People ──────────────────────────────────────────────────────────────
    CommandSpec {
        name: "person.list",
        summary: "Everyone who can sign in to the web app, with the actor name their actions are recorded under.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","properties":{}}"#,
    },
    CommandSpec {
        name: "person.add",
        summary: "Let someone sign in to the web app with a link sent to their email. They act as the person named by actor, with every right a person has: approving, releasing payments, accepting payees and workflows.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Admin,
        input_schema: r#"{"type":"object","required":["email","name"],"properties":{"roles":{"type":"array","minItems":1,"maxItems":5,"uniqueItems":true,"items":{"type":"string","enum":["admin","ap_clerk","approver","payment_releaser","vendor_owner"]},"description":"Defaults to AP clerk. Admin includes all permissions."},"email":{"type":"string","format":"email"},"name":{"type":"string","description":"Their name, for people"},"actor":{"type":"string","description":"The name their actions are recorded under, a-z 0-9 . _ -; defaults to the part of the email before @"}}}"#,
    },
    CommandSpec {
        name: "person.set_roles",
        summary: "Set a person's company roles. Admin only; roles combine. Cannot remove the last sign-in admin. Changes take effect on their next command, including an existing session or person API key. Audit records old and new roles.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Admin,
        input_schema: r#"{"type":"object","required":["actor","roles"],"properties":{"actor":{"type":"string"},"roles":{"type":"array","minItems":1,"maxItems":5,"uniqueItems":true,"items":{"type":"string","enum":["admin","ap_clerk","approver","payment_releaser","vendor_owner"]}}}}"#,
    },
    CommandSpec {
        name: "person.remove",
        summary: "Stop someone signing in, and sign them out everywhere. Their past actions stay on the record. Refused for yourself (someone else removes you) and for the last person who can sign in.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Admin,
        input_schema: r#"{"type":"object","required":["actor"],"properties":{"actor":{"type":"string"}}}"#,
    },
    // ── Agents ──────────────────────────────────────────────────────────────
    CommandSpec {
        name: "reader_key.get",
        summary: "Whether this company reads invoices with its own model key: the provider, model, the key's last four characters, and who set it when. Never the key.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","additionalProperties":false,"properties":{}}"#,
    },
    CommandSpec {
        name: "reader_key.set",
        summary: "Read this company's invoices with its own model key: Anthropic, OpenAI, Google Gemini, xAI Grok or Meta Muse. Payvy's reader (document.extract and automatic reading of new invoices) then uses it, and the provider bills the company, whatever its plan's built-in reader. Before saving, Payvy checks the provider lists the model for the key and has it read a one-page sample invoice (about a cent on the key), then seals the key; it is never shown again. Replaces any key already set. Admin.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Admin,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["provider","api_key"],"properties":{"provider":{"type":"string","enum":["anthropic","openai","gemini","xai","meta"]},"api_key":{"type":"string"},"model":{"type":"string","description":"The model to read with, as reader_key.models lists it. Defaults to Payvy's Claude model for anthropic; required for the others."}}}"#,
    },
    CommandSpec {
        name: "reader_key.models",
        summary: "The models a model key can use, as its provider lists them (a free lookup), with a hint on which to choose for reading invoices. Stores nothing.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Admin,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["provider","api_key"],"properties":{"provider":{"type":"string","enum":["anthropic","openai","gemini","xai","meta"]},"api_key":{"type":"string"}}}"#,
    },
    CommandSpec {
        name: "reader_key.remove",
        summary: "Stop reading with this company's own model key and forget it. Reading then follows the plan again. Admin.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Admin,
        input_schema: r#"{"type":"object","additionalProperties":false,"properties":{}}"#,
    },
    CommandSpec {
        name: "agent_key.list",
        summary: "This company's agent API keys: id, the agent's name, when it was made and whether it is revoked. Never the key itself.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Admin,
        input_schema: r#"{"type":"object","additionalProperties":false,"properties":{}}"#,
    },
    CommandSpec {
        name: "agent_key.create",
        summary: "Make an API key for an agent, for MCP (POST /mcp) or the command API, with Authorization: Bearer <key>. The agent prepares work and never signs off: approving, releasing, accepting payees and workflows stay with people. The key is in this result only; Payvy keeps a hash. name is what the agent's actions are recorded under (a-z 0-9 . _ -), not a person's name or one of Payvy's own.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Admin,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["name"],"properties":{"name":{"type":"string","description":"What the agent's actions are recorded under, e.g. acme-agent"}}}"#,
    },
    CommandSpec {
        name: "agent_key.revoke",
        summary: "Revoke an agent key: its next call is refused. What the agent did stays on the record.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Admin,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id"],"properties":{"id":{"type":"string","format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "connection.list",
        summary: "This company's OAuth agent connections: client, agent name, scopes, who approved it, last used, and whether it is revoked. Never any token or code.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Admin,
        input_schema: r#"{"type":"object","additionalProperties":false,"properties":{}}"#,
    },
    CommandSpec {
        name: "connection.approve",
        summary: "Approve an OAuth agent connection for this company and issue a one-minute, single-use authorization code. The connection is always an agent: with read it can only call read commands; with prepare it can do what an agent key can do, and never approves, releases, marks paid, voids or accepts anything. Admin.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Admin,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["client_id","redirect_uri","code_challenge","code_challenge_method","resource","scopes"],"properties":{"client_id":{"type":"string","format":"uuid"},"redirect_uri":{"type":"string"},"code_challenge":{"type":"string"},"code_challenge_method":{"type":"string","enum":["S256"]},"resource":{"type":"string"},"scopes":{"type":"array","items":{"type":"string","enum":["read","prepare"]}},"state":{"type":"string"},"name":{"type":"string","description":"Agent name recorded on events (defaults to slugged client name)"}}}"#,
    },
    CommandSpec {
        name: "connection.revoke",
        summary: "Revoke an OAuth agent connection and its tokens: its next call is refused. What the agent did stays on the record. Admin.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Admin,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["id"],"properties":{"id":{"type":"string","format":"uuid"}}}"#,
    },
    // ── Organization ────────────────────────────────────────────────────────
    CommandSpec {
        name: "org.get",
        summary: "This organization: its id, its name as people see it in the app and sign-in emails, and when it was created.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","properties":{}}"#,
    },
    CommandSpec {
        name: "billing.get",
        summary: "Hosted Payvy only: this company's subscription (plan, status, trial and period end) and its card-free trial (when it ends, and whether it is what the company runs on now) as the billing service last saw them, the plans on offer, and what its plan allows now. No links: opening Checkout or the portal is billing.checkout or billing.portal, for an Admin.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","additionalProperties":false,"properties":{}}"#,
    },
    CommandSpec {
        name: "billing.checkout",
        summary: "Hosted Payvy only: a Stripe Checkout link to subscribe this company to a plan (byoa: bring your own agent, reader off; managed: Payvy reads invoices). A company that already subscribes gets the billing portal instead. The plan changes only when Stripe confirms the payment, never by opening the link. return_to says which page of the app Stripe sends the person back to: Settings > Billing (default) or the first-run checklist. Admin.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Admin,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["plan"],"properties":{"plan":{"type":"string","enum":["byoa","managed"]},"return_to":{"type":"string","enum":["billing","start"],"description":"The page to come back to after Checkout: billing (Settings > Billing, the default) or start (the first-run checklist)"}}}"#,
    },
    CommandSpec {
        name: "billing.portal",
        summary: "Hosted Payvy only: a link to the Stripe billing portal, to change plan or card, see invoices or cancel. Admin.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Admin,
        input_schema: r#"{"type":"object","additionalProperties":false,"properties":{}}"#,
    },
    CommandSpec {
        name: "org.update",
        summary: "Rename the organization. The name is trimmed, 1 to 100 characters, and must differ from the current one. Bills, vendors and events are unchanged.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Admin,
        input_schema: r#"{"type":"object","required":["name"],"properties":{"name":{"type":"string","minLength":1,"maxLength":100}}}"#,
    },
    // ── Bank and payments ───────────────────────────────────────────────────
    CommandSpec {
        name: "bank.authorize",
        summary: "Begin Ramp OAuth with read scopes. Returns a consent URL; the current bank remains active. Authorization expires after ten minutes.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Admin,
        input_schema: r#"{"type":"object","required":[],"properties":{}}"#,
    },
    CommandSpec {
        name: "bank.complete_authorization",
        summary: "Complete Ramp OAuth for the same person and company. Seals credentials but does not activate a connection. Never retry an unclear code exchange; start authorization again.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Admin,
        input_schema: r#"{"type":"object","required":["state","code"],"properties":{"state":{"type":"string"},"code":{"type":"string"}}}"#,
    },
    CommandSpec {
        name: "bank.authorization",
        summary: "Read fresh Ramp entity and funding choices for your staged authorization. Choose an exact account and fingerprint before activation.",
        tier: RiskTier::Read,
        person_only: true,
        permission: Permission::Admin,
        input_schema: r#"{"type":"object","required":["authorization_id"],"properties":{"authorization_id":{"type":"string","format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "bank.activate",
        summary: "Select a staged Ramp connection for setup and payee mapping, explicitly replacing the current paying bank. Preview and confirm the exact account fingerprint and previous connection ID (null if none). Ramp sending and auto-pay remain disabled.",
        tier: RiskTier::Confirmed,
        person_only: true,
        permission: Permission::Admin,
        input_schema: r#"{"type":"object","required":["authorization_id","entity_id","account_id","fingerprint","replacing_connection_id"],"properties":{"authorization_id":{"type":"string","format":"uuid"},"entity_id":{"type":"string","format":"uuid"},"account_id":{"type":"string","format":"uuid"},"fingerprint":{"type":"string"},"replacing_connection_id":{"type":["string","null"],"format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "bank.maintain",
        summary: "Check or renew an existing Ramp grant when due. The background worker uses this command. It cannot authorize or activate connections, accept payees or send payments. Failures persist a bounded retry schedule or require reconnection. Preview sends nothing.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Admin,
        input_schema: r#"{"type":"object","required":["connection_id"],"properties":{"connection_id":{"type":"string","format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "bank.renew",
        summary: "Check a live Ramp connection and renew access when needed. A person can resume checks paused after repeated temporary failures, once cooldown permits. Rejected grants require reconnecting. Preview sends nothing.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Admin,
        input_schema: r#"{"type":"object","required":["connection_id"],"properties":{"connection_id":{"type":"string","format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "bank.connect",
        summary: "Connect a bank. Mercury pays bills via API token (mode request or direct). Rho is read-only via API token and never replaces the paying bank. NACHA (provider: nacha) configures batch ACH file export for any US commercial bank (requires PAYVY_NACHA_KEY; no API token).",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Admin,
        input_schema: r#"{"type":"object","required":["provider"],"properties":{"provider":{"type":"string","enum":["mercury","rho","nacha"]},"token":{"type":"string","description":"Mercury or Rho API token (not used for NACHA)"},"environment":{"type":"string","enum":["production","sandbox"]},"mode":{"type":"string","enum":["request","direct"],"description":"Mercury only: how payments are sent. Rho is always read-only; NACHA is always file_export."},"account_id":{"type":"string","description":"The account to pay from (Mercury) or display (Rho), if there is more than one"},"replace":{"type":"boolean","description":"Retire the live connection for this same account and start clean; without it, use bank.replace_token to swap a token"},"bank_name":{"type":"string","description":"NACHA: receiving bank name (max 23 ASCII chars)"},"destination_routing":{"type":"string","description":"NACHA: 9-digit Immediate Destination ABA routing number"},"odfi_routing":{"type":"string","description":"NACHA: 9-digit Originating DFI ABA routing number (defaults to destination_routing)"},"immediate_origin":{"type":"string","description":"NACHA: 10-character Immediate Origin ID or 9-digit routing/EIN"},"company_id":{"type":"string","description":"NACHA: 10-character Company Identification (defaults to immediate_origin)"},"company_name":{"type":"string","description":"NACHA: originating company name (max 16 ASCII chars)"},"entry_description":{"type":"string","description":"NACHA: 10-char uppercase entry description (default VENDOR PAY)"},"default_sec_code":{"type":"string","enum":["CCD","PPD"],"description":"NACHA: default SEC code (default CCD)"},"line_ending":{"type":"string","enum":["crlf","lf"],"description":"NACHA: record line ending (default crlf)"},"balanced":{"type":"boolean","description":"NACHA: include offsetting debit entry per batch"},"offset_routing":{"type":"string","description":"NACHA: 9-digit ABA routing number for balanced offset debit"},"offset_account":{"type":"string","description":"NACHA: account number for balanced offset debit"},"offset_account_type":{"type":"string","enum":["checking","savings"],"description":"NACHA: account type for balanced offset debit"},"include_addenda":{"type":"boolean","description":"NACHA: include Type 05 addenda with invoice references"}}}"#,
    },
    CommandSpec {
        name: "bank.replace_token",
        summary: "Replace the live Mercury connection's API token with a new one, on the same connection: accepted payees and cards on file keep applying, and the webhook is re-registered. The new token must reach the same account the connection pays from; for a different account use bank.connect. Preview reads the accounts with the new token and changes nothing; commit with the returned token.",
        tier: RiskTier::Confirmed,
        person_only: true,
        permission: Permission::Admin,
        input_schema: r#"{"type":"object","required":["token"],"properties":{"token":{"type":"string"},"mode":{"type":"string","enum":["request","direct"],"description":"Also change how payments are sent; omit to keep the current way"}}}"#,
    },
    CommandSpec {
        name: "bank.get",
        summary: "The selected bank and all live connections, with capabilities (pay, read_only, setup). Ramp includes connection health, retry time and recovery actions; setup never enables payments. outbound_ips are the addresses to allow on a Mercury token used in direct mode (empty when the server wasn't told its address).",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","properties":{}}"#,
    },
    CommandSpec {
        name: "bank.disconnect",
        summary: "Disconnect a bank (the paying one by default, or provider rho for the read-only one). No new payments are sent through a disconnected paying bank; ones already sent are still tracked.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Admin,
        input_schema: r#"{"type":"object","properties":{"provider":{"type":"string","enum":["mercury","rho","ramp","nacha"]}}}"#,
    },
    CommandSpec {
        name: "bank.accounts",
        summary: "Accounts at the read-only Rho connection, with balances in cents. Empty object input; refuses when no Rho connection is live.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","properties":{}}"#,
    },
    CommandSpec {
        name: "bank.transactions",
        summary: "Transactions from the read-only Rho connection: signed amounts in cents (negative is money out), counterparty, status and posted time. Filter by account, date and search text.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","properties":{"account_id":{"type":"string"},"posted_after":{"type":"string","description":"ISO 8601, inclusive"},"posted_before":{"type":"string","description":"ISO 8601, exclusive"},"initiated_after":{"type":"string"},"initiated_before":{"type":"string"},"search":{"type":"string","description":"Counterparty, memo or note text"},"limit":{"type":"integer","minimum":1,"maximum":1000}}}"#,
    },
    CommandSpec {
        name: "bank.recipients",
        summary: "Discover existing bank payees. Ramp lists vendors first; pass recipient_id to list specific ACH instruments, masked destinations and fingerprints for vendor.propose_payee. Never guess an instrument or enter bank numbers here.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","properties":{"search":{"type":"string","description":"Part of the name"},"recipient_id":{"type":"string","format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "payment.list",
        summary: "Payments sent through the bank, newest first, or only those still waiting on the bank.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","properties":{"open":{"type":"boolean"},"limit":{"type":"integer","minimum":1,"maximum":500}}}"#,
    },
    CommandSpec {
        name: "payment.refresh",
        summary: "Ask the bank where a payment stands now and record it: sent marks the bill paid; failed, cancelled or rejected sends the bill back for release; returned reopens a paid bill. Payvy does this on its own every minute or two.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Pay,
        input_schema: r#"{"type":"object","required":["payment_id"],"properties":{"payment_id":{"type":"string","format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "payment.recheck",
        summary: "Ask the bank again about a payment recorded as failed, cancelled or rejected, and correct the record if the bank says otherwise: sent marks the bill paid, still in progress makes the payment live again so the bill can't be paid twice. Changes nothing when the bank agrees or can't be read. A person runs it.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Pay,
        input_schema: r#"{"type":"object","required":["payment_id"],"properties":{"payment_id":{"type":"string","format":"uuid"}}}"#,
    },
    // ── Cards on file ───────────────────────────────────────────────────────
    CommandSpec {
        name: "bank.cards",
        summary: "The company's cards at the connected Mercury account (last four, nickname, debit or credit, status) and which vendor each is on file with. Never a card number. Needs a token allowed to read cards.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","properties":{}}"#,
    },
    CommandSpec {
        name: "vendor.link_card",
        summary: "Record that this vendor keeps one of the company's cards on file and charges it (see bank.cards). Without po_ids it is the vendor's general card and replaces the previous general card; with po_ids it is scoped to those purchase orders (one active card per purchase order). From then on releasing a bill that resolves to a card sends no payment: the vendor charges the card, and Payvy reads the card's charges and marks a bill paid when one plainly pays it. A vendor may have several cards; a card is on file with one vendor at a time.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Pay,
        input_schema: r#"{"type":"object","required":["vendor_id","card_id"],"properties":{"vendor_id":{"type":"string","format":"uuid"},"card_id":{"type":"string","description":"The card's id at the bank, from bank.cards"},"charges_from":{"type":"string","format":"date","description":"Match charges from this day on; default 30 days ago"},"reason":{"type":"string"},"po_ids":{"type":"array","items":{"type":"string","format":"uuid"},"description":"Purchase orders of this vendor this card is scoped to; omit for the general card"}}}"#,
    },
    CommandSpec {
        name: "vendor.unlink_card",
        summary: "Stop treating a card as this vendor's card on file. Charges already seen stay; releasing its bills pays its payee again, if it has one.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Pay,
        input_schema: r#"{"type":"object","required":["vendor_id","reason"],"properties":{"vendor_id":{"type":"string","format":"uuid"},"reason":{"type":"string"},"vendor_card_id":{"type":"string","format":"uuid","description":"Which card, when the vendor has several; not needed when it has exactly one"}}}"#,
    },
    CommandSpec {
        name: "vendor.card_set_pos",
        summary: "Change which purchase orders a card on file is scoped to. An empty list makes it the vendor's general card (refused when another general card is active); a non-empty list scopes it to those of the vendor's purchase orders (one active card per purchase order). Refused while an open bill that resolves to this card is released and unpaid.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Pay,
        input_schema: r#"{"type":"object","required":["vendor_card_id","po_ids"],"properties":{"vendor_card_id":{"type":"string","format":"uuid"},"po_ids":{"type":"array","items":{"type":"string","format":"uuid"}}}}"#,
    },
    CommandSpec {
        name: "card.sync",
        summary: "Read the charges on every card on file from the bank, record them, pair each with a bill when exactly one open bill of that vendor has the same amount near the charge date, and mark cleared bills paid. Payvy does this on its own every few minutes.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Pay,
        input_schema: r#"{"type":"object","properties":{}}"#,
    },
    CommandSpec {
        name: "card.charges",
        summary: "Charges seen on cards on file, newest first, with the bill each pays. open: only those a person still has to look at (paying no bill, or paying one charged before it was released).",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","properties":{"vendor_id":{"type":"string","format":"uuid"},"open":{"type":"boolean"},"limit":{"type":"integer","minimum":1,"maximum":500}}}"#,
    },
    CommandSpec {
        name: "card.match_charge",
        summary: "Say which bill a card charge paid, when Payvy couldn't tell (two bills for the same amount, say). Same vendor and exact amount. The bill is marked paid once it is released and the charge has posted.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Pay,
        input_schema: r#"{"type":"object","required":["charge_id","bill_id"],"properties":{"charge_id":{"type":"string","format":"uuid"},"bill_id":{"type":"string","format":"uuid"},"send_remittance":{"type":"boolean","description":"Set false to not email a remittance for this payment"}}}"#,
    },
    CommandSpec {
        name: "card.dismiss_charge",
        summary: "Set aside a card charge that pays no bill (a fee, a mistake the vendor refunded), with the reason.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Pay,
        input_schema: r#"{"type":"object","required":["charge_id","reason"],"properties":{"charge_id":{"type":"string","format":"uuid"},"reason":{"type":"string"}}}"#,
    },
    // ── Documents ───────────────────────────────────────────────────────────
    CommandSpec {
        name: "document.upload",
        summary: "Add a file to the inbox: a PDF or image (PNG, JPEG, GIF, WebP, TIFF) of a bill, up to 25 MB, as base64. Its type is read from the file itself. Refused if the same file is already here, naming the existing document.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Prepare,
        input_schema: r#"{"type":"object","required":["filename","content_base64"],"properties":{"filename":{"type":"string"},"content_base64":{"type":"string","description":"The file, base64-encoded (standard alphabet)"}}}"#,
    },
    CommandSpec {
        name: "document.list",
        summary: "Documents in the inbox (default), oldest first; or filed or trashed ones, or split ones (every page moved to other documents). A document split from another has split_from: its id and filename. Each says what its latest reading found (reading: vendor and how it matched, invoice_count, invoice_numbers, total_cents, dates, failed_checks, ready; null until read) and its cover: the first page shown, for a thumbnail.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","properties":{"status":{"type":"string","enum":["inbox","filed","trashed","split"]},"limit":{"type":"integer","minimum":1,"maximum":500}}}"#,
    },
    CommandSpec {
        name: "document.get",
        summary: "A document's details, every time a model read it (newest first, with checks, the suggested bill_input, and out_of_date when its pages were rearranged since), its pages (page count of the original file, the current arrangement and version, every earlier version, and whether they are locked and why), split_from (the document it was split from) and split_into (documents split from it, with their pages), its history, and a download link to the original file valid for 15 minutes. A reading of a file with several invoices has invoices: the pages, invoice number and total of each.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","required":["document_id"],"properties":{"document_id":{"type":"string","format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "document.extract",
        summary: "Read an inbox document with the configured model: vendor, invoice number, dates, lines and total, checked against each other and matched to a vendor on file. Returns the checks, whether it is ready, and bill_input: the bill.create input it suggests, to enter as is or corrected. Nothing becomes a bill until bill.create. New documents are read automatically when the server's reader is on. Refused if the document was already read, unless again is true. The model gets the original file and, when the document is only some of its pages (split from it, or with pages hidden), is told which pages to read. When it finds several invoices in the file, the reading lists them (invoices) and fails the one_invoice check; an agent's reading then splits the file straight away into one document per invoice (split.to_read: read each next), which document.unsplit undoes. A person's reading only suggests. A document already split from another is never split again this way.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Prepare,
        input_schema: r#"{"type":"object","required":["document_id"],"properties":{"document_id":{"type":"string","format":"uuid"},"again":{"type":"boolean","description":"Read it again even though it was already read, e.g. after adding the vendor"}}}"#,
    },
    CommandSpec {
        name: "document.submit_reading",
        summary: "Submit your own agent's reading of an inbox document, for companies that read invoices with their own agent and model (Payvy makes no model call, so no reader plan is needed). Read the file yourself (document.get has a download link) and report only what is printed, in the same schema Payvy's reader fills: every field, null when not printed, amounts and dates exactly as printed, as strings. Payvy converts and checks it exactly like its own reading (arithmetic, dates, vendor on file, duplicates, several invoices in one file) and keeps it as an extraction with provider agent: same answer as document.extract, with the checks, whether it is ready, and bill_input for bill.create. A file with several invoices is split as with document.extract. Refused if the document was already read, unless again is true. Nothing becomes a bill until bill.create.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Prepare,
        input_schema: r#"{"type":"object","required":["document_id","reading"],"properties":{"document_id":{"type":"string","format":"uuid"},"reading":{"additionalProperties":false,"properties":{"account_number":{"anyOf":[{"type":"string"},{"type":"null"}],"description":"Your customer or account number with this vendor"},"amount_due":{"anyOf":[{"type":"string"},{"type":"null"}],"description":"The balance the document asks to be paid, exactly as printed (e.g. Total Due, Amount Due, Pay This Amount), or null when not printed"},"currency":{"anyOf":[{"type":"string"},{"type":"null"}],"description":"ISO 4217 code, e.g. USD"},"due_date":{"anyOf":[{"type":"string"},{"type":"null"}],"description":"YYYY-MM-DD, if printed"},"invoice_date":{"anyOf":[{"type":"string"},{"type":"null"}],"description":"YYYY-MM-DD"},"invoice_number":{"anyOf":[{"type":"string"},{"type":"null"}],"description":"The invoice or document number"},"invoices":{"description":"Only when the file holds more than one invoice: each one, with its pages (invoice pages only; never statement, remittance, terms or cover pages). Empty otherwise","items":{"additionalProperties":false,"properties":{"invoice_number":{"anyOf":[{"type":"string"},{"type":"null"}]},"pages":{"description":"Page numbers of the file, the first page is 1","items":{"type":"integer"},"type":"array"},"total":{"anyOf":[{"type":"string"},{"type":"null"}],"description":"Exactly as printed"}},"required":["pages","invoice_number","total"],"type":"object"},"type":"array"},"kind":{"enum":["invoice","statement","credit_memo","receipt","quote","other"],"type":"string"},"lines":{"description":"Line items as printed, without tax","items":{"additionalProperties":false,"properties":{"amount":{"description":"The line's total, exactly as printed; negative for a discount","type":"string"},"description":{"type":"string"}},"required":["description","amount"],"type":"object"},"type":"array"},"notes":{"anyOf":[{"type":"string"},{"type":"null"}],"description":"Anything a careful bookkeeper should know before paying, or null"},"page_kinds":{"description":"One entry per page read: the page number in the file (first page is 1) and what kind of page it is","items":{"additionalProperties":false,"properties":{"kind":{"enum":["invoice","statement","remittance","terms","cover","other"],"type":"string"},"page":{"description":"Page number of the file, the first page is 1","type":"integer"}},"required":["page","kind"],"type":"object"},"type":"array"},"payments_received":{"anyOf":[{"type":"string"},{"type":"null"}],"description":"Payments and credits since the last invoice, exactly as printed, sign included, or null when not printed"},"po_number":{"anyOf":[{"type":"string"},{"type":"null"}],"description":"Purchase order number, if printed"},"previous_balance":{"anyOf":[{"type":"string"},{"type":"null"}],"description":"A balance carried from earlier invoices, exactly as printed (e.g. Previous Balance, Balance Forward, Past Due), or null when not printed"},"service_address":{"anyOf":[{"type":"string"},{"type":"null"}],"description":"Where the work was done or the goods delivered (job site, service or delivery address), one line, if printed; not the vendor's or the bill-to address"},"subtotal":{"anyOf":[{"type":"string"},{"type":"null"}],"description":"Amount before tax, exactly as printed"},"tax":{"anyOf":[{"type":"string"},{"type":"null"}],"description":"Total tax, exactly as printed"},"terms":{"anyOf":[{"type":"string"},{"type":"null"}],"description":"Payment terms as printed, e.g. Net 30"},"total":{"anyOf":[{"type":"string"},{"type":"null"}],"description":"The charges of this invoice alone, tax included, exactly as printed; excluding any previous or past-due balance and before payments received. Often printed as Current Charges, New Charges, or Invoice Total; when the document prints only one amount, that amount"},"vendor_address":{"anyOf":[{"type":"string"},{"type":"null"}],"description":"The vendor's address, one line"},"vendor_email":{"anyOf":[{"type":"string"},{"type":"null"}],"description":"The vendor's email address, if printed"},"vendor_name":{"anyOf":[{"type":"string"},{"type":"null"}],"description":"The business the document is from"}},"required":["account_number","amount_due","currency","due_date","invoice_date","invoice_number","invoices","kind","lines","notes","page_kinds","payments_received","po_number","previous_balance","service_address","subtotal","tax","terms","total","vendor_address","vendor_email","vendor_name"],"type":"object"},"model":{"type":"string","description":"The model your agent read it with, for the record, e.g. gpt-5.1"},"again":{"type":"boolean","description":"Submit another reading even though the document was already read"}}}"#,
    },
    CommandSpec {
        name: "document.arrange",
        summary: "Set a document's page order, rotation and hidden pages in one change, as a new version of its arrangement; the original file never changes. List every page of this document once, by its page number in the original file, in the order to show them; at least one must stay visible. expected_version is the version from document.get: if someone changed the pages since, it is refused and you get the document again. Refused for a document set aside as not a bill, and once its bill has an approval or is no longer open (pages lock after approval). A bill still waiting for its first approval moves to the new version, and its history says so.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Prepare,
        input_schema: r#"{"type":"object","required":["document_id","expected_version","pages"],"properties":{"document_id":{"type":"string","format":"uuid"},"expected_version":{"type":"integer","minimum":0,"description":"pages.version from document.get; 0 while the pages were never arranged"},"pages":{"type":"array","minItems":1,"description":"Every page of this document (pages.arrangement), once each, in the order to show them","items":{"type":"object","required":["page"],"additionalProperties":false,"properties":{"page":{"type":"integer","minimum":1,"description":"The page number in the original file"},"rotation":{"type":"integer","enum":[0,90,180,270],"description":"Degrees clockwise; default 0"},"hidden":{"type":"boolean","description":"Left out of the view; it can be restored. Default false"}}}}}}"#,
    },
    CommandSpec {
        name: "document.split",
        summary: "Move groups of pages into new documents, one per group, for a file holding several invoices. Each new document is a view of the same original file (nothing is copied), shows only its pages in the order given with their rotation, records which document it came from, and is in the inbox to be read and entered. The moved pages leave this document's next arrangement version; if none are left it becomes split and leaves the inbox. expected_version is pages.version from document.get. Refused for a document set aside or locked, for a stale version, for groups that overlap, name pages this document doesn't have, or would leave a new document with nothing to show. Takes effect at once; document.unsplit undoes it.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Prepare,
        input_schema: r#"{"type":"object","required":["document_id","expected_version","groups"],"properties":{"document_id":{"type":"string","format":"uuid"},"expected_version":{"type":"integer","minimum":0,"description":"pages.version from document.get"},"groups":{"type":"array","minItems":1,"description":"One list per new document: page numbers of the original, in the order to show them","items":{"type":"array","minItems":1,"items":{"type":"integer","minimum":1}}}}}"#,
    },
    CommandSpec {
        name: "document.create_bills",
        summary: "Make a bill of each invoice in a file of several, in one request: the file is split at once (one new document per group of pages, as document.split does), and the server then reads each part and creates its bill in the background, as the person who asked. A part that reads cleanly becomes a bill; a copy of an invoice already here stacks on that bill (a resend, or a revision when the amount differs); any other part waits in To review for a person, with the reason. Pages in leftover are part of no bill and stay with this document. groups and leftover together must name every visible page once. request_id makes it safe to retry: the same request_id returns the batch already made instead of splitting again. document.get on this document shows the batch's progress (bill_batch).",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Prepare,
        input_schema: r#"{"type":"object","required":["document_id","expected_version","request_id","groups"],"properties":{"document_id":{"type":"string","format":"uuid"},"expected_version":{"type":"integer","minimum":0,"description":"pages.version from document.get"},"request_id":{"type":"string","format":"uuid","description":"A new id per request; a retry with the same id returns the same batch"},"groups":{"type":"array","minItems":1,"maxItems":200,"description":"One list per invoice, in order: page numbers of the original, in the order to show them","items":{"type":"array","minItems":1,"items":{"type":"integer","minimum":1}}},"leftover":{"type":"array","description":"Visible pages that are part of no bill; they stay with this document","items":{"type":"integer","minimum":1}}}}"#,
    },
    CommandSpec {
        name: "document.unsplit",
        summary: "Undo a split: a document split from another gives its pages back to it (in their original place where it can tell), and the other document comes back to the inbox if it had no pages left. The split document becomes split and leaves the inbox. Refused once the split document is filed with a bill or set aside, or when the document it came from is locked.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Prepare,
        input_schema: r#"{"type":"object","required":["document_id"],"properties":{"document_id":{"type":"string","format":"uuid","description":"The document that was split off"}}}"#,
    },
    CommandSpec {
        name: "document.trash",
        summary: "Take a document out of the inbox because it isn't a bill (a statement, a marketing email, a duplicate). The file is kept.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Prepare,
        input_schema: r#"{"type":"object","required":["document_id","reason"],"properties":{"document_id":{"type":"string","format":"uuid"},"reason":{"type":"string"}}}"#,
    },
    // ── Email ───────────────────────────────────────────────────────────────
    CommandSpec {
        name: "email.address",
        summary: "This organization's inbound address. Bills emailed or forwarded to it land in the document inbox; a +tag after the token is allowed (token+fuel@...). Null until a person creates one with email.new_address.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","properties":{}}"#,
    },
    CommandSpec {
        name: "email.new_address",
        summary: "Create the inbound address, or replace it if it is getting spam. The old address stops working at once, so anyone forwarding to it must switch.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Admin,
        input_schema: r#"{"type":"object","properties":{}}"#,
    },
    CommandSpec {
        name: "email.import",
        summary: "Read a raw email (an .eml file, base64) into the inbox: its PDF and image attachments become documents, including those of a forwarded email. The inbound webhook uses this too. Refused if the same email is already here. The result lists what was skipped and why.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Prepare,
        input_schema: r#"{"type":"object","required":["raw_base64"],"properties":{"raw_base64":{"type":"string","description":"The whole RFC 5322 message, base64-encoded (standard alphabet)"},"recipient":{"type":"string","description":"The address it was delivered to, if known"}}}"#,
    },
    CommandSpec {
        name: "email.list",
        summary: "Emails received, newest first: sender, subject and what was skipped.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","properties":{"limit":{"type":"integer","minimum":1,"maximum":500}}}"#,
    },
    CommandSpec {
        name: "email.get",
        summary: "One email: its details, the documents it brought in, and a 15-minute download link for the original message.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","required":["email_id"],"properties":{"email_id":{"type":"string","format":"uuid"}}}"#,
    },
    // ── Ledger ──────────────────────────────────────────────────────────────
    CommandSpec {
        name: "ledger.connect",
        summary: "Connect VisiBooks for this company (person only): its HTTPS origin, entity id and API key. The key is sealed at once and never read back; reconnecting updates the same connection, so its links stand. Confirmed, because it carries a credential.",
        tier: RiskTier::Confirmed,
        person_only: true,
        permission: Permission::Admin,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["origin","entity","api_key"],"properties":{"origin":{"type":"string"},"entity":{"type":"string"},"api_key":{"type":"string"},"post_when":{"type":"string","enum":["approval","payment"]}}}"#,
    },
    CommandSpec {
        name: "ledger.settings",
        summary: "The company's ledger connection: provider, origin, entity, when it posts (post_when), the AP account, coding defaults, the bank account map, when the catalog was last synced and the synced accounts. Never the credential. Disconnected companies read connected: false.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","additionalProperties":false,"properties":{}}"#,
    },
    CommandSpec {
        name: "ledger.configure",
        summary: "Change how the connected ledger posts (person only, confirmed): post_when (approval or payment), the AP account, coding defaults, and the map from Payvy bank connections (or payment methods) to ledger bank accounts. Map keys are validated against the company's bank connections and methods. Asking for what is already set is refused.",
        tier: RiskTier::Confirmed,
        person_only: true,
        permission: Permission::Admin,
        input_schema: r#"{"type":"object","additionalProperties":false,"properties":{"post_when":{"type":"string","enum":["approval","payment"]},"ap_account_id":{"type":["string","null"]},"defaults":{"type":"object"},"bank_account_map":{"type":"object"}}}"#,
    },
    CommandSpec {
        name: "ledger.sync",
        summary: "Read the connected ledger's accounts, periods, vendors and segments into Payvy, so bills are checked against the books before they are sent. Nothing is sent to the ledger and no vendor is linked: the result counts what changed and how many vendors are linked, have a suggested match, or have none.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Prepare,
        input_schema: r#"{"type":"object","additionalProperties":false,"properties":{}}"#,
    },
    CommandSpec {
        name: "ledger.vendor_matches",
        summary: "Each vendor's ledger vendor: the link in force, or a suggestion (the same id in another system, such as an operations system's vendor id, else the same name). Also lists the ledger's active vendors and which Payvy vendor each is linked to.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","additionalProperties":false,"properties":{}}"#,
    },
    CommandSpec {
        name: "ledger.link_vendor",
        summary: "Link a vendor to its vendor in the connected ledger (person only), or unlink it with external_id null. The ledger vendor must be in the synced catalog, active, and not linked to another vendor. Once one of the vendor's bills is posted the link can't change, because its payments must post to the same ledger vendor.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Admin,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["vendor_id","external_id"],"properties":{"vendor_id":{"type":"string","format":"uuid"},"external_id":{"type":["string","null"]}}}"#,
    },
    CommandSpec {
        name: "ledger.post_bill",
        summary: "Post one bill to the connected ledger. The same bill posted again returns the first ledger id and sends nothing. A changed bill after posting is a conflict. A rejected or void bill is refused. Preview sends nothing.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Prepare,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["bill_id"],"properties":{"bill_id":{"type":"string","format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "ledger.post_payment",
        summary: "Record one sent payment in the ledger, applied to its posted bill and drawn on the mapped ledger bank account. Payvy has already paid through the customer's bank. Preview sends nothing.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Prepare,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["payment_id"],"properties":{"payment_id":{"type":"string","format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "ledger.void",
        summary: "Void the ledger's copy of a bill. Every posted payment is voided first, oldest first, including one the bank later returned. If a payment void is refused the bill stays posted. This cannot be undone, so it asks for confirmation. Only a person with admin may do this. Preview sends nothing.",
        tier: RiskTier::Confirmed,
        person_only: true,
        permission: Permission::Admin,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["bill_id"],"properties":{"bill_id":{"type":"string","format":"uuid"}}}"#,
    },
    // ── Audit ───────────────────────────────────────────────────────────────
    CommandSpec {
        name: "event.list",
        summary: "The audit log, newest first: every change, who made it and when. Filter to one bill, vendor or proposal with entity_id, and to event kinds with kinds (1-20). With after_id, read forward instead: events with a higher id, oldest first, plus next_after_id to pass next time; events younger than a few seconds are held back so the cursor never runs ahead of commits still in flight. The margin does not cover a transaction that stays open longer than the margin: it can still be passed over, so do not rely on the feed alone; also re-read (po.get) the POs you still hold as unpaid, on a schedule. Following bill.paid or bill.payment_returned gives a bill id: bill.get names its PO allocations, and po.get by external key is the truth about payment.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Read,
        input_schema: r#"{"type":"object","properties":{"entity_id":{"type":"string","format":"uuid"},"kinds":{"type":"array","items":{"type":"string"},"minItems":1,"maxItems":20,"description":"Only these event kinds"},"after_id":{"type":"integer","minimum":0,"description":"Read forward: events with a higher id, oldest first"},"limit":{"type":"integer","minimum":1,"maximum":500}}}"#,
    },
    // ── Outgoing webhooks ───────────────────────────────────────────────────
    CommandSpec {
        name: "webhook.create",
        summary: "Register an address to be nudged when events happen (Admin, person only). The delivery lists event ids and kinds only, signed the way Mercury signs to Payvy; the secret is shown once in this result and sealed at rest. A new endpoint starts from the newest event, not the beginning of time. https only; private, loopback or link-local addresses are refused.",
        tier: RiskTier::Confirmed,
        person_only: true,
        permission: Permission::Admin,
        input_schema: r#"{"type":"object","required":["url"],"properties":{"url":{"type":"string","maxLength":2000},"kinds":{"type":"array","items":{"type":"string"},"maxItems":20,"description":"Event kinds or prefixes ending in .*; empty means every kind"}}}"#,
    },
    CommandSpec {
        name: "webhook.list",
        summary: "Webhook endpoints with health and cursor (Admin, person only). Never a secret.",
        tier: RiskTier::Read,
        person_only: true,
        permission: Permission::Admin,
        input_schema: r#"{"type":"object","properties":{}}"#,
    },
    CommandSpec {
        name: "webhook.update",
        summary: "Change a webhook's kinds or address (Admin, person only). A changed address is re-validated like a new one. Changing nothing is an error.",
        tier: RiskTier::Confirmed,
        person_only: true,
        permission: Permission::Admin,
        input_schema: r#"{"type":"object","required":["endpoint_id"],"properties":{"endpoint_id":{"type":"string","format":"uuid"},"kinds":{"type":"array","items":{"type":"string"},"maxItems":20},"url":{"type":"string","maxLength":2000}}}"#,
    },
    CommandSpec {
        name: "webhook.pause",
        summary: "Pause a webhook's deliveries (Admin, person only).",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Admin,
        input_schema: r#"{"type":"object","required":["endpoint_id"],"properties":{"endpoint_id":{"type":"string","format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "webhook.resume",
        summary: "Resume a paused or failing webhook (Admin, person only). It continues from the event it had acknowledged: nothing was lost.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Admin,
        input_schema: r#"{"type":"object","required":["endpoint_id"],"properties":{"endpoint_id":{"type":"string","format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "webhook.rotate_secret",
        summary: "Rotate a webhook's signing secret (Admin, person only). The new secret is shown once; the previous one keeps signing alongside it for 24 hours.",
        tier: RiskTier::Confirmed,
        person_only: true,
        permission: Permission::Admin,
        input_schema: r#"{"type":"object","required":["endpoint_id"],"properties":{"endpoint_id":{"type":"string","format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "webhook.delete",
        summary: "Delete a webhook endpoint (Admin, person only). Deliveries stop; the row and its history stay.",
        tier: RiskTier::Confirmed,
        person_only: true,
        permission: Permission::Admin,
        input_schema: r#"{"type":"object","required":["endpoint_id"],"properties":{"endpoint_id":{"type":"string","format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "webhook.test",
        summary: "Send one test delivery to a webhook now and report its outcome (Admin, person only). Preview sends nothing.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Admin,
        input_schema: r#"{"type":"object","required":["endpoint_id"],"properties":{"endpoint_id":{"type":"string","format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "webhook.deliveries",
        summary: "Recent delivery attempts for a webhook (Admin, person only): times, event ranges, results. Never a response body.",
        tier: RiskTier::Read,
        person_only: true,
        permission: Permission::Admin,
        input_schema: r#"{"type":"object","required":["endpoint_id"],"properties":{"endpoint_id":{"type":"string","format":"uuid"},"limit":{"type":"integer","minimum":1,"maximum":200}}}"#,
    },
    // ── Usage ───────────────────────────────────────────────────────────────
    CommandSpec {
        name: "usage.summary",
        summary: "Monthly AI extraction usage and estimated cost for this organization in UTC.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Admin,
        input_schema: r#"{"type":"object","properties":{"month":{"type":"string","pattern":"^\\d{4}-\\d{2}$","description":"UTC month as YYYY-MM; defaults to the current UTC month"}}}"#,
    },
    CommandSpec {
        name: "request_workflow.list",
        summary: "List request workflows (intake forms with approval steps): active ones, and for an Admin archived ones too. Open proposals are included for Admin people and company-wide agents, never for VendorOwner-only callers.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Request,
        input_schema: r#"{"type":"object","additionalProperties":false,"properties":{"include_archived":{"type":"boolean","description":"Admin only"}}}"#,
    },
    CommandSpec {
        name: "request_workflow.get",
        summary: "Read a request workflow's current definition; an Admin also gets its version history. Optionally the starter New Vendor template.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Request,
        input_schema: r#"{"type":"object","additionalProperties":false,"properties":{"workflow_id":{"type":"string","format":"uuid","description":"A version or family id"},"template":{"type":"string","enum":["new_vendor"],"description":"Return the starter template instead"}}}"#,
    },
    CommandSpec {
        name: "request_workflow.save",
        summary: "Save a request workflow: a new one (version 1) or a new version of an existing family, which supersedes the active version. Requests in flight keep the version they started under.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Admin,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["name","outcome","definition"],"properties":{"family_id":{"type":"string","format":"uuid","description":"Omit to create a new workflow"},"name":{"type":"string"},"description":{"type":"string"},"outcome":{"type":"string","enum":["new_vendor","existing_vendor"]},"definition":{"type":"object","additionalProperties":false,"required":["steps"],"properties":{"require_amount":{"type":"boolean"},"sections":{"type":"array","items":{"type":"object","additionalProperties":false,"required":["id","title","fields"],"properties":{"id":{"type":"string"},"title":{"type":"string"},"description":{"type":"string"},"fields":{"type":"array","items":{"type":"object","additionalProperties":false,"required":["id","label","type"],"properties":{"id":{"type":"string","description":"a-z 0-9 _ -, unique in the workflow"},"label":{"type":"string"},"help":{"type":"string"},"required":{"type":"boolean"},"type":{"type":"string","enum":["text","long_text","money","number","single_select","yes_no","date","person","file","notice"]},"options":{"type":"array","items":{"type":"string"},"description":"single_select"},"doc_kind":{"type":"string","enum":["w9","w8","order_form","sow","contract","coi","other"],"description":"file"},"text":{"type":"string","description":"notice: plain text"},"links":{"type":"array","items":{"type":"object","additionalProperties":false,"required":["label","url"],"properties":{"label":{"type":"string"},"url":{"type":"string","description":"https:// only"}}}},"show_when":{"type":"object","additionalProperties":false,"required":["field","op","value"],"properties":{"field":{"type":"string"},"op":{"type":"string","enum":["eq","neq","in","gte","lt"]},"value":{}}}}}}}}},"steps":{"type":"array","minItems":1,"items":{"type":"object","additionalProperties":false,"required":["id","label"],"properties":{"id":{"type":"string"},"label":{"type":"string"},"approvers":{"type":"array","items":{"type":"string"},"description":"actors who review this step; empty means any Admin or Payment releaser"},"require":{"type":"string","enum":["any","all"]},"min_amount_cents":{"type":"integer","minimum":0,"description":"requests expecting less skip the step"},"when":{"type":"object","additionalProperties":false,"required":["field","op","value"],"properties":{"field":{"type":"string"},"op":{"type":"string","enum":["eq","neq","in","gte","lt"]},"value":{}}}}}},"complete":{"type":"object","additionalProperties":false,"properties":{"mode":{"type":"string","enum":["auto","manual"]},"require_w9":{"type":"boolean"}}}}}}}"#,
    },
    CommandSpec {
        name: "request_workflow.propose",
        summary: "Propose a request workflow definition for an Admin to review. Agents with prepare scope and Admin people can propose; nothing becomes active until an Admin accepts it with request_workflow.accept.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Admin,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["name","outcome","definition"],"properties":{"family_id":{"type":"string","format":"uuid","description":"Omit to create a new workflow"},"name":{"type":"string"},"description":{"type":"string"},"reason":{"type":"string","description":"Why, for the Admin reviewing it"},"outcome":{"type":"string","enum":["new_vendor","existing_vendor"]},"definition":{"type":"object","additionalProperties":false,"required":["steps"],"properties":{"require_amount":{"type":"boolean"},"sections":{"type":"array","items":{"type":"object","additionalProperties":false,"required":["id","title","fields"],"properties":{"id":{"type":"string"},"title":{"type":"string"},"description":{"type":"string"},"reason":{"type":"string","description":"Why, for the Admin reviewing it"},"fields":{"type":"array","items":{"type":"object","additionalProperties":false,"required":["id","label","type"],"properties":{"id":{"type":"string","description":"a-z 0-9 _ -, unique in the workflow"},"label":{"type":"string"},"help":{"type":"string"},"required":{"type":"boolean"},"type":{"type":"string","enum":["text","long_text","money","number","single_select","yes_no","date","person","file","notice"]},"options":{"type":"array","items":{"type":"string"},"description":"single_select"},"doc_kind":{"type":"string","enum":["w9","w8","order_form","sow","contract","coi","other"],"description":"file"},"text":{"type":"string","description":"notice: plain text"},"links":{"type":"array","items":{"type":"object","additionalProperties":false,"required":["label","url"],"properties":{"label":{"type":"string"},"url":{"type":"string","description":"https:// only"}}}},"show_when":{"type":"object","additionalProperties":false,"required":["field","op","value"],"properties":{"field":{"type":"string"},"op":{"type":"string","enum":["eq","neq","in","gte","lt"]},"value":{}}}}}}}}},"steps":{"type":"array","minItems":1,"items":{"type":"object","additionalProperties":false,"required":["id","label"],"properties":{"id":{"type":"string"},"label":{"type":"string"},"approvers":{"type":"array","items":{"type":"string"},"description":"actors who review this step; empty means any Admin or Payment releaser"},"require":{"type":"string","enum":["any","all"]},"min_amount_cents":{"type":"integer","minimum":0,"description":"requests expecting less skip the step"},"when":{"type":"object","additionalProperties":false,"required":["field","op","value"],"properties":{"field":{"type":"string"},"op":{"type":"string","enum":["eq","neq","in","gte","lt"]},"value":{}}}}}},"complete":{"type":"object","additionalProperties":false,"properties":{"mode":{"type":"string","enum":["auto","manual"]},"require_w9":{"type":"boolean"}}}}}}}"#,
    },
    CommandSpec {
        name: "request_workflow.accept",
        summary: "Accept a request workflow proposal, making its exact definition the active version. The proposal is re-validated before anything is created. Admin, person-only.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Admin,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["proposal_id"],"properties":{"proposal_id":{"type":"string","format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "request_workflow.decline",
        summary: "Decline a request workflow proposal, with an optional reason. Admin, person-only.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Admin,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["proposal_id"],"properties":{"proposal_id":{"type":"string","format":"uuid"},"reason":{"type":"string"}}}"#,
    },
    CommandSpec {
        name: "request_workflow.archive",
        summary: "Archive a request workflow so no new requests start under it. Requests in flight finish under their pinned version.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Admin,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["workflow_id"],"properties":{"workflow_id":{"type":"string","format":"uuid","description":"A version or family id"}}}"#,
    },
    CommandSpec {
        name: "request.people",
        summary: "List people by actor and name only, for owner and person fields.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Request,
        input_schema: r#"{"type":"object","additionalProperties":false,"properties":{}}"#,
    },
    CommandSpec {
        name: "request.create",
        summary: "Start a request under a workflow's active version, as a draft. A person may pass submit: true to submit it at once; an agent only prepares drafts.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Request,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["workflow_id"],"properties":{"workflow_id":{"type":"string","format":"uuid"},"core":{"type":"object","additionalProperties":false,"description":"Built-in fields. Never bank routing or account numbers: the vendor gives those through the payee invite.","properties":{"owner_actor":{"type":"string","description":"Who owns the vendor relationship; defaults to the requester"},"purpose":{"type":"string"},"expected_amount_cents":{"type":"integer","minimum":0},"spend_kind":{"type":"string","enum":["one_time","recurring"]},"vendor_name":{"type":"string","description":"new_vendor"},"email":{"type":"string","description":"new_vendor: billing / remittance email"},"phone":{"type":"string"},"website":{"type":"string"},"terms_days":{"type":"integer","minimum":0,"maximum":365},"account_number":{"type":"string","description":"The customer number the vendor bills you under (not a bank account)"},"preferred_method":{"type":"string","enum":["ach","check","domestic_wire","card","other"]},"vendor_id":{"type":"string","format":"uuid","description":"existing_vendor: the vendor"}}},"answers":{"type":"object","description":"Custom field id to answer","additionalProperties":true},"submit":{"type":"boolean"}}}"#,
    },
    CommandSpec {
        name: "request.update",
        summary: "Change a draft's or sent-back request's answers. Fields left out keep their value; null clears one.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Request,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["request_id"],"properties":{"request_id":{"type":"string","format":"uuid"},"core":{"type":"object","additionalProperties":false,"description":"Built-in fields. Never bank routing or account numbers: the vendor gives those through the payee invite.","properties":{"owner_actor":{"type":"string","description":"Who owns the vendor relationship; defaults to the requester"},"purpose":{"type":"string"},"expected_amount_cents":{"type":"integer","minimum":0},"spend_kind":{"type":"string","enum":["one_time","recurring"]},"vendor_name":{"type":"string","description":"new_vendor"},"email":{"type":"string","description":"new_vendor: billing / remittance email"},"phone":{"type":"string"},"website":{"type":"string"},"terms_days":{"type":"integer","minimum":0,"maximum":365},"account_number":{"type":"string","description":"The customer number the vendor bills you under (not a bank account)"},"preferred_method":{"type":"string","enum":["ach","check","domestic_wire","card","other"]},"vendor_id":{"type":"string","format":"uuid","description":"existing_vendor: the vendor"}}},"answers":{"type":"object","description":"Custom field id to answer","additionalProperties":true}}}"#,
    },
    CommandSpec {
        name: "request.upload_document",
        summary: "Attach a file (PDF or image) to a draft or sent-back request, for one of its file fields or as another document.",
        tier: RiskTier::Routine,
        person_only: false,
        permission: Permission::Request,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["request_id","filename","content_base64","kind"],"properties":{"request_id":{"type":"string","format":"uuid"},"filename":{"type":"string"},"content_base64":{"type":"string"},"kind":{"type":"string","enum":["w9","w8","order_form","sow","contract","coi","other"]},"field_id":{"type":"string","description":"The file field it answers"}}}"#,
    },
    CommandSpec {
        name: "request.submit",
        summary: "Submit your draft, or resubmit a request sent back to you (approvals start over). Checks every required visible field and upload.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Request,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["request_id"],"properties":{"request_id":{"type":"string","format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "request.withdraw",
        summary: "Withdraw your own draft or open request.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Request,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["request_id"],"properties":{"request_id":{"type":"string","format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "request.list",
        summary: "List requests: yours, those you review, and for company-wide roles every submitted request.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Request,
        input_schema: r#"{"type":"object","additionalProperties":false,"properties":{"lifecycle":{"type":"string","enum":["draft","submitted","sent_back","completed","declined","withdrawn"]},"mine":{"type":"boolean","description":"Only requests you asked for or own"},"limit":{"type":"integer","minimum":1,"maximum":500}}}"#,
    },
    CommandSpec {
        name: "request.get",
        summary: "Read one request: answers, attachments, approval progress, who may act, and (for company-wide roles) possible duplicate vendors.",
        tier: RiskTier::Read,
        person_only: false,
        permission: Permission::Request,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["request_id"],"properties":{"request_id":{"type":"string","format":"uuid"}}}"#,
    },
    CommandSpec {
        name: "request.approve",
        summary: "Approve the step a request is on. You must be eligible for that step and not its requester. With an automatic final step, the last approval runs the outcome.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Request,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["request_id","step_id"],"properties":{"request_id":{"type":"string","format":"uuid"},"step_id":{"type":"string","description":"The active step, so a stale screen can't approve the wrong one"},"note":{"type":"string"}}}"#,
    },
    CommandSpec {
        name: "request.complete",
        summary: "Complete an approved request: create the new vendor (optionally adjusting name, email and terms) or file the documents with the existing vendor.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Pay,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["request_id"],"properties":{"request_id":{"type":"string","format":"uuid"},"vendor_name":{"type":"string"},"email":{"type":"string"},"terms_days":{"type":"integer","minimum":0,"maximum":365},"owner_approves_bills":{"type":"boolean","description":"Give the vendor a bill workflow whose first step is its owner's approval"}}}"#,
    },
    CommandSpec {
        name: "request.send_back",
        summary: "Send the request back to its requester for changes, with a note. Resubmitting starts approvals over.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Request,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["request_id","note"],"properties":{"request_id":{"type":"string","format":"uuid"},"note":{"type":"string"}}}"#,
    },
    CommandSpec {
        name: "request.decline",
        summary: "Decline a request, with a reason. It closes for good.",
        tier: RiskTier::Routine,
        person_only: true,
        permission: Permission::Request,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["request_id","reason"],"properties":{"request_id":{"type":"string","format":"uuid"},"reason":{"type":"string"}}}"#,
    },
];

/// Cross-company commands exposed only on `/operator/commands/*` to the
/// environment-configured operator service credential (never to company keys,
/// sessions, MCP, or the browser client).
#[derive(Debug, Clone, Copy, Serialize)]
pub struct OperatorCommandSpec {
    pub name: &'static str,
    pub summary: &'static str,
    pub tier: RiskTier,
    pub input_schema: &'static str,
}

pub const OPERATOR_COMMANDS: &[OperatorCommandSpec] = &[
    OperatorCommandSpec {
        name: "org.create",
        summary: "Create a company, its first Admin person, and built-in company defaults in one transaction. Idempotent on idempotency_key when parameters match.",
        tier: RiskTier::Routine,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["idempotency_key","name","admin_email","admin_name"],"properties":{"idempotency_key":{"type":"string","minLength":1,"maxLength":255,"description":"Caller-supplied idempotency key; retrying with the same key and inputs returns the created organization"},"name":{"type":"string","minLength":1,"maxLength":100,"description":"Company display name"},"admin_email":{"type":"string","format":"email","description":"Email address of the first Admin"},"admin_name":{"type":"string","minLength":1,"maxLength":200,"description":"Full name of the first Admin"},"admin_actor":{"type":"string","description":"Optional actor handle (a-z 0-9 . _ -); defaults to the normalized local part of admin_email"},"send_sign_in_link":{"type":"boolean","description":"Email the first Admin a sign-in link that opens in the new company. Sent only when the company is created, never on a replay; the result's sign_in_link says sent (queued), not_sent, not_configured or failed; the company is created either way, and the person can ask for a link on the sign-in page"},"welcome_note":{"type":"string","maxLength":500,"description":"Optional plain text for the welcome email that carries the sign-in link, as its own paragraph: what the operator wants a new company to know, such as trial or plan terms, which this server states none of. At most 500 characters after trimming (longer is refused, invalid_input); line breaks allowed, other control characters refused; never rendered as HTML or links; not stored. Used only when the company is created and send_sign_in_link is true"}}}"#,
    },
    OperatorCommandSpec {
        name: "org.list",
        summary: "List all organizations with creation timestamps and active member counts.",
        tier: RiskTier::Read,
        input_schema: r#"{"type":"object","additionalProperties":false,"properties":{"limit":{"type":"integer","minimum":1,"maximum":500,"description":"Maximum organizations to return (default 500)"}}}"#,
    },
    OperatorCommandSpec {
        name: "usage.summary",
        summary: "Monthly AI extraction usage and estimated cost across all organizations (or one organization when org_id is given) in UTC.",
        tier: RiskTier::Read,
        input_schema: r#"{"type":"object","additionalProperties":false,"properties":{"month":{"type":"string","pattern":"^\\d{4}-\\d{2}$","description":"UTC month as YYYY-MM; defaults to the current UTC month"},"org_id":{"type":"string","format":"uuid","description":"Optional single organization filter"}}}"#,
    },
    OperatorCommandSpec {
        name: "entitlement.set",
        summary: "Set what a company's plan allows: reader (Payvy's built-in invoice reader) and payments (new payments through the bank). Applies only when version is higher than the stored one; the same version with the same values is a replay and changes nothing; a lower version is refused.",
        tier: RiskTier::Routine,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["org_id","reader","payments","version"],"properties":{"org_id":{"type":"string","format":"uuid","description":"The company"},"reader":{"type":"boolean","description":"Payvy's built-in reader may read this company's documents"},"payments":{"type":"boolean","description":"This company may release or auto-pay bills through its bank"},"version":{"type":"integer","minimum":1,"description":"Must be higher than the stored version; the caller's own ordering (e.g. a Stripe event time)"}}}"#,
    },
    OperatorCommandSpec {
        name: "entitlement.get",
        summary: "A company's stored entitlement and what is in force, in hosted mode (no stored entitlement means provisional: reader and payments off).",
        tier: RiskTier::Read,
        input_schema: r#"{"type":"object","additionalProperties":false,"required":["org_id"],"properties":{"org_id":{"type":"string","format":"uuid","description":"The company"}}}"#,
    },
];

pub fn find(name: &str) -> Option<&'static CommandSpec> {
    COMMANDS.iter().find(|c| c.name == name)
}

pub fn find_operator(name: &str) -> Option<&'static OperatorCommandSpec> {
    OPERATOR_COMMANDS.iter().find(|c| c.name == name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    #[test]
    fn names_are_unique() {
        for (i, a) in COMMANDS.iter().enumerate() {
            assert!(
                COMMANDS[i + 1..].iter().all(|b| b.name != a.name),
                "duplicate command {}",
                a.name
            );
        }
    }

    #[test]
    fn every_input_schema_is_a_json_object_schema() {
        for c in COMMANDS {
            let v: Value =
                serde_json::from_str(c.input_schema).unwrap_or_else(|e| panic!("{}: {e}", c.name));
            assert_eq!(v["type"], "object", "{}", c.name);
        }
    }

    #[test]
    fn operator_commands_have_unique_names_and_object_schemas() {
        for (i, a) in OPERATOR_COMMANDS.iter().enumerate() {
            assert!(
                OPERATOR_COMMANDS[i + 1..].iter().all(|b| b.name != a.name),
                "duplicate operator command {}",
                a.name
            );
            let v: Value =
                serde_json::from_str(a.input_schema).unwrap_or_else(|e| panic!("{}: {e}", a.name));
            assert_eq!(v["type"], "object", "{}", a.name);
        }
    }

    #[test]
    fn an_agents_reading_is_asked_for_in_the_readers_own_schema() {
        let spec = COMMANDS
            .iter()
            .find(|c| c.name == "document.submit_reading")
            .unwrap();
        let input: serde_json::Value = serde_json::from_str(spec.input_schema).unwrap();
        assert_eq!(
            input["properties"]["reading"],
            crate::extraction::schema(),
            "document.submit_reading must ask for exactly what Payvy's reader fills: copy extraction::schema() into its input_schema"
        );
    }

    #[test]
    fn shared_reads_are_available_to_agents() {
        for c in COMMANDS.iter().filter(|c| c.tier == RiskTier::Read) {
            // A pending OAuth grant belongs to the initiating person, not an
            // organization-wide connection. Its setup discovery is private.
            // Webhook endpoints are the same kind of exception: where a
            // company's activity is sent is an Admin's decision, so even
            // reading them is a person's.
            assert_eq!(
                c.person_only,
                matches!(
                    c.name,
                    "bank.authorization" | "webhook.list" | "webhook.deliveries"
                ),
                "{}",
                c.name
            );
        }
    }

    #[test]
    fn step_schema_matches_the_domain() {
        let v: Value =
            serde_json::from_str(find("workflow.propose").unwrap().input_schema).unwrap();
        let step = &v["properties"]["workflow"]["properties"]["steps"]["items"];
        let types: Vec<&str> = step["properties"]["type"]["enum"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t.as_str().unwrap())
            .collect();
        // Every listed type parses as a step with only its own fields...
        for (ty, extra) in [
            ("approve", serde_json::json!({})),
            ("hold", serde_json::json!({"days": 1})),
            ("wait_for", serde_json::json!({"signal": "x"})),
            ("pay", serde_json::json!({})),
        ] {
            assert!(types.contains(&ty), "{ty} missing from the schema");
            let mut s = extra;
            s["id"] = "a".into();
            s["type"] = ty.into();
            serde_json::from_value::<crate::workflow::Step>(s)
                .unwrap_or_else(|e| panic!("{ty}: {e}"));
        }
        // ...and nothing else is listed.
        assert_eq!(types.len(), 4);
    }
}
