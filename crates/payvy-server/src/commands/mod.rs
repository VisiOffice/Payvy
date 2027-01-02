//! Command dispatch. REST and MCP both land here, so every caller gets the
//! same validation, risk tiers, events and errors. Handlers live one module
//! per area; the registry itself is `payvy_domain::commands::COMMANDS`.

mod airwallex;
mod airwallex_beneficiaries;
mod approval_rules;
mod auto_pay;
mod bank;
mod bill_batches;
mod bill_messages;
mod billing;
mod bills;
mod cards;
mod credits;
mod custom_fields;
mod document_merge;
mod documents;
mod email;
pub(crate) mod events;
mod extract;
mod inbox;
mod invoice_reviews;
mod ledger;
mod reading;
mod reading_files;
mod sites;

async fn record_key_use(
    cx: &mut Cx<'_>,
    key_id: Uuid,
    vendor_id: Uuid,
    command: &str,
) -> Result<(), CommandError> {
    if store::vendor_api_keys::claim_use_record(&mut cx.tx, cx.org, key_id, command, cx.now).await?
    {
        cx.emit(
            "vendor_api_key.used",
            vendor_id,
            json!({ "vendor_id": vendor_id, "key_id": key_id, "command": command,
                    "covers": "this hour" }),
        )
        .await?;
    }
    Ok(())
}

/// The ledger worker runs queued posting jobs (see `ledger_jobs`).
pub use ledger::{AuthSnapshot, JobFailure, JobOutcome, execute_job, pause_on_auth_loss};
mod ledger_oauth;
pub use ledger_oauth::{FreshAccess, Registry as LedgerOAuthRegistry, access_token_for_connection};
pub(crate) use nacha::batch_file_purpose as nacha_batch_file_purpose;
pub(crate) use org::valid_name as valid_org_name;
pub(crate) use people::valid_actor;
pub(crate) use vendor_documents::tax_form;
mod agents;
pub(crate) mod connections;
mod nacha;
mod notifications;
mod org;
mod payee_invites;
mod payments;
pub(crate) mod people;
mod portal_commands;
mod portal_preview;
pub use portal_preview::{PREVIEW_HEADER, preview_actor};
mod portal_messages;
pub mod portal_payee;
mod portal_uploads;
pub(crate) mod provider;
mod purchase_orders;
mod ramp;
mod ramp_health;
mod reader_key;
mod remittances;
mod request_notifications;
mod requests;
mod rules;
mod sso;
mod suite;
mod usage;
mod vendor_api_keys;
mod vendor_contacts;
mod vendor_documents;
mod vendor_groups;
mod vendors;
mod webhooks;
mod workflows;

use axum::http::StatusCode;
use chrono::{DateTime, Utc};
use payvy_domain::calendar;
use payvy_domain::commands::{self, RiskTier};
use payvy_store::{self as store, ActorKind, Tx};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{Actor, AppState};

#[derive(Debug, thiserror::Error)]
pub enum CommandError {
    #[error("unknown command {0}")]
    Unknown(String),
    #[error("invalid input: {0}")]
    Invalid(String),
    #[error("vendor reference was not found in the invoice text")]
    ReferenceNotPrinted,
    #[error("{0} not found")]
    NotFound(&'static str),
    #[error("{0}")]
    Conflict(String),
    #[error(
        "{0} needs confirmation: call it in preview mode, then commit with the confirm_token it returns"
    )]
    NeedsConfirmation(&'static str),
    #[error("{0}")]
    BadToken(String),
    #[error("only a person can run {0}; an agent can prepare it, and a person signs off")]
    PersonOnly(&'static str),
    #[error("{0}")]
    Forbidden(String),
    #[error("{0}")]
    NotConfigured(&'static str),
    /// The company's hosted plan doesn't include this (`entitlements.rs`).
    #[error("{0}")]
    NotEntitled(&'static str),
    /// Too many of something in a while (a vendor's daily uploads).
    #[error("{0}")]
    RateLimited(String),
    /// The customer's bank refused or didn't answer.
    #[error("{0}")]
    Bank(String),
    /// The hosted management app refused or didn't answer (`billing.*`).
    #[error("{0}")]
    Billing(String),
    /// The organisation directory refused or didn't answer (`suite.*`).
    #[error("{0}")]
    Directory(String),
    /// A ledger refusal with the stable code a person acts on. The link row
    /// is kept: `run` commits this error instead of rolling it back.
    #[error("{detail}")]
    Ledger { code: &'static str, detail: String },
    #[error(transparent)]
    Internal(#[from] anyhow::Error),
}

impl CommandError {
    pub fn code(&self) -> &'static str {
        match self {
            CommandError::Unknown(_) => "unknown_command",
            CommandError::Invalid(_) => "invalid_input",
            CommandError::ReferenceNotPrinted => "reference_not_printed",
            CommandError::NotFound(_) => "not_found",
            CommandError::Conflict(_) => "conflict",
            CommandError::NeedsConfirmation(_) => "needs_confirmation",
            CommandError::BadToken(_) => "bad_confirm_token",
            CommandError::PersonOnly(_) => "person_only",
            CommandError::Forbidden(_) => "forbidden",
            CommandError::NotConfigured(_) => "not_configured",
            CommandError::NotEntitled(_) => "not_entitled",
            CommandError::RateLimited(_) => "rate_limited",
            CommandError::Bank(_) => "bank_error",
            CommandError::Billing(_) => "billing_error",
            CommandError::Directory(_) => "directory_error",
            CommandError::Ledger { code, .. } => code,
            CommandError::Internal(_) => "internal",
        }
    }

    /// The sync log is the point of a ledger refusal, so its row is committed.
    fn persists(&self) -> bool {
        matches!(self, CommandError::Ledger { .. })
    }

    pub fn status(&self) -> StatusCode {
        match self {
            CommandError::Unknown(_) | CommandError::NotFound(_) => StatusCode::NOT_FOUND,
            CommandError::Invalid(_) | CommandError::ReferenceNotPrinted => {
                StatusCode::UNPROCESSABLE_ENTITY
            }
            CommandError::Conflict(_)
            | CommandError::NeedsConfirmation(_)
            | CommandError::BadToken(_) => StatusCode::CONFLICT,
            CommandError::PersonOnly(_)
            | CommandError::Forbidden(_)
            | CommandError::NotEntitled(_) => StatusCode::FORBIDDEN,
            CommandError::NotConfigured(_) => StatusCode::SERVICE_UNAVAILABLE,
            CommandError::RateLimited(_) => StatusCode::TOO_MANY_REQUESTS,
            CommandError::Bank(_) | CommandError::Billing(_) | CommandError::Directory(_) => {
                StatusCode::BAD_GATEWAY
            }
            CommandError::Ledger { code, .. } => match *code {
                "conflict" => StatusCode::CONFLICT,
                "needs_auth" | "concurrency" | "timeout" => StatusCode::SERVICE_UNAVAILABLE,
                _ => StatusCode::UNPROCESSABLE_ENTITY,
            },
            CommandError::Internal(_) => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }
}

#[derive(Debug, Clone)]
pub enum Mode {
    /// Run the command and describe the effect, then roll everything back.
    Preview,
    Commit {
        confirm_token: Option<String>,
    },
}

/// Builds a `Cx` for system-initiated actions inside an existing RLS-scoped
/// transaction (such as directory membership revocations), so they execute the
/// exact same domain checks and event recording as command handlers.
pub(crate) async fn system_cx<'a>(
    state: &'a AppState,
    mut tx: store::Tx,
    org: Uuid,
    actor: &'a Actor,
    now: chrono::DateTime<chrono::Utc>,
) -> anyhow::Result<Cx<'a>> {
    let company = Cx::load_company(&mut tx, org, false)
        .await
        .map_err(|e| anyhow::anyhow!("load company for system cx: {e}"))?;
    Ok(Cx {
        company,
        tx,
        roles: Vec::new(),
        store: &state.store,
        org,
        actor,
        now,
        clock: &state.clock,
        events: Vec::new(),
        card_updates: Default::default(),
        mail_after_commit: Vec::new(),
        ledger_oauth_revokes_after_commit: Vec::new(),
        people_preflight: people::Preflight::None,
        seat_after_commit: None,
        extraction_claim: None,
        bill_inputs: None,
        auto_pay_holds: None,
        rule_cache: None,
        preview: false,
        storage: state.storage.as_deref(),
        inbound_domain: state.inbound.as_ref().map(|i| i.domain.as_str()),
        extractor: state.extractor.as_deref(),
        reader_key_origin: state.reader_key_origin.as_deref(),
        bank: state.bank.as_deref(),
        nacha_vault: state.nacha_vault.as_deref(),
        auth: state.auth.as_deref(),
        ledger: state.ledger.as_deref(),
        ledger_oauth: &state.ledger_oauth,
        hosted: state.hosted,
        billing: state.billing.as_deref(),
        txt_resolver: state.txt_resolver.as_ref(),
        portal: state.portal.as_deref(),
        scanner: state.scanner.as_deref(),
        office_converter: state.office_converter.as_deref(),
        confirm: &state.confirm,
        app_state: state,
        suite: state.suite.as_deref(),
        directory: state.directory.as_deref(),
        membership_cache: &state.membership_cache,
    })
}

/// Runs the registered `suite.create_company` command for a verified shared
/// sign-in person who does not belong to any Payvy company yet (after
/// `/auth/suite/create-company` has atomically consumed their single-use choice
/// ticket). Enforces the registry spec (`person_only`) and runs the exact same
/// handler and event recording as `commands::run("suite.create_company")`.
pub async fn run_suite_create_company(
    state: &AppState,
    actor: &Actor,
    owner_email: &str,
    owner_name: Option<&str>,
    input: Value,
) -> Result<Value, CommandError> {
    let spec = commands::find("suite.create_company")
        .ok_or_else(|| CommandError::Unknown("suite.create_company".to_owned()))?;
    if spec.person_only && actor.kind != ActorKind::Person {
        return Err(CommandError::PersonOnly(spec.name));
    }
    let parsed: suite::CreateCompany = parse(&input)?;
    let (result, events) =
        suite::execute_create_company(state, actor, owner_email, owner_name, parsed, false).await?;
    Ok(json!({
        "command": spec.name,
        "mode": "commit",
        "result": result,
        "events": events,
    }))
}

/// Runs one command. A commit returns the resulting state and the events it
/// appended; a write that changes nothing is an error, never a bare success.
pub async fn run(
    state: &AppState,
    actor: &Actor,
    name: &str,
    mut input: Value,
    mode: Mode,
) -> Result<Value, CommandError> {
    // A set of bills is the same input in any order: canonicalize
    // before the confirm token is issued or checked, so a preview's
    // token commits the same set reordered (and no other).
    if matches!(name, "bill.release_together" | "nacha.batch_create")
        && let Some(ids) = input.get_mut("bill_ids").and_then(|v| v.as_array_mut())
    {
        ids.sort_by(|a, b| a.as_str().cmp(&b.as_str()));
    }
    if name == "suite.link"
        && let Some(emails) = input
            .get_mut("acknowledge_unmatched_emails")
            .and_then(|v| v.as_array_mut())
    {
        let mut normalized: Vec<String> = emails
            .iter()
            .filter_map(|v| v.as_str())
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .collect();
        normalized.sort();
        normalized.dedup();
        *emails = normalized.into_iter().map(Value::String).collect();
    }
    let Some(spec) = commands::find(name) else {
        if commands::find_operator(name).is_some() {
            return Err(CommandError::Forbidden(format!(
                "{name} requires the operator credential"
            )));
        }
        return Err(CommandError::Unknown(name.to_owned()));
    };
    // The vendor portal is its own world (`permissions::allowed` holds the
    // same line): a vendor contact runs only `portal.*`, and nobody else does.
    let portal_command = spec.permission == payvy_domain::permissions::Permission::Portal;
    if matches!(actor.kind, ActorKind::VendorContact | ActorKind::VendorKey) && !portal_command {
        return Err(CommandError::Forbidden(format!(
            "{} isn't a vendor portal command",
            spec.name
        )));
    }
    if portal_command && actor.preview_vendor().is_some() {
        // A person previewing a vendor's portal: the listed reads only,
        // previewed or committed. A portal command added later is refused
        // here until it is listed.
        if !commands::PORTAL_PREVIEW_COMMANDS.contains(&spec.name) {
            return Err(CommandError::Forbidden(portal_preview::READ_ONLY.into()));
        }
    } else if portal_command
        && !matches!(actor.kind, ActorKind::VendorContact | ActorKind::VendorKey)
    {
        return Err(CommandError::Forbidden(format!(
            "{} runs only in a vendor contact's portal session or with its vendor's read-only API key",
            spec.name
        )));
    }
    if spec.person_only && actor.kind != ActorKind::Person {
        return Err(CommandError::PersonOnly(spec.name));
    }
    let preview = matches!(mode, Mode::Preview);
    // Outbound directory calls for linked-company people commands run before
    // opening the locked transaction so no advisory lock is ever held across HTTP.
    let people_preflight = people::preflight(state, actor, spec.name, &input, preview).await?;
    let mut tx = if matches!(name, "bill.list" | "inbox.get") {
        state.store.begin_list(actor.org_id).await?
    } else {
        state.store.begin(actor.org_id).await?
    };
    if matches!(
        name,
        "person.add"
            | "person.remove"
            | "person.set_roles"
            | "person.grant_cancel"
            | "person.invite"
    ) {
        // Lock suite before roles/people to match `commands::suite::link` and
        // serialize person/grant commits against break-glass `operator::disable_suite`.
        store::suite::lock_suite(&mut tx, actor.org_id).await?;
        store::lock_roles(&mut tx, actor.org_id).await?;
    }
    let roles = crate::permissions::roles(&mut tx, actor).await?;
    if !crate::permissions::allowed(actor, &roles, spec) {
        if actor.is_read_only() {
            return Err(CommandError::Forbidden(format!(
                "{} requires the prepare scope (this connection is read-only)",
                spec.name
            )));
        }
        return Err(CommandError::Forbidden(format!(
            "{} requires the {} role",
            spec.name,
            spec.permission.label()
        )));
    }
    let tier = spec.tier_for(&input);
    match (tier, &mode) {
        (
            RiskTier::Confirmed,
            Mode::Commit {
                confirm_token: None,
            },
        ) => {
            return Err(CommandError::NeedsConfirmation(spec.name));
        }
        (
            RiskTier::Confirmed,
            Mode::Commit {
                confirm_token: Some(t),
            },
        ) => {
            state
                .confirm
                .check(t, actor.org_id, spec.name, &input)
                .map_err(CommandError::BadToken)?;
        }
        _ => {}
    }

    if let Mode::Commit {
        confirm_token: Some(t),
    } = &mode
        && tier == RiskTier::Confirmed
        && !store::consume_confirm_token(&mut tx, actor.org_id, t, spec.name).await?
    {
        return Err(CommandError::BadToken(
            "confirm_token was already used. Preview again.".into(),
        ));
    }
    let company = Cx::load_company(
        &mut tx,
        actor.org_id,
        matches!(name, "org.update" | "org.set_time_zone"),
    )
    .await?;
    let mut cx = Cx {
        company,
        tx,
        roles,
        store: &state.store,
        org: actor.org_id,
        actor,
        now: (state.clock)(),
        clock: &state.clock,
        events: Vec::new(),
        card_updates: Default::default(),
        mail_after_commit: Vec::new(),
        ledger_oauth_revokes_after_commit: Vec::new(),
        people_preflight,
        seat_after_commit: None,
        extraction_claim: None,
        bill_inputs: None,
        auto_pay_holds: None,
        rule_cache: None,
        preview,
        storage: state.storage.as_deref(),
        inbound_domain: state.inbound.as_ref().map(|i| i.domain.as_str()),
        extractor: state.extractor.as_deref(),
        reader_key_origin: state.reader_key_origin.as_deref(),
        bank: state.bank.as_deref(),
        nacha_vault: state.nacha_vault.as_deref(),
        auth: state.auth.as_deref(),
        ledger: state.ledger.as_deref(),
        ledger_oauth: &state.ledger_oauth,
        hosted: state.hosted,
        billing: state.billing.as_deref(),
        txt_resolver: state.txt_resolver.as_ref(),
        portal: state.portal.as_deref(),
        scanner: state.scanner.as_deref(),
        office_converter: state.office_converter.as_deref(),
        confirm: &state.confirm,
        app_state: state,
        suite: state.suite.as_deref(),
        directory: state.directory.as_deref(),
        membership_cache: &state.membership_cache,
    };
    // Serialize credit balance decisions and release before locking bill rows.
    if matches!(
        name,
        "credit.apply" | "credit.unapply" | "credit.void" | "bill.reject" | "bill.void"
    ) {
        store::purchase_orders::lock_outside_payments(&mut cx.tx, cx.org).await?;
    } else if matches!(name, "bill.create" | "bill.dispute" | "bill.mark_paid") {
        store::cards::funding::lock_payments_if_funded(&mut cx.tx, cx.org).await?;
    }
    let result = match execute(&mut cx, spec.name, &input) {
        Ok(fut) => fut.await,
        Err(err) => Err(err),
    };
    let result = match result {
        Ok(mut value) => cards::limits::flush(&mut cx, &mut value)
            .await
            .map(|()| value),
        Err(e) => Err(e),
    };
    // What a vendor's API key read is on the record, under the key's own
    // actor, in the same transaction as the read.
    // Once an hour per key and command: an outside system polling must not
    // be able to fill the company's events or nudge its webhooks at will.
    let result = match (result, actor.vendor_key_id, &actor.portal) {
        (Ok(value), Some(key_id), Some(access)) if !preview => {
            match record_key_use(&mut cx, key_id, access.vendor_id, spec.name).await {
                Ok(()) => Ok(value),
                Err(e) => Err(e),
            }
        }
        (result, _, _) => result,
    };
    let Cx {
        tx,
        mut events,
        extraction_claim,
        mail_after_commit,
        ledger_oauth_revokes_after_commit,
        seat_after_commit,
        ..
    } = cx;
    let mut result = match result {
        Ok(value) => value,
        Err(error) => {
            // A ledger refusal is the sync log: the link row and its event
            // stay. Preview still rolls back. Any other error never happened.
            let keep = !preview && error.persists();
            let finished = if keep {
                tx.commit().await
            } else {
                tx.rollback().await
            };
            if let Err(db) = finished {
                cleanup_extraction_claim(state, actor.org_id, extraction_claim).await;
                return Err(anyhow::Error::from(db).into());
            }
            cleanup_extraction_claim(state, actor.org_id, extraction_claim).await;
            return Err(error);
        }
    };
    let finished = if preview {
        tx.rollback().await
    } else {
        tx.commit().await
    };
    if let Err(error) = finished {
        cleanup_extraction_claim(state, actor.org_id, extraction_claim).await;
        return Err(anyhow::Error::from(error).into());
    }
    // Mail a command queued (an invitation) goes out only once what it
    // announces is committed, and in the background like a sign-in link:
    // a sender that is down never fails or slows the command.
    if !preview && let Some(auth) = &state.auth {
        for mail in mail_after_commit {
            let auth = auth.clone();
            tokio::spawn(async move {
                if let Err(e) = auth.mailer.send(mail).await {
                    tracing::error!("invitation mail not sent: {e:#}");
                }
            });
        }
    }
    // Revoke disconnected OAuth ledger grants only after the disconnect has
    // committed and all database locks are released.
    if !preview && !ledger_oauth_revokes_after_commit.is_empty() {
        ledger_oauth::run_post_commit_revokes(
            &state.ledger_oauth,
            ledger_oauth_revokes_after_commit,
        )
        .await;
    }
    // Add a directory paid seat only after the role change has committed and
    // all database locks are released; record the outcome in a new transaction.
    if !preview
        && let Some(pending_seat) = seat_after_commit
        && let Some((seat_val, seat_event)) =
            people::execute_post_commit_seat(state, pending_seat, people::PriorSeatAttempt::Fresh)
                .await
    {
        if let Some(obj) = result.as_object_mut() {
            obj.insert("seat".to_owned(), seat_val);
        }
        if let Some(ev) = seat_event {
            events.push(ev);
        }
    }
    // A new batch: wake the worker rather than wait for its next pass.
    if !preview && spec.name == "document.create_bills" {
        state.bill_batches.notify_one();
    }

    if !preview
        && events.iter().any(|kind| {
            matches!(
                kind.as_str(),
                "card.charge_posted"
                    | "card.charge_pending"
                    | "card.funding_changed"
                    | "card.charge_reversed"
            )
        })
    {
        state.card_window_changed.notify_one();
    }
    let mut out = json!({
        "command": spec.name,
        "mode": if preview { "preview" } else { "commit" },
        "result": result,
        "events": events,
    });
    if preview && tier == RiskTier::Confirmed {
        out["confirm_token"] = json!(state.confirm.issue(actor.org_id, spec.name, &input));
    }
    Ok(out)
}

/// Best effort only: the expiring lease remains the fallback for a DB outage,
/// process crash or task cancellation. Token matching never clears a newer read.
async fn cleanup_extraction_claim(state: &AppState, org: Uuid, claim: Option<(Uuid, Uuid)>) {
    let Some((document, token)) = claim else {
        return;
    };
    let cleanup = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        let mut tx = state.store.begin(org).await?;
        store::finish_extraction_read(&mut tx, document, token).await?;
        tx.commit().await?;
        Ok::<(), anyhow::Error>(())
    })
    .await;
    if !matches!(cleanup, Ok(Ok(()))) {
        tracing::warn!(%document, "Could not release failed extraction claim; its expiry remains in force");
    }
}

type ExecFuture<'a> =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<Value, CommandError>> + Send + 'a>>;

/// Dispatches to the matching command handler, heap-allocating only the chosen
/// handler's future so `commands::run` never holds a giant 220-arm async state
/// machine on the stack in debug builds.
fn execute<'a, 'b>(
    cx: &'a mut Cx<'b>,
    name: &str,
    input: &Value,
) -> Result<ExecFuture<'a>, CommandError>
where
    'b: 'a,
{
    Ok(match name {
        "invoice_review.settings" => Box::pin(invoice_reviews::settings(cx)),
        "invoice_review.configure" => Box::pin(invoice_reviews::configure(cx, parse(input)?)),
        "document.review_get" => Box::pin(invoice_reviews::get(cx, parse(input)?)),
        "document.review_save" => Box::pin(invoice_reviews::save(cx, parse(input)?)),
        "document.review_preview" => Box::pin(invoice_reviews::preview(cx, parse(input)?)),
        "document.review_accept_summary" => {
            Box::pin(invoice_reviews::accept_summary(cx, parse(input)?))
        }
        "notification.settings" => Box::pin(notifications::settings(cx, parse(input)?)),
        "notification.configure" => Box::pin(notifications::configure(cx, parse(input)?)),
        "notification.list" => Box::pin(notifications::list(cx, parse(input)?)),
        "notification.queue" => Box::pin(notifications::queue(cx, parse(input)?)),
        "notification.deliver" => Box::pin(notifications::deliver(cx, parse(input)?)),
        "request_notification.list" => Box::pin(request_notifications::list(cx, parse(input)?)),
        "request_notification.queue" => Box::pin(request_notifications::queue(cx, parse(input)?)),
        "request_notification.deliver" => {
            Box::pin(request_notifications::deliver(cx, parse(input)?))
        }
        "remittance.settings" => Box::pin(remittances::settings(cx, parse(input)?)),
        "remittance.configure" => Box::pin(remittances::configure(cx, parse(input)?)),
        "remittance.list" => Box::pin(remittances::list(cx, parse(input)?)),
        "remittance.deliver" => Box::pin(remittances::deliver(cx, parse(input)?)),
        "vendor.set_remittance_email" => Box::pin(vendors::set_remittance_email(cx, parse(input)?)),
        "vendor.clear_remittance_email" => {
            Box::pin(vendors::clear_remittance_email(cx, parse(input)?))
        }
        "vendor.set_remittance_mode" => Box::pin(vendors::set_remittance_mode(cx, parse(input)?)),
        "vendor.contacts" => Box::pin(vendor_contacts::list(cx, parse(input)?)),
        "vendor.contact_add" => Box::pin(vendor_contacts::add(cx, parse(input)?)),
        "vendor.contact_set_access" => Box::pin(vendor_contacts::set_access(cx, parse(input)?)),
        "vendor.contact_remove" => Box::pin(vendor_contacts::remove(cx, parse(input)?)),
        "vendor.portal_invite" => Box::pin(vendor_contacts::invite(cx, parse(input)?)),
        "vendor_portal.settings" => Box::pin(vendor_contacts::settings(cx, parse(input)?)),
        "vendor_portal.configure" => Box::pin(vendor_contacts::configure(cx, parse(input)?)),
        "vendor.portal_preview" => Box::pin(portal_preview::open(cx, parse(input)?)),
        "portal.whoami" => Box::pin(portal_commands::whoami(cx, parse(input)?)),
        "portal.invoices" => Box::pin(portal_commands::invoices(cx, parse(input)?)),
        "portal.invoice" => Box::pin(portal_commands::invoice(cx, parse(input)?)),
        "portal.messages" => Box::pin(portal_messages::messages(cx, parse(input)?)),
        "portal.reply" => Box::pin(portal_messages::reply(cx, parse(input)?)),
        "portal.attachment" => Box::pin(portal_messages::attachment(cx, parse(input)?)),
        "portal.upload" => Box::pin(portal_uploads::upload(cx, parse(input)?)),
        "portal.uploads" => Box::pin(portal_uploads::uploads(cx, parse(input)?)),
        "vendor_portal.configure_uploads" => Box::pin(portal_uploads::configure(cx, parse(input)?)),
        "portal.payments" => Box::pin(portal_commands::payments(cx, parse(input)?)),
        "portal.payment" => Box::pin(portal_commands::payment(cx, parse(input)?)),
        "portal.payment_pdf" => Box::pin(portal_commands::payment_pdf(cx, parse(input)?)),
        "portal.payment_details" => Box::pin(portal_payee::list(cx, parse(input)?)),
        "portal.payment_details_form" => Box::pin(portal_payee::form(cx, parse(input)?)),
        "portal.payment_details_invite" => Box::pin(portal_payee::invite(cx, parse(input)?)),
        "portal.payment_details_submit" => Box::pin(portal_payee::submit(cx, parse(input)?)),
        "vendor.decline_portal_details" => Box::pin(portal_payee::decline(cx, parse(input)?)),
        "portal.key_list" => Box::pin(vendor_api_keys::portal_list(cx, parse(input)?)),
        "portal.key_create" => Box::pin(vendor_api_keys::portal_create(cx, parse(input)?)),
        "portal.key_revoke" => Box::pin(vendor_api_keys::portal_revoke(cx, parse(input)?)),
        "vendor.key_list" => Box::pin(vendor_api_keys::company_list(cx, parse(input)?)),
        "vendor.key_revoke" => Box::pin(vendor_api_keys::company_revoke(cx, parse(input)?)),
        "vendor.accept_portal_details" => Box::pin(portal_payee::accept(cx, parse(input)?)),
        "vendor.acknowledge_payee_change" => {
            Box::pin(portal_payee::acknowledge_change(cx, parse(input)?))
        }
        "vendor.create" => Box::pin(vendors::create(cx, parse(input)?)),
        "vendor.update" => Box::pin(vendors::update(cx, parse(input)?)),
        "vendor.page_rule_add" => Box::pin(vendors::page_rule_add(cx, parse(input)?)),
        "vendor.page_rule_retire" => Box::pin(vendors::page_rule_retire(cx, parse(input)?)),
        "vendor.marker_add" => Box::pin(vendors::marker_add(cx, parse(input)?)),
        "vendor.marker_retire" => Box::pin(vendors::marker_retire(cx, parse(input)?)),
        "vendor.marker_list" => Box::pin(vendors::marker_list(cx, parse(input)?)),
        "vendor.file_document" => Box::pin(vendor_documents::file_document(cx, parse(input)?)),
        "vendor.list_documents" => Box::pin(vendor_documents::list_documents(cx, parse(input)?)),
        "vendor.accept_document" => Box::pin(vendor_documents::accept_document(cx, parse(input)?)),
        "vendor.reject_document" => Box::pin(vendor_documents::reject_document(cx, parse(input)?)),
        "vendor.remove_document" => Box::pin(vendor_documents::remove_document(cx, parse(input)?)),
        "vendor.request_document" => {
            Box::pin(vendor_documents::request_document(cx, parse(input)?))
        }
        "vendor.cancel_document_request" => {
            Box::pin(vendor_documents::cancel_document_request(cx, parse(input)?))
        }
        "vendor.set_tax_id" => Box::pin(vendor_documents::set_tax_id(cx, parse(input)?)),
        "vendor.expiring_documents" => {
            Box::pin(vendor_documents::expiring_documents(cx, parse(input)?))
        }
        "vendor.link_external" => Box::pin(vendors::link_external(cx, parse(input)?)),
        "vendor.remove_account" => Box::pin(vendors::remove_account(cx, parse(input)?)),
        "vendor.list" => Box::pin(vendors::list(cx, parse(input)?)),
        "vendor.get" => Box::pin(vendors::get(cx, parse(input)?)),
        "vendor.payments" => Box::pin(vendors::payments(cx, parse(input)?)),
        "vendor.add_account" => Box::pin(vendors::add_account(cx, parse(input)?)),
        "vendor.invite_payee" => Box::pin(payee_invites::invite(cx, parse(input)?)),
        "vendor.refresh_payee_invite" => Box::pin(payee_invites::refresh(cx, parse(input)?)),
        "vendor.propose_payee" => Box::pin(bank::propose_payee(cx, parse(input)?)),
        "vendor.create_recipient" => Box::pin(bank::create_recipient(cx, parse(input)?)),
        "nacha.recipient_create" => Box::pin(nacha::recipient_create(cx, parse(input)?)),
        "nacha.batch_create" => Box::pin(nacha::batch_create(cx, parse(input)?)),
        "nacha.batch_download" => Box::pin(nacha::batch_download(cx, parse(input)?)),
        "nacha.batch_list" => Box::pin(nacha::batch_list(cx, parse(input)?)),
        "nacha.batch_get" => Box::pin(nacha::batch_get(cx, parse(input)?)),
        "nacha.batch_mark_paid" => Box::pin(nacha::batch_mark_paid(cx, parse(input)?)),
        "nacha.payment_return" => Box::pin(nacha::payment_return(cx, parse(input)?)),
        "nacha.batch_cancel" => Box::pin(nacha::batch_cancel(cx, parse(input)?)),
        "vendor.accept_payee" => Box::pin(bank::decide_payee(cx, parse(input)?, true)),
        "vendor.set_preferred_bank" => Box::pin(vendors::set_preferred_bank(cx, parse(input)?)),
        "vendor.decline_payee" => Box::pin(bank::decide_payee(cx, parse(input)?, false)),
        "auto_pay.limits" => Box::pin(auto_pay::limits(cx, parse(input)?)),
        "auto_pay.lower_limit" => Box::pin(auto_pay::set(cx, parse(input)?, auto_pay::Way::Lower)),
        "auto_pay.raise_limit" => Box::pin(auto_pay::set(cx, parse(input)?, auto_pay::Way::Raise)),
        "inbox.get" => Box::pin(inbox::get(cx)),
        "approval_rules.get" => Box::pin(approval_rules::get(cx)),
        "approval_rules.set" => Box::pin(approval_rules::set(cx, parse(input)?)),
        "reader_key.get" => Box::pin(reader_key::get(cx)),
        "reader_key.models" => Box::pin(reader_key::models(cx, parse(input)?)),
        "reader_key.set" => Box::pin(reader_key::set(cx, parse(input)?)),
        "reader_key.remove" => Box::pin(reader_key::remove(cx)),
        "agent_key.list" => Box::pin(agents::list(cx)),
        "agent_key.create" => Box::pin(agents::create(cx, parse(input)?)),
        "agent_key.revoke" => Box::pin(agents::revoke(cx, parse(input)?)),
        "connection.list" => Box::pin(connections::list(cx)),
        "connection.approve" => Box::pin(connections::approve(cx, parse(input)?)),
        "connection.set_toolsets" => Box::pin(connections::set_toolsets(cx, parse(input)?)),
        "connection.revoke" => Box::pin(connections::revoke(cx, parse(input)?)),
        "person.list" => Box::pin(people::list(cx)),
        "person.add" => Box::pin(people::add(cx, parse(input)?)),
        "person.invite" => Box::pin(people::invite(cx, parse(input)?)),
        "person.grant_cancel" => Box::pin(people::grant_cancel(cx, parse(input)?)),
        "person.set_roles" => Box::pin(people::set_roles(cx, parse(input)?)),
        "person.remove" => Box::pin(people::remove(cx, parse(input)?)),
        "org.get" => Box::pin(org::get(cx)),
        "org.set_time_zone" => Box::pin(org::set_time_zone(cx, parse(input)?)),
        "org.update" => Box::pin(org::update(cx, parse(input)?)),
        "billing.get" => Box::pin(billing::get(cx)),
        "billing.checkout" => Box::pin(billing::checkout(cx, parse(input)?)),
        "billing.portal" => Box::pin(billing::portal(cx, parse(input)?)),
        "bank.authorize" => {
            let _: bank::Accounts = parse(input)?;
            Box::pin(ramp::authorize(cx))
        }
        "bank.complete_authorization" => Box::pin(ramp::complete(cx, parse(input)?)),
        "bank.authorization" => Box::pin(ramp::authorization(cx, parse(input)?)),
        "bank.activate" => Box::pin(ramp::activate(cx, parse(input)?)),
        "bank.renew" => Box::pin(ramp::renew(cx, parse(input)?)),
        "bank.maintain" => Box::pin(ramp_health::maintain(cx, parse(input)?, false)),
        "bank.connect" => Box::pin(bank::connect(cx, parse(input)?)),
        "bank.replace_token" => Box::pin(bank::replace_token(cx, parse(input)?)),
        "bank.airwallex_webhook_secret" => {
            Box::pin(bank::airwallex_webhook_secret(cx, parse(input)?))
        }
        "bank.get" => Box::pin(bank::get(cx)),
        "bank.disconnect" => Box::pin(bank::disconnect(cx, parse(input)?)),
        "bank.set_default" => Box::pin(bank::set_default(cx, parse(input)?)),
        "bank.recipients" => Box::pin(bank::recipients(cx, parse(input)?)),
        "bank.recipient_form" => {
            Box::pin(airwallex_beneficiaries::recipient_form(cx, parse(input)?))
        }
        "bank.accounts" => Box::pin(bank::accounts(cx, parse(input)?)),
        "bank.transactions" => Box::pin(bank::transactions(cx, parse(input)?)),
        "payment.refresh" => Box::pin(payments::refresh(cx, parse(input)?)),
        "payment.recheck" => Box::pin(payments::recheck(cx, parse(input)?)),
        "payment.list" => Box::pin(payments::list(cx, parse(input)?)),
        "bank.card_holders" => Box::pin(cards::card_holders(cx, parse(input)?)),
        "bank.create_cardholder" => Box::pin(cards::create_cardholder(cx, parse(input)?)),
        "bank.cards" => Box::pin(cards::list_cards(cx, parse(input)?)),
        "vendor.card_set_funding" => Box::pin(cards::limits::set_funding(cx, parse(input)?)),
        "card.wait_settings" => Box::pin(cards::limits::wait_settings(cx)),
        "card.set_wait_days" => Box::pin(cards::limits::set_wait_days(cx, parse(input)?)),
        "card.reconcile" => Box::pin(cards::limits::reconcile(cx, parse(input)?)),
        "vendor.issue_card" => Box::pin(cards::funded::issue(cx, parse(input)?)),
        "vendor.link_card" => Box::pin(cards::link(cx, parse(input)?)),
        "vendor.unlink_card" => Box::pin(cards::unlink(cx, parse(input)?)),
        "vendor.card_set_pos" => Box::pin(cards::set_pos(cx, parse(input)?)),
        "card.sync" => Box::pin(cards::sync(cx, parse(input)?)),
        "card.charges" => Box::pin(cards::list_charges(cx, parse(input)?)),
        "card.match_charge" => Box::pin(cards::match_charge(cx, parse(input)?)),
        "card.dismiss_charge" => Box::pin(cards::dismiss(cx, parse(input)?)),
        "card.attach_receipt" => Box::pin(cards::attach_receipt(cx, parse(input)?)),
        "card.detach_receipt" => Box::pin(cards::detach_receipt(cx, parse(input)?)),
        "workflow.get" => Box::pin(workflows::get(cx, parse(input)?)),
        "workflow.propose" => Box::pin(workflows::propose(cx, parse(input)?)),
        "workflow.accept" => Box::pin(workflows::decide(cx, parse(input)?, true)),
        "workflow.decline" => Box::pin(workflows::decide(cx, parse(input)?, false)),
        "vendor_group.list" => Box::pin(vendor_groups::list(cx, parse(input)?)),
        "vendor_group.define" => Box::pin(vendor_groups::define(cx, parse(input)?)),
        "vendor_group.retire" => Box::pin(vendor_groups::retire(cx, parse(input)?)),
        "vendor.group_add" => Box::pin(vendor_groups::add_vendor(cx, parse(input)?)),
        "vendor.group_remove" => Box::pin(vendor_groups::remove_vendor(cx, parse(input)?)),
        "rule.list" => {
            let _: Empty = parse(input)?;
            Box::pin(rules::list(cx))
        }
        "rule.get" => Box::pin(rules::get(cx, parse(input)?)),
        "rule.history" => Box::pin(rules::history(cx, parse(input)?)),
        "rule.propose" => Box::pin(rules::propose(cx, parse(input)?)),
        "rule.accept" => Box::pin(rules::decide(cx, parse(input)?, true)),
        "rule.decline" => Box::pin(rules::decide(cx, parse(input)?, false)),
        "credit.create" => Box::pin(credits::create(cx, parse(input)?)),
        "credit.get" => Box::pin(credits::get(cx, parse(input)?)),
        "credit.list" => Box::pin(credits::list(cx, parse(input)?)),
        "credit.apply" => Box::pin(credits::apply(cx, parse(input)?)),
        "credit.unapply" => Box::pin(credits::unapply(cx, parse(input)?)),
        "credit.void" => Box::pin(credits::void(cx, parse(input)?)),
        "bill.create" => Box::pin(bills::create(cx, parse(input)?)),
        "bill.update" => Box::pin(bills::update(cx, parse(input)?)),
        "bill.list" => Box::pin(bills::list(cx, parse(input)?)),
        "bill.attach_document" => Box::pin(bills::attach_document(cx, parse(input)?)),
        "bill.detach_document" => Box::pin(bills::detach_document(cx, parse(input)?)),
        "bill.get" => Box::pin(bills::get(cx, parse(input)?)),
        "bill.revision_accept" => Box::pin(bills::revision_accept(cx, parse(input)?)),
        "bill.dispute" => Box::pin(bills::dispute(cx, parse(input)?)),
        "bill.dispute_close" => Box::pin(bills::dispute_close(cx, parse(input)?)),
        "bill.disputes" => Box::pin(bills::disputes(cx, parse(input)?)),
        "bill.message_draft" => Box::pin(bill_messages::draft(cx, parse(input)?)),
        "bill.message_send" => Box::pin(bill_messages::send(cx, parse(input)?)),
        "bill.messages" => Box::pin(bill_messages::list(cx, parse(input)?)),
        "bill.message_deliver" => Box::pin(bill_messages::deliver(cx, parse(input)?)),
        "bill.revision_reject" => Box::pin(bills::revision_reject(cx, parse(input)?)),
        "bill.approve" => Box::pin(bills::approve(cx, parse(input)?)),
        "bill.reject" => Box::pin(bills::reject(cx, parse(input)?)),
        "bill.signal" => Box::pin(bills::signal(cx, parse(input)?)),
        "bill.release" => Box::pin(bills::release(cx, parse(input)?)),
        "bill.release_together" => Box::pin(bills::release_together(cx, parse(input)?)),
        "bill.auto_pay" => Box::pin(bills::auto_pay(cx, parse(input)?)),
        "bill.mark_paid" => Box::pin(bills::mark_paid(cx, parse(input)?)),
        "bill.void" => Box::pin(bills::void(cx, parse(input)?)),
        "document.upload" => Box::pin(documents::upload(cx, parse(input)?)),
        "document.list" => Box::pin(documents::list(cx, parse(input)?)),
        "document.get" => Box::pin(documents::get(cx, parse(input)?)),
        "document.trash" => Box::pin(documents::trash(cx, parse(input)?)),
        "document.extract" => Box::pin(extract::extract(cx, parse(input)?)),
        "document.submit_reading" => Box::pin(reading::submit(cx, parse(input)?)),
        "document.arrange" => Box::pin(documents::arrange(cx, parse(input)?)),
        "document.merge" => Box::pin(document_merge::merge(cx, parse(input)?)),
        "document.unmerge" => Box::pin(document_merge::unmerge(cx, parse(input)?)),
        "document.split" => Box::pin(documents::split(cx, parse(input)?)),
        "document.create_bills" => Box::pin(bill_batches::create(cx, parse(input)?)),
        "document.unsplit" => Box::pin(documents::unsplit(cx, parse(input)?)),
        "email.address" => Box::pin(email::address(cx, parse(input)?)),
        "email.new_address" => Box::pin(email::new_address(cx, parse(input)?)),
        "email.import" => Box::pin(email::import(cx, parse(input)?)),
        "email.list" => Box::pin(email::list(cx, parse(input)?)),
        "email.get" => Box::pin(email::get(cx, parse(input)?)),
        "po.settings" => Box::pin(purchase_orders::settings(cx, parse(input)?)),
        "po.configure" => Box::pin(purchase_orders::configure(cx, parse(input)?)),
        "po.create" => Box::pin(purchase_orders::create(cx, parse(input)?)),
        "po.update" => Box::pin(purchase_orders::update(cx, parse(input)?)),
        "site.create" => Box::pin(sites::create(cx, parse(input)?)),
        "site.update" => Box::pin(sites::update(cx, parse(input)?)),
        "site.retire" => Box::pin(sites::retirement(cx, parse(input)?, true)),
        "site.delete" => Box::pin(sites::delete(cx, parse(input)?)),
        "site.reactivate" => Box::pin(sites::retirement(cx, parse(input)?, false)),
        "site.list" => Box::pin(sites::list(cx, parse(input)?)),
        "site.get" => Box::pin(sites::get(cx, parse(input)?)),
        "site.suggest" => Box::pin(sites::suggest(cx, parse(input)?)),
        "po.set_site" => Box::pin(sites::set_po(cx, parse(input)?)),
        "vendor.card_set_sites" => Box::pin(cards::set_sites(cx, parse(input)?)),
        "po.set_custom" => Box::pin(purchase_orders::set_custom(cx, parse(input)?)),
        "po.release_hold" => Box::pin(purchase_orders::release_hold(cx, parse(input)?)),
        "po.activate" => Box::pin(purchase_orders::activate(cx, parse(input)?)),
        "po.close" => Box::pin(purchase_orders::close(cx, parse(input)?, "closed")),
        "po.cancel" => Box::pin(purchase_orders::close(cx, parse(input)?, "canceled")),
        "po.suspend" => Box::pin(purchase_orders::suspend(cx, parse(input)?)),
        "po.reactivate" => Box::pin(purchase_orders::reactivate(cx, parse(input)?)),
        "po.get" => Box::pin(purchase_orders::get(cx, parse(input)?)),
        "po.list" => Box::pin(purchase_orders::list(cx, parse(input)?)),
        "po.import" => Box::pin(purchase_orders::import(cx, parse(input)?)),
        "po.upsert" => Box::pin(purchase_orders::upsert(cx, parse(input)?)),
        "po.source_authorize" => Box::pin(purchase_orders::source_authorize(cx, parse(input)?)),
        "po.source_revoke" => Box::pin(purchase_orders::source_revoke(cx, parse(input)?)),
        "po.source_add_vendors" => Box::pin(purchase_orders::source_add_vendors(cx, parse(input)?)),
        "po.source_remove_vendors" => {
            Box::pin(purchase_orders::source_remove_vendors(cx, parse(input)?))
        }
        "po.source_list" => Box::pin(purchase_orders::source_list(cx, parse(input)?)),
        "po.vendor_settings" => Box::pin(purchase_orders::vendor_settings(cx, parse(input)?)),
        "po.set_vendor_settings" => {
            Box::pin(purchase_orders::set_vendor_settings(cx, parse(input)?))
        }
        "po.policy_get" => Box::pin(purchase_orders::policy_get(cx, parse(input)?)),
        "po.policy_set" => Box::pin(purchase_orders::policy_set(cx, parse(input)?)),
        "po.declare_paid" => Box::pin(purchase_orders::declare_paid(cx, parse(input)?)),
        "po.declare_funded" => Box::pin(purchase_orders::declare_funded(cx, parse(input)?)),
        "po.withdraw_funded" => Box::pin(purchase_orders::withdraw_funded(cx, parse(input)?)),
        "po.confirm_paid" => Box::pin(purchase_orders::confirm_paid(cx, parse(input)?)),
        "po.withdraw_paid" => Box::pin(purchase_orders::withdraw_paid(cx, parse(input)?)),
        "po.match_evidence" => Box::pin(purchase_orders::match_evidence(cx, parse(input)?)),
        "po.match_preview" => Box::pin(purchase_orders::match_preview(cx, parse(input)?)),
        "po.match_apply" => Box::pin(purchase_orders::match_apply(cx, parse(input)?)),
        "po.match_retry" => Box::pin(purchase_orders::match_retry(cx, parse(input)?)),
        "po.match_tag" => Box::pin(purchase_orders::match_tag(cx, parse(input)?)),
        "po.example_retire" => Box::pin(purchase_orders::example_retire(cx, parse(input)?)),
        "po.match_suggest" => Box::pin(purchase_orders::match_suggest(cx, parse(input)?)),
        "po.suggestion_accept" => Box::pin(purchase_orders::suggestion_accept(cx, parse(input)?)),
        "po.suggestion_reject" => Box::pin(purchase_orders::suggestion_reject(cx, parse(input)?)),
        "po.override" => Box::pin(purchase_orders::override_exception(cx, parse(input)?)),
        "po.allocation_accept" => Box::pin(purchase_orders::allocation_accept(cx, parse(input)?)),
        "po.allocation_reverse" => Box::pin(purchase_orders::allocation_reverse(cx, parse(input)?)),
        "event.list" => Box::pin(events::list(cx, parse(input)?)),
        "ledger.connect" => Box::pin(ledger::connect(cx, parse(input)?)),
        "ledger.disconnect" => Box::pin(ledger::disconnect(cx, parse(input)?)),
        "ledger.authorize" => Box::pin(ledger_oauth::authorize(cx, parse(input)?)),
        "ledger.complete_authorization" => {
            Box::pin(ledger_oauth::complete_authorization(cx, parse(input)?))
        }
        "ledger.authorization" => Box::pin(ledger_oauth::authorization(cx, parse(input)?)),
        "ledger.activate" => Box::pin(ledger_oauth::activate(cx, parse(input)?)),
        "ledger.maintain" => Box::pin(ledger_oauth::maintain(cx, parse(input)?, false)),
        "ledger.renew" => Box::pin(ledger_oauth::renew(cx, parse(input)?)),
        "ledger.settings" => Box::pin(ledger::settings(cx, parse(input)?)),
        "ledger.configure" => Box::pin(ledger::configure(cx, parse(input)?)),
        "ledger.post_bill" => Box::pin(ledger::post_bill(cx, parse(input)?)),
        "ledger.post_payment" => Box::pin(ledger::post_payment(cx, parse(input)?)),
        "ledger.void" => Box::pin(ledger::void(cx, parse(input)?)),
        "ledger.sync" => Box::pin(ledger::sync(cx, parse(input)?)),
        "ledger.vendor_matches" => Box::pin(ledger::vendor_matches(cx, parse(input)?)),
        "ledger.link_vendor" => Box::pin(ledger::link_vendor(cx, parse(input)?)),
        "usage.summary" => Box::pin(usage::summary(cx, parse(input)?)),
        "webhook.create" => Box::pin(webhooks::create(cx, parse(input)?)),
        "webhook.list" => Box::pin(webhooks::list(cx)),
        "webhook.update" => Box::pin(webhooks::update(cx, parse(input)?)),
        "webhook.pause" => Box::pin(webhooks::pause(cx, parse(input)?)),
        "webhook.resume" => Box::pin(webhooks::resume(cx, parse(input)?)),
        "webhook.rotate_secret" => Box::pin(webhooks::rotate_secret(cx, parse(input)?)),
        "webhook.delete" => Box::pin(webhooks::delete(cx, parse(input)?)),
        "webhook.test" => Box::pin(webhooks::test(cx, parse(input)?)),
        "webhook.deliveries" => Box::pin(webhooks::deliveries(cx, parse(input)?)),
        "request_workflow.list" => Box::pin(requests::list_workflows(cx, parse(input)?)),
        "request_workflow.get" => Box::pin(requests::get_workflow(cx, parse(input)?)),
        "request_workflow.save" => Box::pin(requests::save_workflow(cx, parse(input)?)),
        "request_workflow.propose" => Box::pin(requests::propose_workflow(cx, parse(input)?)),
        "request_workflow.accept" => Box::pin(requests::accept_workflow(cx, parse(input)?)),
        "request_workflow.decline" => Box::pin(requests::decline_workflow(cx, parse(input)?)),
        "request_workflow.archive" => Box::pin(requests::archive_workflow(cx, parse(input)?)),
        "request.people" => {
            let _: Empty = parse(input)?;
            Box::pin(requests::people(cx))
        }
        "request.create" => Box::pin(requests::create(cx, parse(input)?)),
        "request.update" => Box::pin(requests::update(cx, parse(input)?)),
        "request.upload_document" => Box::pin(requests::upload_document(cx, parse(input)?)),
        "request.submit" => Box::pin(requests::submit(cx, parse(input)?)),
        "request.withdraw" => Box::pin(requests::withdraw(cx, parse(input)?)),
        "request.list" => Box::pin(requests::list(cx, parse(input)?)),
        "request.get" => Box::pin(requests::get(cx, parse(input)?)),
        "request.approve" => Box::pin(requests::approve(cx, parse(input)?)),
        "request.complete" => Box::pin(requests::complete(cx, input.clone())),
        "request.send_back" => Box::pin(requests::send_back(cx, parse(input)?)),
        "request.decline" => Box::pin(requests::decline(cx, parse(input)?)),
        "sso.get" => Box::pin(sso::get(cx, parse(input)?)),
        "sso.configure" => Box::pin(sso::configure(cx, parse(input)?)),
        "sso.activate" => Box::pin(sso::activate(cx, parse(input)?)),
        "sso.require" => Box::pin(sso::require(cx, parse(input)?)),
        "sso.set_session_hours" => Box::pin(sso::set_session_hours(cx, parse(input)?)),
        "sso.domain_add" => Box::pin(sso::domain_add(cx, parse(input)?)),
        "sso.domain_verify" => Box::pin(sso::domain_verify(cx, parse(input)?)),
        "sso.domain_remove" => Box::pin(sso::domain_remove(cx, parse(input)?)),
        "sso.reset_person" => Box::pin(sso::reset_person(cx, parse(input)?)),
        "sso.disable" => Box::pin(sso::disable(cx, parse(input)?)),
        "sso.history" => Box::pin(sso::history(cx, parse(input)?)),
        "suite.get" => Box::pin(suite::get(cx, parse(input)?)),
        "suite.link" => Box::pin(suite::link(cx, parse(input)?)),
        "suite.create_company" => Box::pin(suite::create_company(cx, parse(input)?)),
        "suite.enable" => Box::pin(suite::enable(cx, parse(input)?)),
        "suite.reset_person" => Box::pin(suite::reset_person(cx, parse(input)?)),
        "custom_field.list" => Box::pin(custom_fields::list(cx, parse(input)?)),
        "custom_field.define" => Box::pin(custom_fields::define(cx, parse(input)?)),
        "custom_field.update" => Box::pin(custom_fields::update(cx, parse(input)?)),
        "custom_field.retire" => Box::pin(custom_fields::retire(cx, parse(input)?)),
        "custom_field.reactivate" => Box::pin(custom_fields::reactivate(cx, parse(input)?)),
        other => return Err(CommandError::Unknown(other.to_owned())),
    })
}

/// What a handler works with: one organization-scoped transaction, who is
/// acting, the time, and the events appended so far.
pub(crate) struct Cx<'a> {
    /// A committed extraction lease to clean up if the command/commit fails.
    extraction_claim: Option<(Uuid, Uuid)>,
    // Raw rows prefetched only during a bill list read. Writes read the transaction directly.
    bill_inputs: Option<store::purchase_orders::bill_inputs::BillInputs>,
    /// Lists preload, set-based, why each vendor's automatic pay step
    /// waits for a person over which bank pays (bills::auto_pay_holds).
    auto_pay_holds: Option<std::collections::HashMap<Uuid, Option<String>>>,
    /// Lists preload, set-based, rule sets and bill/vendor/PO facts for
    /// evaluating pinned workflow rules without N+1 queries.
    rule_cache: Option<rules::RuleCache>,
    pub tx: Tx,
    pub roles: Vec<payvy_domain::permissions::Role>,
    pub store: &'a store::Store,
    pub org: Uuid,
    pub actor: &'a Actor,
    pub now: DateTime<Utc>,
    company: store::Organization,
    /// Long provider calls can re-read the injected clock before scheduling retries.
    pub clock: &'a crate::Clock,
    pub events: Vec<String>,
    card_updates: std::collections::BTreeMap<Uuid, cards::limits::Change>,
    /// Sent in the background after a commit, never in preview or after an error.
    mail_after_commit: Vec<crate::mailer::Mail>,
    /// OAuth ledger revocations run after commit with no DB lock held.
    ledger_oauth_revokes_after_commit: Vec<ledger_oauth::PendingRevoke>,
    /// Pre-fetched directory answer for people commands (gathered with no lock held).
    people_preflight: people::Preflight,
    /// Directory paid seat addition to run after commit with no DB lock held.
    seat_after_commit: Option<people::PendingSeatAdd>,
    /// Rolled back at the end. Commands with effects outside the database
    /// (writing to storage) skip them in preview.
    pub preview: bool,
    storage: Option<&'a payvy_storage::Storage>,
    inbound_domain: Option<&'a str>,
    extractor: Option<&'a payvy_extract::Extractor>,
    pub(crate) reader_key_origin: Option<&'a str>,
    bank: Option<&'a crate::Bank>,
    nacha_vault: Option<&'a dyn crate::secrets::BankVault>,
    auth: Option<&'a crate::auth::Auth>,
    ledger: Option<&'a (dyn payvy_ledger::Ledger + Send + Sync)>,
    ledger_oauth: &'a LedgerOAuthRegistry,
    hosted: bool,
    billing: Option<&'a crate::billing::Billing>,
    txt_resolver: &'a dyn crate::dns::TxtResolver,
    /// None when this server doesn't offer the vendor portal.
    portal: Option<&'a crate::portal::Portal>,
    /// None when no malware scan is configured for portal uploads.
    scanner: Option<&'a crate::scan::Scanner>,
    /// None when no Office converter is configured.
    pub office_converter: Option<&'a dyn crate::convert::OfficeConverter>,
    /// Signs the ticket `vendor.portal_preview` hands out.
    confirm: &'a crate::confirm::Confirmer,
    /// Full server state for cross-org provisioning (`suite.create_company`).
    app_state: &'a AppState,
    /// Shared OIDC sign-in configuration (None when unset).
    suite: Option<&'a crate::suite_auth::SuiteConfig>,
    /// Upstream organisation directory client (None when unset).
    directory: Option<&'a dyn crate::directory::OrganisationDirectory>,
    /// Shared 5-minute directory membership check cache.
    membership_cache: &'a crate::directory::MembershipCache,
}

impl<'a> Cx<'a> {
    // Settings writes compare the snapshot under the organization row lock.
    async fn load_company(
        tx: &mut Tx,
        org: Uuid,
        for_update: bool,
    ) -> Result<store::Organization, CommandError> {
        let company = if for_update {
            store::lock_organization(tx, org).await?
        } else {
            store::organization(tx, org).await?
        };
        company.ok_or(CommandError::NotFound("organization"))
    }

    fn today(&self) -> chrono::NaiveDate {
        self.date_of(self.now)
    }

    fn date_of(&self, at: DateTime<Utc>) -> chrono::NaiveDate {
        calendar::local_date(at, self.company.time_zone)
    }

    fn start_of_day(&self, date: chrono::NaiveDate) -> Result<DateTime<Utc>, CommandError> {
        calendar::start_of_day(date, self.company.time_zone).ok_or_else(|| {
            CommandError::Invalid(format!("date outside the supported range: {date}"))
        })
    }

    pub fn can(&self, name: &str) -> bool {
        commands::find(name)
            .is_some_and(|spec| crate::permissions::allowed(self.actor, &self.roles, spec))
    }

    pub fn storage(&self) -> Result<&'a payvy_storage::Storage, CommandError> {
        self.storage.ok_or(CommandError::NotConfigured(
            "no document storage is configured (set PAYVY_S3_ENDPOINT, PAYVY_S3_BUCKET and its keys)",
        ))
    }

    pub fn converter(&self) -> Result<&'a dyn crate::convert::OfficeConverter, CommandError> {
        self.office_converter.ok_or(CommandError::Invalid(
            crate::convert::ConvertError::NotConfigured.to_string(),
        ))
    }

    pub fn inbound_domain(&self) -> Result<&'a str, CommandError> {
        self.inbound_domain.ok_or(CommandError::NotConfigured(
            "email intake isn't configured (set PAYVY_INBOUND_DOMAIN and PAYVY_INBOUND_SECRET)",
        ))
    }

    pub fn extractor(&self) -> Result<&'a payvy_extract::Extractor, CommandError> {
        self.extractor.ok_or(CommandError::NotConfigured(
            "reading documents isn't configured (set PAYVY_EXTRACT_PROVIDER and its key)",
        ))
    }

    /// The reader for this company: its own model key when it has set one
    /// (`reader_key.set`), else the server's.
    pub async fn reader(&mut self) -> Result<reader_key::Reader<'a>, CommandError> {
        if let Some(own) = reader_key::own(self).await? {
            return Ok(reader_key::Reader::Own(Box::new(own)));
        }
        self.extractor().map(reader_key::Reader::Shared)
    }

    pub fn bank(&self) -> Result<&'a crate::Bank, CommandError> {
        self.bank.ok_or(CommandError::NotConfigured(
            "paying through a bank isn't configured (set PAYVY_SECRETS_KEY)",
        ))
    }

    pub fn nacha_vault(&self) -> Result<&'a dyn crate::secrets::BankVault, CommandError> {
        self.nacha_vault.ok_or(CommandError::NotConfigured(
            "NACHA file export isn't configured on this server (set PAYVY_NACHA_KEY)",
        ))
    }

    pub fn auth(&self) -> Option<&'a crate::auth::Auth> {
        self.auth
    }

    pub fn ledger(&self) -> Result<&'a (dyn payvy_ledger::Ledger + Send + Sync), CommandError> {
        self.ledger
            .ok_or(CommandError::NotConfigured("no ledger is configured"))
    }

    /// Refuses unless the company's plan includes `need`. Always passes when
    /// self-hosted. Read in this command's transaction, so a confirmation
    /// token issued before a lapse is refused when committed after it.
    pub async fn require(&mut self, need: crate::entitlements::Need) -> Result<(), CommandError> {
        if !self.hosted {
            return Ok(());
        }
        let stored = store::entitlement(&mut self.tx, self.org).await?;
        if crate::entitlements::allows(stored.as_ref(), need) {
            Ok(())
        } else if need == crate::entitlements::Need::Reader
            && store::reader_key(&mut self.tx, self.org).await?.is_some()
        {
            // The company reads with its own model key: its provider bills
            // the reading, so the plan's built-in reader isn't needed.
            Ok(())
        } else {
            Err(CommandError::NotEntitled(need.refusal()))
        }
    }

    pub async fn emit(
        &mut self,
        kind: &str,
        entity: Uuid,
        mut payload: Value,
    ) -> Result<(), CommandError> {
        if let Some(conn_id) = self.actor.connection_id
            && let Some(obj) = payload.as_object_mut()
        {
            obj.entry("connection_id").or_insert_with(|| json!(conn_id));
        }
        let actor = self.actor.name.clone();
        self.emit_as(&actor, kind, entity, payload).await
    }

    /// An event recorded under another actor than the caller: Payvy's own
    /// `workflow` agent, for what Payvy does by rule inside a caller's
    /// command (automatic PO matching). The payload names the caller.
    pub async fn emit_as(
        &mut self,
        actor: &str,
        kind: &str,
        entity: Uuid,
        payload: Value,
    ) -> Result<(), CommandError> {
        store::append_event(
            &mut self.tx,
            self.org,
            kind,
            Some(entity),
            actor,
            &payload,
            self.now,
        )
        .await?;
        if kind == "bill.paid"
            && let Some(card) =
                store::cards::funding::card_for_release(&mut self.tx, entity).await?
        {
            self.card_updates.entry(card).or_default();
        }
        self.events.push(kind.to_owned());
        Ok(())
    }
}

/// A command that takes no input.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Empty {}

fn parse<T: DeserializeOwned>(input: &Value) -> Result<T, CommandError> {
    serde_json::from_value(input.clone()).map_err(|e| CommandError::Invalid(e.to_string()))
}

/// Trimmed, or None when blank.
fn text(s: Option<String>) -> Option<String> {
    s.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty())
}
