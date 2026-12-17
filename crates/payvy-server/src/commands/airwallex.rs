//! Airwallex as the paying bank (#209, #210). Payvy pays from the
//! company's own USD wallet through Airwallex's API with a client ID and
//! API key the company makes for it; both are sealed together under
//! `PAYVY_SECRETS_KEY`, bound to the org and connection, and never appear
//! in a result, event, error or log.
//!
//! Who is paid is a saved Airwallex beneficiary. Its rail (ACH, Fedwire,
//! FedNow, paper check) belongs to the beneficiary, not to the transfer,
//! so paying by a rail means choosing a beneficiary that has it. The
//! destination a person accepted is kept as the beneficiary's fingerprint
//! and checked again before every payment.
//!
//! A transfer is created once under the payment's attempt key as
//! `request_id`. An unclear answer leaves the payment `submitting`; the
//! resend gets `request_id_duplicate`, and the transfer Airwallex already
//! has is adopted only when its beneficiary, amount and currencies match.
//! A day after the first attempt Payvy never creates again: it only looks
//! the transfer up, and asks a person to check Airwallex.

use std::sync::Arc;

use chrono::{DateTime, Duration, Utc};
use payvy_pay::airwallex::{
    Airwallex, AirwallexRail, Beneficiary, CreateTransferOutcome, FinancialTransactionQuery,
    Transfer, TransferRequest,
};
use payvy_pay::{BankError, Method, Observed, Status};
use payvy_store::{self as store, BankConnection, NewConnection, NewPayee, Payee};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::provider::Provider;
use super::{CommandError, Cx, bank};

/// Airwallex pays from the USD wallet, to USD beneficiaries.
const CURRENCY: &str = "USD";
/// FedNow's per-payment limit.
const FEDNOW_LIMIT_CENTS: i64 = 50_000_000;
/// After this long, a payment still `submitting` is never created again.
pub(crate) const RESEND_WINDOW: Duration = Duration::hours(24);

/// What is sealed in `token_sealed`. Never Debug, never logged.
#[derive(Serialize, Deserialize)]
struct Credentials {
    client_id: String,
    api_key: String,
}

fn base<'a>(bank: &'a crate::Bank, environment: &str) -> Result<&'a str, CommandError> {
    match environment {
        "production" => Ok(&bank.airwallex.production),
        "sandbox" => Ok(&bank.airwallex.sandbox),
        _ => Err(CommandError::Invalid(
            "environment is production or sandbox".into(),
        )),
    }
}

/// The client for this connection, shared so its 30-minute login is
/// reused. A replaced key (different sealed bytes) makes a new one.
pub(super) async fn client(
    cx: &mut Cx<'_>,
    c: &BankConnection,
) -> Result<Arc<Airwallex>, CommandError> {
    match Provider::of(c)? {
        Provider::Airwallex => {}
        p @ (Provider::Mercury | Provider::Rho | Provider::Ramp | Provider::Nacha) => {
            return Err(CommandError::Conflict(format!(
                "this connection is {}, not Airwallex",
                p.name()
            )));
        }
    }
    let bank = cx.bank()?;
    let stamp: [u8; 32] = Sha256::digest(&c.token_sealed).into();
    if let Some((s, client)) = bank.airwallex.clients.lock().unwrap().get(&c.id)
        && *s == stamp
    {
        return Ok(client.clone());
    }
    let details = store::airwallex::get(&mut cx.tx, c.id).await?;
    let opened = bank
        .sealer
        .open(cx.org, &bank::sealed_as(c.id), &c.token_sealed)?;
    let creds: Credentials = serde_json::from_str(&opened)
        .map_err(|_| anyhow::anyhow!("Airwallex credentials for {} are unreadable", c.id))?;
    let client = Arc::new(Airwallex::new(
        base(bank, &c.environment)?,
        &creds.client_id,
        &creds.api_key,
        details.as_ref().and_then(|d| d.login_as.as_deref()),
    )?);
    bank.airwallex
        .clients
        .lock()
        .unwrap()
        .insert(c.id, (stamp, client.clone()));
    Ok(client)
}

/// The scopes the key needs, as Airwallex names them when making it.
const SCOPES: &str = "Balances Read, Financial Transactions Read, Beneficiaries Read and Transfers Write (Beneficiaries Write is optional: it lets a person enter a vendor's bank details in Payvy). For cards on file, also add Issuing: Cardholders Read/Write, Cards Read/Write, and Authorizations and Transactions Read (PAN Tokens and Digital Wallet Tokens are not needed)";

const CARD_SCOPES: [&str; 3] = [
    "Issuing: Cardholders Read/Write",
    "Issuing: Cards Read/Write",
    "Issuing: Authorizations and Transactions Read",
];

const CARD_SCOPES_NOT_NEEDED: &str = "PAN Tokens and Digital Wallet Tokens are not needed.";

fn read_credentials(
    client_id: Option<&str>,
    api_key: Option<&str>,
) -> Result<(String, String), CommandError> {
    let id = client_id.map(str::trim).unwrap_or("");
    let key = api_key.map(str::trim).unwrap_or("");
    if id.is_empty() || key.is_empty() {
        return Err(CommandError::Invalid(
            "Airwallex needs client_id and api_key (Airwallex: Settings > Developer > API keys)"
                .into(),
        ));
    }
    Ok((id.to_owned(), key.to_owned()))
}

/// Logs in and reads what the key can do: balances must work (a key
/// that can't log in fails here too); transactions and beneficiaries are
/// recorded either way.
async fn probe(client: &Airwallex) -> Result<store::airwallex::Abilities, CommandError> {
    client.balances().await.map_err(|e| match e {
        BankError::Unauthorized(m) | BankError::Refused(m) => CommandError::Invalid(format!(
            "Airwallex refused this key ({m}). Check the client ID and API key, and give the key {SCOPES}"
        )),
        e => e.into(),
    })?;
    let can = |r: Result<(), BankError>| match r {
        Ok(()) => Ok(true),
        Err(BankError::Unauthorized(_) | BankError::Refused(_)) => Ok(false),
        Err(e) => Err(CommandError::from(e)),
    };
    let transactions = can(client
        .financial_transactions(&FinancialTransactionQuery {
            limit: 1,
            page_size: Some(1),
            ..Default::default()
        })
        .await
        .map(|_| ()))?;
    let beneficiaries = can(client.beneficiaries().await.map(|_| ()))?;
    let cards = can(client.probe_cards().await)?;
    Ok(store::airwallex::Abilities {
        balances: true,
        transactions,
        beneficiaries,
        cards,
    })
}

fn ability_warnings(can: &store::airwallex::Abilities) -> Vec<String> {
    let mut out = Vec::new();
    if !can.beneficiaries {
        out.push("This key can't read beneficiaries, so Payvy can't choose or check who is paid. Replace it with one that has Beneficiaries Read.".to_owned());
    }
    if !can.transactions {
        out.push("This key can't read financial transactions, so bank.transactions won't answer. Give it Financial Transactions Read to read them.".to_owned());
    }
    out
}

pub(super) struct ConnectInput<'a> {
    pub client_id: Option<&'a str>,
    pub api_key: Option<&'a str>,
    pub environment: Option<&'a str>,
    pub account_id: Option<&'a str>,
    pub replace: bool,
}

pub(super) async fn connect(
    cx: &mut Cx<'_>,
    input: ConnectInput<'_>,
) -> Result<Value, CommandError> {
    let bank = cx.bank()?;
    let environment = input.environment.unwrap_or("production");
    let base = base(bank, environment)?;
    let (client_id, api_key) = read_credentials(input.client_id, input.api_key)?;
    let login_as = input.account_id.map(str::trim).filter(|s| !s.is_empty());
    let client = Airwallex::new(base, &client_id, &api_key, login_as)?;
    let can = probe(&client).await?;
    let account_id = login_as.unwrap_or("primary");
    // Added beside the other paying banks (#242); only this same account
    // again replaces its connection.
    let previous = store::live_paying_for_account(
        &mut cx.tx,
        Provider::Airwallex.as_str(),
        environment,
        account_id,
    )
    .await?;
    if previous.is_some() && !input.replace {
        return Err(CommandError::Conflict(
            "this Airwallex account is already connected. To swap its key without detaching its payees, use bank.replace_token; pass replace: true only to retire this connection and start clean".into(),
        ));
    }
    let detaches = match &previous {
        Some(prev) => Some(bank::detaches(cx, prev).await?),
        None => None,
    };
    let id = Uuid::new_v4();
    let secret =
        serde_json::to_string(&Credentials { client_id, api_key }).map_err(anyhow::Error::from)?;
    let sealed = bank.sealer.seal(cx.org, &bank::sealed_as(id), &secret)?;
    let replaced = match &previous {
        Some(old) => bank::retire_replaced(cx, old).await?,
        None => json!(null),
    };
    let account_name = match login_as {
        Some(_) => "Airwallex USD wallet (chosen account)",
        None => "Airwallex USD wallet",
    };
    let c = store::insert_connection(
        &mut cx.tx,
        cx.org,
        &NewConnection {
            id,
            provider: Provider::Airwallex.as_str(),
            environment,
            mode: "api",
            account_id,
            account_name,
            token_sealed: &sealed,
            created_at: cx.now,
            created_by: &cx.actor.name,
        },
    )
    .await?;
    let details = store::airwallex::insert(&mut cx.tx, cx.org, c.id, login_as, can, cx.now).await?;
    cx.emit(
        "bank.connected",
        c.id,
        json!({ "connection_id": c.id, "provider": "airwallex", "environment": environment,
                "mode": "api", "account_name": account_name,
                "replaced_previous": !replaced.is_null(), "replaced": replaced,
                "is_default": c.is_default, "can": abilities_view(&details) }),
    )
    .await?;
    let mut out = json!({
        "connection": c,
        "airwallex": abilities_view(&details),
        "warnings": ability_warnings(&can),
        "how_payments_work": "Payvy creates each transfer from the USD wallet to the vendor's saved Airwallex beneficiary. If your Airwallex account sends API transfers through its approval rules, each one waits there for approval. Creating transfers needs Transfers Write; Payvy learns whether the key has it from the first payment.",
        "payment_updates": "Payvy checks payments with Airwallex every minute.",
        "default": bank::default_note(&c),
    });
    if let Some(d) = detaches {
        out["detaches"] = d;
    }
    Ok(out)
}

/// Swaps the key in place: payees stay. The new key's read abilities are
/// probed again and transfers go back to unknown.
pub(super) async fn replace_token(
    cx: &mut Cx<'_>,
    current: &BankConnection,
    client_id: Option<&str>,
    api_key: Option<&str>,
) -> Result<Value, CommandError> {
    let bank = cx.bank()?;
    let (client_id, api_key) = read_credentials(client_id, api_key)?;
    let details = store::airwallex::get(&mut cx.tx, current.id).await?;
    let login_as = details.as_ref().and_then(|d| d.login_as.clone());
    let client = Airwallex::new(
        base(bank, &current.environment)?,
        &client_id,
        &api_key,
        login_as.as_deref(),
    )?;
    let can = probe(&client).await?;
    if cx.preview {
        return Ok(json!({ "connection": current, "would_replace_token": true,
            "account_name": current.account_name, "warnings": ability_warnings(&can),
            "note": "preview: the key was checked against Airwallex and nothing was changed" }));
    }
    let secret =
        serde_json::to_string(&Credentials { client_id, api_key }).map_err(anyhow::Error::from)?;
    let sealed = bank
        .sealer
        .seal(cx.org, &bank::sealed_as(current.id), &secret)?;
    let updated = store::update_connection_token(&mut cx.tx, current.id, &sealed, "api")
        .await?
        .ok_or(CommandError::NotFound("bank connection"))?;
    match details {
        Some(_) => store::airwallex::set_abilities(&mut cx.tx, current.id, can, cx.now).await?,
        None => {
            store::airwallex::insert(&mut cx.tx, cx.org, current.id, None, can, cx.now).await?;
        }
    }
    bank.airwallex.clients.lock().unwrap().remove(&current.id);
    let details = store::airwallex::get(&mut cx.tx, current.id).await?;
    cx.emit(
        "bank.token_replaced",
        updated.id,
        json!({ "connection_id": updated.id, "account_name": updated.account_name,
                "replaced_by": cx.actor.name, "at": cx.now,
                "mode_from": current.mode, "mode_to": updated.mode }),
    )
    .await?;
    Ok(
        json!({ "connection": updated, "airwallex": details.as_ref().map(abilities_view),
        "warnings": ability_warnings(&can),
        "note": "payees on file keep applying: they belong to this connection" }),
    )
}

fn abilities_view(d: &store::airwallex::Details) -> Value {
    json!({
        "can": {
            "balances": d.can_balances,
            "transactions": d.can_transactions,
            "beneficiaries": d.can_beneficiaries,
            "cards": d.can_cards,
            "transfers": d.transfers,
            "beneficiaries_write": d.beneficiaries_write,
        },
        "delegate_cardholder_id": d.delegate_cardholder_id,
        "approval": d.approval,
        "unknown_status": d.unknown_status,
        "unknown_status_at": d.unknown_status_at,
        "checked_at": d.checked_at,
        "scopes": SCOPES,
        "card_scopes": CARD_SCOPES,
        "card_scopes_not_needed": CARD_SCOPES_NOT_NEEDED,
    })
}

/// What `bank.get` adds for an Airwallex connection.
pub(super) async fn view(cx: &mut Cx<'_>, c: &BankConnection) -> Result<Value, CommandError> {
    Ok(store::airwallex::get(&mut cx.tx, c.id)
        .await?
        .map(|d| {
            let mut v = abilities_view(&d);
            v["webhook_status"] = json!({
                "configured": d.webhook_secret_sealed.is_some(),
                "last_event_at": d.webhook_last_event_at,
            });
            v
        })
        .unwrap_or(Value::Null))
}

/// The label the webhook endpoint secret is sealed under.
fn webhook_sealed_as(connection: Uuid) -> String {
    crate::airwallex_webhook::sealed_as(connection)
}

/// Seals the webhook endpoint secret a person pasted from Airwallex's
/// Developer > Webhooks page. The secret never reaches a result, event,
/// error or log; setting the same one again changes nothing and errors.
pub(super) async fn set_webhook_secret(
    cx: &mut Cx<'_>,
    c: &BankConnection,
    secret: Option<&str>,
) -> Result<Value, CommandError> {
    let secret = secret.map(str::trim).unwrap_or("");
    if secret.is_empty() {
        return Err(CommandError::Invalid(
            "secret can't be empty (Airwallex: Developer > Webhooks, the endpoint's secret)".into(),
        ));
    }
    let bank = cx.bank()?;
    let details = store::airwallex::get(&mut cx.tx, c.id)
        .await?
        .ok_or(CommandError::NotFound("Airwallex connection"))?;
    if let Some(sealed) = &details.webhook_secret_sealed
        && bank
            .sealer
            .open(cx.org, &webhook_sealed_as(c.id), sealed)
            .is_ok_and(|current| current == secret)
    {
        return Err(CommandError::Conflict(
            "that webhook secret is already set on this connection".into(),
        ));
    }
    let sealed = bank.sealer.seal(cx.org, &webhook_sealed_as(c.id), secret)?;
    store::airwallex::set_webhook_secret(&mut cx.tx, cx.org, c.id, &sealed).await?;
    cx.emit(
        "bank.airwallex_webhook_secret_set",
        c.id,
        json!({ "connection_id": c.id, "set_by": cx.actor.name, "at": cx.now }),
    )
    .await?;
    Ok(json!({
        "connection_id": c.id,
        "webhook_status": { "configured": true, "last_event_at": null },
        "note": "Payvy now accepts signed Airwallex webhooks for this connection. It still checks payments every minute, so a missed event is caught.",
    }))
}

pub(super) async fn accounts(cx: &mut Cx<'_>, c: &BankConnection) -> Result<Value, CommandError> {
    let client = client(cx, c).await?;
    let balances = client.balances().await?;
    Ok(json!(
        balances
            .iter()
            .map(|b| json!({
                "id": b.currency, "name": format!("Airwallex {} wallet", b.currency),
                "currency": b.currency,
                "available_cents": b.available_minor, "pending_cents": b.pending_minor,
                "reserved_cents": b.reserved_minor,
            }))
            .collect::<Vec<_>>()
    ))
}

pub(super) struct TransactionsInput {
    pub account_id: Option<String>,
    pub posted_after: Option<String>,
    pub posted_before: Option<String>,
    pub filtered_otherwise: bool,
    pub limit: usize,
}

pub(super) async fn transactions(
    cx: &mut Cx<'_>,
    c: &BankConnection,
    input: TransactionsInput,
) -> Result<Value, CommandError> {
    if input.filtered_otherwise {
        return Err(CommandError::Invalid(
            "Airwallex filters transactions by account_id (a currency such as USD), posted_after and posted_before only".into(),
        ));
    }
    if let Some(d) = store::airwallex::get(&mut cx.tx, c.id).await?
        && !d.can_transactions
    {
        return Err(CommandError::Conflict(
            "this Airwallex key can't read financial transactions; replace it with one that has Financial Transactions Read".into(),
        ));
    }
    let client = client(cx, c).await?;
    let txns = client
        .financial_transactions(&FinancialTransactionQuery {
            currency: input.account_id,
            from_created_at: input.posted_after,
            to_created_at: input.posted_before,
            limit: input.limit,
            ..Default::default()
        })
        .await?;
    Ok(json!(txns))
}

// ── Payees ──────────────────────────────────────────────────────────────────

/// The Payvy method a beneficiary's rail is paid by.
fn method_of(rail: AirwallexRail) -> Method {
    match rail {
        AirwallexRail::Ach | AirwallexRail::NextDayAch => Method::Ach,
        AirwallexRail::Fedwire => Method::DomesticWire,
        AirwallexRail::FedNow => Method::FedNow,
        AirwallexRail::PaperCheck => Method::Check,
    }
}

pub(super) fn payable(b: &Beneficiary) -> bool {
    b.currency.eq_ignore_ascii_case(CURRENCY)
}

/// A beneficiary as `bank.recipients` shows it: display and fingerprint,
/// never an account number.
fn recipient_view(b: &Beneficiary) -> Value {
    let mut methods: Vec<Value> = Vec::new();
    if payable(b) {
        for rail in &b.methods {
            let method = method_of(*rail);
            if !methods.iter().any(|m| m["method"] == method.as_str()) {
                methods.push(json!({ "method": method.as_str(), "destination": b.display }));
            }
        }
    }
    json!({
        "id": b.id, "name": b.name, "active": true, "currency": b.currency,
        "bank_country": b.bank_country, "display": b.display,
        "fingerprint": b.fingerprint, "methods": methods,
    })
}

async fn require_beneficiaries(cx: &mut Cx<'_>, c: &BankConnection) -> Result<(), CommandError> {
    if let Some(d) = store::airwallex::get(&mut cx.tx, c.id).await?
        && !d.can_beneficiaries
    {
        return Err(CommandError::Conflict(
            "this Airwallex key can't read beneficiaries; replace it (bank.replace_token) with one that has Beneficiaries Read".into(),
        ));
    }
    Ok(())
}

fn refused_reading(e: BankError) -> CommandError {
    match e {
        BankError::Unauthorized(_) => CommandError::Conflict(
            "Airwallex refused to show beneficiaries to this key; replace it (bank.replace_token) with one that has Beneficiaries Read".into(),
        ),
        e => e.into(),
    }
}

pub(super) async fn recipients(
    cx: &mut Cx<'_>,
    c: &BankConnection,
    search: Option<String>,
) -> Result<Value, CommandError> {
    require_beneficiaries(cx, c).await?;
    let all = client(cx, c)
        .await?
        .beneficiaries()
        .await
        .map_err(refused_reading)?;
    let needle = search.map(|s| s.to_lowercase());
    let found: Vec<Value> = all
        .iter()
        .filter(|b| {
            needle
                .as_deref()
                .is_none_or(|n| b.name.to_lowercase().contains(n))
        })
        .map(recipient_view)
        .collect();
    Ok(
        json!({ "provider": "airwallex", "connection_id": c.id, "recipients": found,
        "note": "Airwallex beneficiaries in USD can be paid; add or change them in Airwallex" }),
    )
}

/// The rail `method` is sent by, or why Airwallex can't send it.
fn rail_for(method: Method) -> Result<AirwallexRail, CommandError> {
    method.airwallex_rail().ok_or_else(|| {
        CommandError::Invalid(
            "Airwallex sends FedNow, not RTP (real_time_payment); choose fednow".into(),
        )
    })
}

/// Whether `b` is paid by `rail`: ACH accepts a next-day ACH beneficiary.
pub(super) fn has_rail(b: &Beneficiary, rail: AirwallexRail) -> bool {
    b.methods
        .iter()
        .any(|r| *r == rail || (rail == AirwallexRail::Ach && *r == AirwallexRail::NextDayAch))
}

pub(super) async fn propose(
    cx: &mut Cx<'_>,
    c: &BankConnection,
    vendor: &store::Vendor,
    method: Method,
    recipient_id: &str,
    reason: Option<String>,
) -> Result<Value, CommandError> {
    let rail = rail_for(method)?;
    require_beneficiaries(cx, c).await?;
    let b = client(cx, c)
        .await?
        .beneficiary(recipient_id.trim())
        .await
        .map_err(refused_reading)?
        .ok_or(CommandError::NotFound("beneficiary in Airwallex"))?;
    if !payable(&b) {
        return Err(CommandError::Invalid(format!(
            "{} is a {} beneficiary; Payvy pays USD beneficiaries from the USD wallet",
            b.name, b.currency
        )));
    }
    if !has_rail(&b, rail) {
        let can: Vec<&str> = b.methods.iter().map(|r| method_of(*r).as_str()).collect();
        return Err(CommandError::Invalid(format!(
            "{} isn't set up for {} in Airwallex; it can be paid by {}. The rail belongs to the beneficiary: choose one that has it, or add it in Airwallex",
            b.name,
            method.as_str(),
            if can.is_empty() {
                "nothing yet".into()
            } else {
                can.join(", ")
            }
        )));
    }
    let (_, view) = propose_beneficiary(cx, c, vendor, method, &b, reason.as_deref(), None).await?;
    Ok(json!({ "proposal": view, "next": "a person accepts it with vendor.accept_payee" }))
}

/// Proposes `b` as the vendor's payee by `method`, with the destination
/// fingerprint a person's acceptance will accept. `originated_by` is who
/// the details came from when not the caller (a vendor contact, #213).
/// Returns the proposal and its view.
pub(super) async fn propose_beneficiary(
    cx: &mut Cx<'_>,
    c: &BankConnection,
    vendor: &store::Vendor,
    method: Method,
    b: &Beneficiary,
    reason: Option<&str>,
    originated_by: Option<&str>,
) -> Result<(Payee, Value), CommandError> {
    let p = store::insert_payee_proposal(
        &mut cx.tx,
        cx.org,
        &NewPayee {
            vendor_id: vendor.id,
            connection_id: c.id,
            recipient_id: &b.id,
            recipient_name: &b.name,
            method: method.as_str(),
            destination: &b.display,
            reason,
            proposed_by: &cx.actor.name,
            originated_by,
            created_at: cx.now,
        },
    )
    .await?;
    let p = store::airwallex::set_payee_fingerprint(&mut cx.tx, p.id, &b.fingerprint).await?;
    let accepters = bank::payee_accepters(cx).await?;
    let view = bank::payee_view(cx, &p, &accepters);
    cx.emit(
        "vendor.payee_proposed",
        vendor.id,
        json!({ "vendor_id": vendor.id, "proposal_id": p.id, "provider": "airwallex",
                "recipient_name": p.recipient_name, "method": p.method,
                "destination": p.destination, "origin": p.origin() }),
    )
    .await?;
    Ok((p, view))
}

/// The beneficiary of `p` as it is now, refused unless it is still the
/// destination a person accepted (or, at acceptance, proposed).
async fn same_destination(
    cx: &mut Cx<'_>,
    c: &BankConnection,
    p: &Payee,
    again: &str,
) -> Result<Beneficiary, CommandError> {
    require_beneficiaries(cx, c).await?;
    let found = client(cx, c)
        .await?
        .beneficiary(&p.recipient_id)
        .await
        .map_err(refused_reading)?;
    let Some(b) = found else {
        return Err(CommandError::Conflict(format!(
            "the Airwallex beneficiary {} is gone; {again}",
            p.recipient_name
        )));
    };
    if p.destination_fingerprint.as_deref() != Some(b.fingerprint.as_str()) {
        return Err(CommandError::Conflict(format!(
            "the bank details of Airwallex beneficiary {} changed since they were {}; nothing is sent there until {again}",
            p.recipient_name,
            if p.status == "proposed" {
                "proposed"
            } else {
                "accepted"
            }
        )));
    }
    Ok(b)
}

/// At acceptance: the beneficiary still has the destination proposed.
pub(super) async fn check_accept(
    cx: &mut Cx<'_>,
    c: &BankConnection,
    p: &Payee,
) -> Result<(), CommandError> {
    same_destination(cx, c, p, "propose the payee again").await?;
    Ok(())
}

/// Before any payment, preview or commit: the beneficiary still has the
/// accepted destination and the rail, the key isn't known to be refused
/// transfers, and FedNow's limit holds. On preview, Airwallex validates
/// the transfer (creating nothing) and its fee is returned.
pub(super) async fn check_release(
    cx: &mut Cx<'_>,
    c: &BankConnection,
    p: &Payee,
    amount_cents: i64,
) -> Result<Value, CommandError> {
    let method = Method::parse(&p.method)
        .ok_or_else(|| anyhow::anyhow!("payee {} has unknown method {}", p.id, p.method))?;
    let rail = rail_for(method).map_err(|e| CommandError::Conflict(e.to_string()))?;
    if let Some(d) = store::airwallex::get(&mut cx.tx, c.id).await?
        && d.transfers == "refused"
    {
        return Err(CommandError::Conflict(
            "Airwallex refused this key permission to create transfers; replace the key (bank.replace_token) with one that has Transfers Write".into(),
        ));
    }
    if rail == AirwallexRail::FedNow && amount_cents > FEDNOW_LIMIT_CENTS {
        return Err(CommandError::Conflict(
            "FedNow sends at most $500,000.00 a payment; pay this by domestic_wire or ach".into(),
        ));
    }
    let b = same_destination(
        cx,
        c,
        p,
        "a person proposes and accepts the payee again (vendor.propose_payee, vendor.accept_payee)",
    )
    .await?;
    if !has_rail(&b, rail) {
        return Err(CommandError::Conflict(format!(
            "Airwallex beneficiary {} no longer pays by {}; propose and accept the payee again",
            b.name,
            method.as_str()
        )));
    }
    if !cx.preview {
        return Ok(json!({ "destination_checked": true }));
    }
    // Validation creates nothing. Its request_id is its own, never an
    // attempt key, so it can't collide with a real transfer.
    let req = TransferRequest::new(
        format!("payvy-validate-{}", Uuid::new_v4().simple()),
        &p.recipient_id,
        CURRENCY,
        CURRENCY,
        amount_cents,
        rail,
        "Payvy preview",
    );
    let client = client(cx, c).await?;
    match client.validate_transfer(&req).await {
        Ok(v) => Ok(json!({ "destination_checked": true, "validated": true,
            "fee_cents": v.fee_minor, "fee_currency": v.fee_currency })),
        Err(BankError::Refused(m)) => Err(CommandError::Conflict(format!(
            "Airwallex would refuse this payment: {m}"
        ))),
        Err(BankError::Unauthorized(m)) => Err(CommandError::Conflict(format!(
            "Airwallex refused this key ({m}); it needs Transfers Write to pay. Replace the key with bank.replace_token"
        ))),
        // A preview isn't blocked by a slow answer; the payment is
        // checked again when it is created.
        Err(BankError::Unclear(_)) => Ok(json!({ "destination_checked": true, "validated": false,
            "note": "Airwallex didn't answer the validation clearly; it checks the transfer again when it is created" })),
    }
}

// ── Sending and watching ────────────────────────────────────────────────────

/// What a send or a look is for: one payment, or a group's one transfer.
pub(super) struct Attempt<'a> {
    pub payment: Option<Uuid>,
    pub group: Option<Uuid>,
    pub key: &'a str,
    pub amount_cents: i64,
    pub reference: String,
    pub created_at: DateTime<Utc>,
    /// The payment's status before this answer (`sent` makes FAILED a
    /// return).
    pub status: &'a str,
    pub transaction_id: Option<&'a str>,
}

fn matches(t: &Transfer, payee: &Payee, a: &Attempt<'_>) -> bool {
    // The wallet is the client's login (x-login-as): a transfer found
    // under it was made from that wallet.
    t.beneficiary_id == payee.recipient_id
        && t.amount_minor == a.amount_cents
        && t.source_currency.eq_ignore_ascii_case(CURRENCY)
        && t.transfer_currency.eq_ignore_ascii_case(CURRENCY)
}

/// Creates the transfer (within a day of the first attempt), or looks
/// it up (after). Never creates twice under one key.
///
/// Before every create Payvy first looks the key up in Airwallex. The key
/// is deterministic (bill and attempt number), and Airwallex refuses a
/// repeated `request_id` for only 7 days: if the database write after a
/// create were lost and the bill released again later, the same key would
/// be sent again after Airwallex had forgotten it, and a second transfer
/// made. The lookup (Airwallex's last 30 days) closes that gap. A lookup
/// that fails sends nothing.
pub(super) async fn send(
    cx: &mut Cx<'_>,
    c: &BankConnection,
    payee: &Payee,
    a: &Attempt<'_>,
) -> Result<Result<Observed, BankError>, CommandError> {
    let method = Method::parse(&payee.method)
        .ok_or_else(|| anyhow::anyhow!("payee {} has unknown method {}", payee.id, payee.method))?;
    let Some(rail) = method.airwallex_rail() else {
        return Ok(Err(BankError::Refused(
            "Airwallex sends FedNow, not RTP".into(),
        )));
    };
    let client = client(cx, c).await?;
    if cx.now - a.created_at >= RESEND_WINDOW {
        return look_up(cx, c, &client, payee, a).await;
    }
    match client.transfer_by_request_id(a.key, "").await {
        Ok(Some(t)) => return adopt(cx, c, payee, a, t).await,
        Ok(None) => {}
        Err(BankError::Unauthorized(m)) => {
            store::airwallex::set_transfers(&mut cx.tx, c.id, "refused").await?;
            return Ok(Err(BankError::Unauthorized(format!(
                "Airwallex refused to read transfers ({m}); the key needs Transfers Write. Replace it with bank.replace_token"
            ))));
        }
        Err(e) => return Ok(Err(e)),
    }
    let req = TransferRequest::new(
        a.key,
        &payee.recipient_id,
        CURRENCY,
        CURRENCY,
        a.amount_cents,
        rail,
        a.reference.clone(),
    );
    match client.create_transfer(&req).await {
        Ok(CreateTransferOutcome::Created(t)) => {
            store::airwallex::set_transfers(&mut cx.tx, c.id, "allowed").await?;
            let approval = if t.status == "IN_APPROVAL" {
                "on"
            } else {
                "off"
            };
            store::airwallex::set_approval(&mut cx.tx, c.id, approval).await?;
            observed(cx, c, a, t).await
        }
        Ok(CreateTransferOutcome::AlreadyExists(t)) => {
            store::airwallex::set_transfers(&mut cx.tx, c.id, "allowed").await?;
            adopt(cx, c, payee, a, t).await
        }
        Err(BankError::Unauthorized(m)) => {
            store::airwallex::set_transfers(&mut cx.tx, c.id, "refused").await?;
            Ok(Err(BankError::Unauthorized(format!(
                "Airwallex refused to create the transfer ({m}); the key needs Transfers Write. Replace it with bank.replace_token"
            ))))
        }
        Err(e) => Ok(Err(e)),
    }
}

/// A transfer Airwallex holds under this key: the payment's only if it
/// pays the same beneficiary the same amount in USD. Anything else is
/// left for a person.
async fn adopt(
    cx: &mut Cx<'_>,
    c: &BankConnection,
    payee: &Payee,
    a: &Attempt<'_>,
    t: Transfer,
) -> Result<Result<Observed, BankError>, CommandError> {
    if matches(&t, payee, a) {
        return observed(cx, c, a, t).await;
    }
    tracing::warn!(payment = ?a.payment, group = ?a.group,
        "Airwallex holds a different transfer under this request_id; left for a person");
    store::airwallex::set_bank_status(&mut cx.tx, a.payment, a.group, Some("request_id_mismatch"))
        .await?;
    Ok(Err(BankError::Unclear(
        "Airwallex holds a different transfer under this payment's request_id; check Airwallex for this payment".into(),
    )))
}

async fn look_up(
    cx: &mut Cx<'_>,
    c: &BankConnection,
    client: &Airwallex,
    payee: &Payee,
    a: &Attempt<'_>,
) -> Result<Result<Observed, BankError>, CommandError> {
    let from = a
        .created_at
        .date_naive()
        .format("%Y-%m-%dT00:00:00Z")
        .to_string();
    match client.transfer_by_request_id(a.key, &from).await {
        Ok(Some(t)) => adopt(cx, c, payee, a, t).await,
        Ok(None) => Ok(Err(BankError::Unclear(
            "Airwallex has no transfer under this payment's request_id yet; check Airwallex for this payment".into(),
        ))),
        Err(e) => Ok(Err(e)),
    }
}

/// Where a transfer Payvy already has stands.
pub(super) async fn observe(
    cx: &mut Cx<'_>,
    c: &BankConnection,
    payee: Option<&Payee>,
    a: &Attempt<'_>,
) -> Result<Result<Observed, BankError>, CommandError> {
    let client = client(cx, c).await?;
    if let Some(id) = a.transaction_id {
        return match client.transfer(id).await {
            Ok(t) => observed(cx, c, a, t).await,
            Err(e) => Ok(Err(e)),
        };
    }
    match payee {
        Some(p) => look_up(cx, c, &client, p, a).await,
        None => Ok(Err(BankError::Unclear(
            "this payment's payee is missing".into(),
        ))),
    }
}

/// The transfer as Payvy's status. FAILED after PAID is a return. An
/// unknown status changes nothing: it is recorded on the connection for a
/// person, and the payment is asked about again.
async fn observed(
    cx: &mut Cx<'_>,
    c: &BankConnection,
    a: &Attempt<'_>,
    t: Transfer,
) -> Result<Result<Observed, BankError>, CommandError> {
    let Some(mut status) = t.payvy_status() else {
        tracing::warn!(connection = %c.id, status = %t.status, "unknown Airwallex transfer status");
        store::airwallex::flag_unknown_status(&mut cx.tx, c.id, &t.status, cx.now).await?;
        return Ok(Err(BankError::Unclear(format!(
            "Airwallex reports a transfer status Payvy doesn't know ({}); nothing changed",
            t.status
        ))));
    };
    if status == Status::Failed && a.status == "sent" {
        status = Status::Returned;
    }
    if status == Status::AwaitingBankApproval {
        store::airwallex::set_approval(&mut cx.tx, c.id, "on").await?;
    }
    store::airwallex::set_bank_status(&mut cx.tx, a.payment, a.group, Some(&t.status)).await?;
    Ok(Ok(Observed {
        status,
        transaction_id: Some(t.id),
        request_id: Some(t.request_id).filter(|s| !s.is_empty()),
        failure: t.failure_reason.or_else(|| {
            (status.did_not_pay() || status == Status::Returned).then(|| t.status.clone())
        }),
        link: None,
    }))
}

// ── Waiting on you ──────────────────────────────────────────────────────────

/// Airwallex payments a person should look at, for the inbox.
pub(super) async fn notices(cx: &mut Cx<'_>) -> Result<Vec<Value>, CommandError> {
    let rows = store::airwallex::notices(&mut cx.tx, cx.now - RESEND_WINDOW).await?;
    Ok(rows
        .into_iter()
        .map(|n| {
            let (kind, message) = if n.status == "pending" {
                (
                    "airwallex_unfunded",
                    "Airwallex can't fund this payment: add USD to the wallet, or cancel the transfer in Airwallex",
                )
            } else {
                (
                    "airwallex_check",
                    "Check Airwallex for this payment: Payvy has no clear answer and won't create it again",
                )
            };
            json!({ "kind": kind, "message": message, "payment_id": n.payment_id,
                    "group_id": n.group_id, "bill_id": n.bill_id, "vendor_id": n.vendor_id,
                    "invoice_number": n.invoice_number, "amount_cents": n.amount_cents,
                    "status": n.status, "bank_status": n.bank_status, "since": n.created_at })
        })
        .collect())
}
