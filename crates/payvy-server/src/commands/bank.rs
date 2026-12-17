//! The customer's bank: connecting it, and who each vendor is paid to.
//! Payvy keeps the bank's API token sealed and the recipient's id; account
//! numbers stay in the bank, and people see only the last four digits.

use payvy_pay::{BankError, Mercury, Method, Mode, Rho, RhoTransactionQuery};
use payvy_store::{self as store, BankConnection, NewConnection, NewPayee};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use super::provider::{self, Capability, Provider};
use super::{CommandError, Cx, text};

impl From<BankError> for CommandError {
    fn from(e: BankError) -> Self {
        match e {
            BankError::Unauthorized(m) => CommandError::Bank(format!(
                "the bank refused Payvy's token ({m}); a person reconnects with bank.connect"
            )),
            BankError::Refused(m) => CommandError::Bank(format!("the bank refused: {m}")),
            BankError::Unclear(m) => {
                CommandError::Bank(format!("the bank didn't answer clearly: {m}"))
            }
        }
    }
}

pub(super) fn sealed_as(connection: Uuid) -> String {
    format!("bank:{connection}")
}

/// Registers a webhook for a new production Mercury connection, so payment
/// updates arrive as they happen. Never fails the connection: without it,
/// the payment checker still asks Mercury every minute.
async fn register_webhook(cx: &mut Cx<'_>, c: &BankConnection, client: &Mercury) -> Value {
    let Some(base) = cx.bank().ok().and_then(|b| b.webhook_base.clone()) else {
        return json!(
            "Payvy checks payments with Mercury every minute (no webhook address is configured)."
        );
    };
    if c.environment != "production" {
        return json!(
            "Payvy checks payments with Mercury every minute (Mercury's sandbox has no webhooks)."
        );
    }
    let url = format!("{base}/webhooks/mercury/{}/{}", cx.org, c.id);
    let result = match client.create_webhook(&url).await {
        Ok(w) => match cx.bank() {
            Ok(bank) => {
                match bank
                    .sealer
                    .seal(cx.org, &crate::mercury_webhook::sealed_as(c.id), &w.secret)
                {
                    Ok(sealed) => store::set_connection_webhook(&mut cx.tx, c.id, &w.id, &sealed)
                        .await
                        .map(|()| w.id)
                        .map_err(|e| format!("{e:#}")),
                    Err(e) => Err(format!("{e:#}")),
                }
            }
            Err(_) => Err("bank settings unavailable".into()),
        },
        Err(BankError::Unauthorized(m) | BankError::Refused(m) | BankError::Unclear(m)) => Err(m),
    };
    match result {
        Ok(id) => {
            tracing::info!(connection = %c.id, webhook = %id, "Mercury webhook registered");
            json!(
                "Mercury tells Payvy about payments as they happen; Payvy also checks every minute."
            )
        }
        Err(m) => {
            tracing::warn!(connection = %c.id, "Mercury webhook not registered: {m}");
            json!(format!(
                "Payvy checks payments with Mercury every minute. Mercury didn't accept a webhook ({m}); a token allowed to manage webhooks gets updates as they happen."
            ))
        }
    }
}

/// Removes the webhook of a connection being retired. Best effort: payment
/// polling retains the original connection and credentials. Signed deliveries
/// already in flight can still refresh payments tied to that connection.
pub(super) async fn remove_webhook(cx: &Cx<'_>, c: &BankConnection) {
    let Some(id) = &c.webhook_id else { return };
    if cx.preview || !Provider::of(c).is_ok_and(|p| p.can(Capability::Webhooks)) {
        return;
    }
    let result = match mercury(cx, c, Capability::Webhooks) {
        Ok(client) => client
            .delete_webhook(id)
            .await
            .map_err(|e| format!("{e:?}")),
        Err(e) => Err(format!("{e:?}")),
    };
    if let Err(e) = result {
        tracing::warn!(connection = %c.id, webhook = %id, "couldn't remove Mercury webhook: {e}");
    }
}

/// A Mercury client for this connection, with its token unsealed, for
/// something it can do. Callers choose the Mercury arm of a match on
/// [`Provider`] first; a connection of another bank is refused here too.
pub(super) fn mercury(
    cx: &Cx<'_>,
    c: &BankConnection,
    what: Capability,
) -> Result<Mercury, CommandError> {
    match provider::require(c, what)? {
        Provider::Mercury => {}
        p @ (Provider::Rho | Provider::Ramp | Provider::Nacha | Provider::Airwallex) => {
            return Err(p.unsupported(what));
        }
    }
    let bank = cx.bank()?;
    let token = bank
        .sealer
        .open(cx.org, &sealed_as(c.id), &c.token_sealed)?;
    let base = match c.environment.as_str() {
        "sandbox" => &bank.mercury_sandbox,
        _ => &bank.mercury_production,
    };
    Ok(Mercury::new(base, &token)?)
}

fn none_connected() -> CommandError {
    CommandError::Conflict(
        "no paying bank is connected; a person connects one with bank.connect".into(),
    )
}

/// A live paying connection by id: the one a command or a stored row
/// (a payee, an invitation, a card) names.
pub(super) async fn live_by_id(cx: &mut Cx<'_>, id: Uuid) -> Result<BankConnection, CommandError> {
    store::live_paying_connection_by_id(&mut cx.tx, id)
        .await?
        .ok_or_else(|| {
            CommandError::Conflict(
                "that bank connection is disconnected or isn't a paying bank; bank.get lists the live ones".into(),
            )
        })
}

/// The paying connection a command that needs `what` uses (#242): the one
/// it names, else the default when it can, else the oldest that can. With
/// none that can, the "not supported by <bank>" refusal of the default (or
/// the only one), as with a single bank.
pub(super) async fn pick(
    cx: &mut Cx<'_>,
    named: Option<Uuid>,
    what: Capability,
) -> Result<BankConnection, CommandError> {
    if let Some(id) = named {
        let c = live_by_id(cx, id).await?;
        provider::require(&c, what)?;
        return Ok(c);
    }
    let all = store::live_paying_connections(&mut cx.tx).await?;
    let Some(first) = all.first().cloned() else {
        return Err(none_connected());
    };
    for c in all {
        if Provider::of(&c)?.can(what) {
            return Ok(c);
        }
    }
    provider::require(&first, what)?;
    Ok(first)
}

/// [`pick`], but when no connection is named and a live connection of
/// `kind` can do `what`, that one: the input's shape says which bank it is
/// for (Airwallex form fields, a Mercury token).
pub(super) async fn pick_kind(
    cx: &mut Cx<'_>,
    named: Option<Uuid>,
    what: Capability,
    kind: Option<Provider>,
) -> Result<BankConnection, CommandError> {
    if named.is_none()
        && let Some(kind) = kind
    {
        for c in store::live_paying_connections(&mut cx.tx).await? {
            if Provider::of(&c)? == kind && kind.can(what) {
                return Ok(c);
            }
        }
    }
    pick(cx, named, what).await
}

/// A Rho client for this connection, with its token unsealed, for
/// something it can do.
pub(super) fn rho_client(
    cx: &Cx<'_>,
    c: &BankConnection,
    what: Capability,
) -> Result<Rho, CommandError> {
    match provider::require(c, what)? {
        Provider::Rho => {}
        p @ (Provider::Mercury | Provider::Ramp | Provider::Nacha | Provider::Airwallex) => {
            return Err(p.unsupported(what));
        }
    }
    let bank = cx.bank()?;
    let token = bank
        .sealer
        .open(cx.org, &sealed_as(c.id), &c.token_sealed)?;
    let base = match c.environment.as_str() {
        "sandbox" => &bank.rho_sandbox,
        _ => &bank.rho_production,
    };
    Ok(Rho::new(base, &token)?)
}

/// The live read-only connection of `p`.
async fn live_read_only(cx: &mut Cx<'_>, p: Provider) -> Result<BankConnection, CommandError> {
    store::live_read_connection(&mut cx.tx, p.as_str())
        .await?
        .ok_or_else(|| {
            CommandError::Conflict(format!(
                "no read-only {} connection; a person connects one with bank.connect",
                p.name()
            ))
        })
}

/// The connection that answers `what`: a paying bank when one can
/// (Airwallex reads its own wallet; the default first), otherwise a live
/// read-only one beside them.
async fn live_reader(cx: &mut Cx<'_>, what: Capability) -> Result<BankConnection, CommandError> {
    for c in store::live_paying_connections(&mut cx.tx).await? {
        if Provider::of(&c)?.can(what) {
            return Ok(c);
        }
    }
    let mut readers = Provider::ALL
        .into_iter()
        .filter(|p| p.read_only() && p.can(what));
    let first = readers
        .next()
        .ok_or_else(|| Provider::Mercury.unsupported(what))?;
    for p in std::iter::once(first).chain(readers) {
        if let Some(c) = store::live_read_connection(&mut cx.tx, p.as_str()).await? {
            return Ok(c);
        }
    }
    live_read_only(cx, first).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Connect {
    provider: String,
    token: Option<String>,
    /// Airwallex: the API key's client ID and the key, sealed together.
    client_id: Option<String>,
    api_key: Option<String>,
    environment: Option<String>,
    mode: Option<String>,
    account_id: Option<String>,
    /// Really retire the live connection and start clean, when it is
    /// the same account bank.replace_token would keep. Without it,
    /// connecting again for the same account is refused.
    #[serde(default)]
    replace: bool,
    // NACHA originator fields (when provider == "nacha")
    bank_name: Option<String>,
    destination_routing: Option<String>,
    odfi_routing: Option<String>,
    immediate_origin: Option<String>,
    company_id: Option<String>,
    company_name: Option<String>,
    entry_description: Option<String>,
    default_sec_code: Option<String>,
    line_ending: Option<String>,
    #[serde(default)]
    balanced: bool,
    offset_routing: Option<String>,
    offset_account: Option<String>,
    offset_account_type: Option<String>,
    #[serde(default)]
    include_addenda: bool,
}

/// Rho is read-only: it validates with accounts:read, never retires the
/// paying connection, and stores mode read_only so the pay path can't
/// pick it up by mistake.
async fn connect_rho(cx: &mut Cx<'_>, input: &Connect) -> Result<Value, CommandError> {
    let bank = cx.bank()?;
    if let Some(m) = input.mode.as_deref()
        && m != "read_only"
    {
        return Err(CommandError::Invalid(
            "Rho is read-only; mode is read_only".into(),
        ));
    }
    let environment = input.environment.as_deref().unwrap_or("production");
    let base = match environment {
        "production" => &bank.rho_production,
        "sandbox" => &bank.rho_sandbox,
        _ => {
            return Err(CommandError::Invalid(
                "environment is production or sandbox".into(),
            ));
        }
    };
    let token = input.token.as_deref().map(str::trim).unwrap_or("");
    if token.is_empty() {
        return Err(CommandError::Invalid("token can't be empty".into()));
    }
    let client = Rho::new(base, token)?;
    let accounts = client.accounts().await.map_err(|e| match e {
        BankError::Unauthorized(m) => CommandError::Invalid(format!(
            "Rho refused this token ({m}); create one in Rho Settings > API > Access Tokens with accounts:read and transactions:read, or reconnect — tokens expire after 45 days unused"
        )),
        e => e.into(),
    })?;
    let account = match &input.account_id {
        Some(id) => accounts
            .iter()
            .find(|a| a.id == *id)
            .ok_or_else(|| CommandError::Invalid(format!("no Rho account {id}")))?,
        None if accounts.len() == 1 => &accounts[0],
        None if accounts.is_empty() => {
            return Err(CommandError::Invalid(
                "Rho returned no accounts for this token".into(),
            ));
        }
        // Several accounts: the first is the display account; every
        // account stays readable through bank.accounts.
        None => &accounts[0],
    };
    let id = Uuid::new_v4();
    let sealed = bank.sealer.seal(cx.org, &sealed_as(id), token)?;
    let previous = store::live_read_connection(&mut cx.tx, Provider::Rho.as_str()).await?;
    let replaced = match &previous {
        Some(p) => store::retire_connection_by_id(&mut cx.tx, p.id, cx.now, &cx.actor.name).await?,
        None => false,
    };
    let c = store::insert_connection(
        &mut cx.tx,
        cx.org,
        &NewConnection {
            id,
            provider: Provider::Rho.as_str(),
            environment,
            mode: "read_only",
            account_id: &account.id,
            account_name: &account.name,
            token_sealed: &sealed,
            created_at: cx.now,
            created_by: &cx.actor.name,
        },
    )
    .await?;
    cx.emit(
        "bank.connected",
        c.id,
        json!({ "connection_id": c.id, "provider": "rho", "environment": environment,
                "mode": "read_only", "capability": "read_only", "account_name": account.name,
                "replaced_previous": replaced }),
    )
    .await?;
    Ok(json!({ "connection": c, "capability": "read_only",
        "display_account": { "id": account.id, "name": account.name },
        "note": if input.account_id.is_none() && accounts.len() > 1 {
            format!("{} is the display account (the first of {} Rho accounts); every account stays readable with bank.accounts. Pass account_id to choose another.", account.name, accounts.len())
        } else {
            format!("{} is the display account; every account stays readable with bank.accounts.", account.name)
        },
        "how_it_works": "Rho is read-only in Payvy: it shows accounts, balances and transactions (bank.accounts, bank.transactions). It cannot pay bills — releases still go through a paying bank such as Mercury." }))
}

/// Refuses to retire `c` while it manages a funded or unconfirmed card
/// limit. Only that connection's cards count.
pub(super) async fn ensure_card_limits_can_disconnect(
    cx: &mut Cx<'_>,
    c: &BankConnection,
) -> Result<(), CommandError> {
    let rolling_window = match Provider::of(c)? {
        Provider::Mercury => true,
        Provider::Airwallex => false,
        Provider::Rho | Provider::Nacha | Provider::Ramp => return Ok(()),
    };
    if store::cards::funding::needs_connection(&mut cx.tx, c.id, rolling_window).await? {
        return Err(CommandError::Conflict("This connection is managing a funded or unconfirmed card limit. Settle the release, reconcile the card, or confirm a return to bank-managed funding before disconnecting.".into()));
    }
    Ok(())
}

/// What re-connecting the same account detaches: its accepted payees and
/// cards on file (they belong to the old row). Refuses while one of its
/// cards manages a funded limit.
pub(super) async fn detaches(
    cx: &mut Cx<'_>,
    prev: &BankConnection,
) -> Result<Value, CommandError> {
    ensure_card_limits_can_disconnect(cx, prev).await?;
    let (payees, cards) = store::connection_dependents(&mut cx.tx, prev.id).await?;
    Ok(
        json!({ "connection_id": prev.id, "accepted_payees": payees, "cards_on_file": cards,
               "note": "retiring this connection stops its payees and cards applying; bank.replace_token keeps them. Other banks' payees are untouched" }),
    )
}

/// Retires `old`, the connection a re-connect of the same account
/// replaces, and removes its webhook. What it did, for the event: the old
/// id, and the vendors whose preferred bank it was (now cleared).
pub(super) async fn retire_replaced(
    cx: &mut Cx<'_>,
    old: &BankConnection,
) -> Result<Value, CommandError> {
    let (_, cleared) = store::retire_connection(&mut cx.tx, old.id, cx.now, &cx.actor.name).await?;
    remove_webhook(cx, old).await;
    Ok(
        json!({ "connection_id": old.id, "was_default": old.is_default,
               "preferred_cleared_for": cleared }),
    )
}

pub async fn connect(cx: &mut Cx<'_>, input: Connect) -> Result<Value, CommandError> {
    store::lock_bank(&mut cx.tx, cx.org).await?;
    let provider = Provider::parse(&input.provider);
    // Connecting another bank adds it beside the others (#242); only
    // re-connecting the same account replaces a connection, and each
    // provider's connect checks that one's card limits before retiring it.
    if provider == Some(Provider::Nacha) {
        if input.token.as_deref().is_some_and(|t| !t.trim().is_empty()) {
            return Err(CommandError::Invalid(
                "NACHA connections do not take an API token".into(),
            ));
        }
        return super::nacha::connect(
            cx,
            super::nacha::ConnectNacha {
                bank_name: input.bank_name.as_deref(),
                destination_routing: input.destination_routing.as_deref(),
                odfi_routing: input.odfi_routing.as_deref(),
                immediate_origin: input.immediate_origin.as_deref(),
                company_id: input.company_id.as_deref(),
                company_name: input.company_name.as_deref(),
                entry_description: input.entry_description.as_deref(),
                default_sec_code: input.default_sec_code.as_deref(),
                line_ending: input.line_ending.as_deref(),
                balanced: input.balanced,
                offset_routing: input.offset_routing.as_deref(),
                offset_account: input.offset_account.as_deref(),
                offset_account_type: input.offset_account_type.as_deref(),
                include_addenda: input.include_addenda,
            },
        )
        .await;
    }
    cx.bank()?;
    match provider {
        Some(Provider::Mercury) => connect_mercury(cx, input).await,
        Some(Provider::Rho) => connect_rho(cx, &input).await,
        Some(Provider::Airwallex) => {
            if input.token.is_some() || input.mode.is_some() {
                return Err(CommandError::Invalid(
                    "Airwallex takes client_id and api_key, not token or mode".into(),
                ));
            }
            super::airwallex::connect(
                cx,
                super::airwallex::ConnectInput {
                    client_id: input.client_id.as_deref(),
                    api_key: input.api_key.as_deref(),
                    environment: input.environment.as_deref(),
                    account_id: input.account_id.as_deref(),
                    replace: input.replace,
                },
            )
            .await
        }
        // NACHA connected above, before the secrets key is needed.
        Some(Provider::Ramp | Provider::Nacha) | None => Err(CommandError::Invalid(
            "provider is mercury, rho, airwallex or nacha (Ramp connects via OAuth)".into(),
        )),
    }
}

async fn connect_mercury(cx: &mut Cx<'_>, input: Connect) -> Result<Value, CommandError> {
    let bank = cx.bank()?;
    let environment = input.environment.unwrap_or_else(|| "production".into());
    let base = match environment.as_str() {
        "production" => &bank.mercury_production,
        "sandbox" => &bank.mercury_sandbox,
        _ => {
            return Err(CommandError::Invalid(
                "environment is production or sandbox".into(),
            ));
        }
    };
    let mode = match input.mode.as_deref() {
        None => Mode::Request,
        Some(m) => Mode::parse(m)
            .ok_or_else(|| CommandError::Invalid("mode is request or direct".into()))?,
    };
    let token = input.token.as_deref().map(str::trim).unwrap_or("");
    if token.is_empty() {
        return Err(CommandError::Invalid("token can't be empty".into()));
    }
    let client = Mercury::new(base, token)?;
    let accounts = client.accounts().await.map_err(|e| match e {
        BankError::Unauthorized(m) | BankError::Refused(m) => {
            CommandError::Invalid(format!("Mercury refused this token: {m}. Payvy first reads the accounts, so the token needs read access to accounts (and transactions and recipients); for approval in Mercury, a Custom token with those plus RequestSendMoney. Mercury can't add scopes to a Custom token later: make a new one"))
        }
        e => e.into(),
    })?;
    let active: Vec<_> = accounts.iter().filter(|a| a.status == "active").collect();
    let account = match &input.account_id {
        Some(id) => active
            .iter()
            .find(|a| a.id == *id)
            .ok_or_else(|| CommandError::Invalid(format!("no active Mercury account {id}")))?,
        None if active.len() == 1 => &active[0],
        None => {
            let names: Vec<String> = active
                .iter()
                .map(|a| format!("{} ({})", a.name, a.id))
                .collect();
            return Err(CommandError::Invalid(format!(
                "pick the account bills are paid from with account_id: {}",
                if names.is_empty() {
                    "none are active".into()
                } else {
                    names.join(", ")
                }
            )));
        }
    };
    // Another bank, or another Mercury account, is added beside the live
    // ones (#242). Only this same account again replaces its connection.
    let previous = store::live_paying_for_account(
        &mut cx.tx,
        Provider::Mercury.as_str(),
        &environment,
        &account.id,
    )
    .await?;
    if previous.is_some() && !input.replace {
        return Err(CommandError::Conflict(format!(
            "{} is already connected. To swap its token for a new one without detaching its payees and cards, use bank.replace_token; pass replace: true only to retire this connection and start clean",
            account.name
        )));
    }
    let detaches = match &previous {
        Some(prev) => Some(detaches(cx, prev).await?),
        None => None,
    };
    let id = Uuid::new_v4();
    let sealed = bank.sealer.seal(cx.org, &sealed_as(id), token)?;
    let replaced = match &previous {
        Some(old) => retire_replaced(cx, old).await?,
        None => json!(null),
    };
    let c = store::insert_connection(
        &mut cx.tx,
        cx.org,
        &NewConnection {
            id,
            provider: Provider::Mercury.as_str(),
            environment: &environment,
            mode: mode.as_str(),
            account_id: &account.id,
            account_name: &account.name,
            token_sealed: &sealed,
            created_at: cx.now,
            created_by: &cx.actor.name,
        },
    )
    .await?;
    cx.emit(
        "bank.connected",
        c.id,
        json!({ "connection_id": c.id, "provider": "mercury", "environment": environment,
                "mode": mode.as_str(), "account_name": account.name,
                "replaced_previous": !replaced.is_null(), "replaced": replaced,
                "is_default": c.is_default }),
    )
    .await?;
    let updates = if cx.preview {
        json!("On connecting, Payvy asks Mercury to tell it about payments as they happen.")
    } else {
        register_webhook(cx, &c, &client).await
    };
    let c = store::get_connection(&mut cx.tx, c.id).await?.unwrap_or(c);
    let how = match mode {
        Mode::Request => {
            "Payments wait in Mercury for approval by a Mercury admin other than the token's creator. The token needs read access to accounts, transactions and recipients, plus RequestSendMoney."
        }
        Mode::Direct => {
            "Mercury sends payments as soon as a person releases them in Payvy. The token must allow this server's IP address."
        }
    };
    let mut out = json!({ "connection": c, "how_payments_work": how, "payment_updates": updates,
                          "default": default_note(&c) });
    if let Some(d) = detaches {
        out["detaches"] = d;
    }
    Ok(out)
}

/// What a new paying connection means for the default bank.
pub(super) fn default_note(c: &BankConnection) -> &'static str {
    if c.is_default {
        "This is the default paying bank: vendors without a preferred bank are paid through it."
    } else {
        "Added beside the company's other paying banks; the default stays as it was. Make this one the default with bank.set_default, or set a vendor's preferred bank with vendor.set_preferred_bank."
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReplaceToken {
    /// Mercury's new token.
    token: Option<String>,
    /// Airwallex's new client ID and API key.
    client_id: Option<String>,
    api_key: Option<String>,
    /// Change how payments are sent (request/direct) with the token.
    mode: Option<String>,
    /// Which connection, when several could take this credential.
    connection_id: Option<Uuid>,
}

/// The connection a new credential is for: the one named, else the only
/// live connection of the bank whose kind of credential was given (a token
/// is Mercury's, a client ID and key Airwallex's), else the usual pick.
async fn token_target(
    cx: &mut Cx<'_>,
    input: &ReplaceToken,
) -> Result<BankConnection, CommandError> {
    if input.connection_id.is_some() {
        return pick(cx, input.connection_id, Capability::ReplaceToken).await;
    }
    let kind = if input.token.is_some() {
        Some(Provider::Mercury)
    } else if input.client_id.is_some() || input.api_key.is_some() {
        Some(Provider::Airwallex)
    } else {
        None
    };
    let mut of_kind = Vec::new();
    for c in store::live_paying_connections(&mut cx.tx).await? {
        if Some(Provider::of(&c)?) == kind {
            of_kind.push(c);
        }
    }
    match of_kind.len() {
        0 => pick(cx, None, Capability::ReplaceToken).await,
        1 => Ok(of_kind.remove(0)),
        _ => Err(CommandError::Invalid(format!(
            "{} {} accounts are connected; say which with connection_id",
            of_kind.len(),
            kind.map(Provider::name).unwrap_or_default()
        ))),
    }
}

/// Swap the live paying connection's Mercury token for a new one, on
/// the same connection row, so accepted payees and cards on file keep
/// applying. The new token must reach the same account; the webhook is
/// re-registered as on connect, and never fails the command. The token
/// itself never reaches a result, event, error or log.
pub async fn replace_token(cx: &mut Cx<'_>, input: ReplaceToken) -> Result<Value, CommandError> {
    store::lock_bank(&mut cx.tx, cx.org).await?;
    let bank = cx.bank()?;
    let current = token_target(cx, &input).await?;
    match provider::require(&current, Capability::ReplaceToken)? {
        Provider::Mercury => {}
        Provider::Airwallex => {
            if input.token.is_some() || input.mode.is_some() {
                return Err(CommandError::Invalid(
                    "Airwallex takes client_id and api_key, not token or mode".into(),
                ));
            }
            return super::airwallex::replace_token(
                cx,
                &current,
                input.client_id.as_deref(),
                input.api_key.as_deref(),
            )
            .await;
        }
        p @ (Provider::Rho | Provider::Ramp | Provider::Nacha) => {
            return Err(p.unsupported(Capability::ReplaceToken));
        }
    }
    if input.client_id.is_some() || input.api_key.is_some() {
        return Err(CommandError::Invalid(
            "Mercury takes a token, not client_id and api_key".into(),
        ));
    }
    let token = input.token.as_deref().unwrap_or("").trim();
    if token.is_empty() {
        return Err(CommandError::Invalid("token can't be empty".into()));
    }
    let mode = match input.mode.as_deref() {
        None => Mode::parse(&current.mode)
            .ok_or_else(|| CommandError::Invalid("mode is request or direct".into()))?,
        Some(m) => Mode::parse(m)
            .ok_or_else(|| CommandError::Invalid("mode is request or direct".into()))?,
    };
    let base = match current.environment.as_str() {
        "production" => &bank.mercury_production,
        "sandbox" => &bank.mercury_sandbox,
        _ => {
            return Err(CommandError::Invalid(
                "environment is production or sandbox".into(),
            ));
        }
    };
    let client = Mercury::new(base, token)?;
    let accounts = client.accounts().await.map_err(|e| match e {
        BankError::Unauthorized(m) | BankError::Refused(m) => {
            CommandError::Invalid(format!("Mercury refused this token: {m}. Payvy first reads the accounts, so the token needs read access to accounts (and transactions and recipients); for approval in Mercury, a Custom token with those plus RequestSendMoney. Mercury can't add scopes to a Custom token later: make a new one"))
        }
        e => e.into(),
    })?;
    if !accounts
        .iter()
        .any(|a| a.status == "active" && a.id == current.account_id)
    {
        return Err(CommandError::Conflict(format!(
            "the new token doesn't reach {} ({}), the account this connection pays from; use bank.connect for a different account",
            current.account_name, current.account_id
        )));
    }
    if cx.preview {
        return Ok(json!({ "connection": current, "would_replace_token": true,
            "account_name": current.account_name, "mode": mode.as_str(),
            "note": "preview: the token was read against Mercury and nothing was changed" }));
    }
    // Delete the old webhook with the NEW token: the usual reason to
    // replace a token is that the old one is revoked or lacks a
    // permission, so deleting with it would fail quietly and leave a
    // stale webhook posting with a secret that is about to be
    // overwritten. Fall back to the old token only if that fails;
    // never fail the command.
    if let Some(id) = &current.webhook_id
        && client.delete_webhook(id).await.is_err()
    {
        remove_webhook(cx, &current).await;
    }
    let sealed = bank.sealer.seal(cx.org, &sealed_as(current.id), token)?;
    let updated = store::update_connection_token(&mut cx.tx, current.id, &sealed, mode.as_str())
        .await?
        .ok_or(CommandError::NotFound("bank connection"))?;
    cx.emit(
        "bank.token_replaced",
        updated.id,
        json!({ "connection_id": updated.id, "account_name": updated.account_name,
                "replaced_by": cx.actor.name, "at": cx.now,
                "mode_from": current.mode, "mode_to": updated.mode }),
    )
    .await?;
    let updates = register_webhook(cx, &updated, &client).await;
    let updated = store::get_connection(&mut cx.tx, updated.id)
        .await?
        .unwrap_or(updated);
    Ok(json!({ "connection": updated, "payment_updates": updates,
        "note": "payees and cards on file keep applying: they belong to this connection" }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AirwallexWebhookSecret {
    secret: Option<String>,
    /// Which Airwallex connection, when several are live.
    connection_id: Option<Uuid>,
}

pub async fn airwallex_webhook_secret(
    cx: &mut Cx<'_>,
    input: AirwallexWebhookSecret,
) -> Result<Value, CommandError> {
    store::lock_bank(&mut cx.tx, cx.org).await?;
    let c = match input.connection_id {
        Some(id) => live_by_id(cx, id).await?,
        None => {
            match store::live_paying_of_provider(&mut cx.tx, Provider::Airwallex.as_str()).await? {
                Some(c) => c,
                None => pick(cx, None, Capability::Webhooks).await?,
            }
        }
    };
    match Provider::of(&c)? {
        Provider::Airwallex => {}
        p @ (Provider::Mercury | Provider::Rho | Provider::Ramp | Provider::Nacha) => {
            return Err(CommandError::Conflict(format!(
                "this connection is {}, not Airwallex",
                p.name()
            )));
        }
    }
    super::airwallex::set_webhook_secret(cx, &c, input.secret.as_deref()).await
}

pub async fn get(cx: &mut Cx<'_>) -> Result<Value, CommandError> {
    let all = store::live_connections(&mut cx.tx).await?;
    let mut connections = Vec::new();
    for c in &all {
        let mut v = serde_json::to_value(c).map_err(anyhow::Error::from)?;
        let p = Provider::of(c)?;
        v["capability"] = json!(p.label());
        v["provider_name"] = json!(p.name());
        match p {
            Provider::Ramp => v["health"] = super::ramp_health::get(cx, c).await?,
            Provider::Nacha => {
                if let Some(orig) = store::nacha::get_originator(&mut cx.tx, c.id).await? {
                    v["nacha"] = json!(orig);
                }
            }
            Provider::Airwallex => v["airwallex"] = super::airwallex::view(cx, c).await?,
            Provider::Mercury | Provider::Rho => {}
        }
        connections.push(v);
    }
    // Every live paying connection, the default first (#242).
    let paying_ids: Vec<String> = store::live_paying_connections(&mut cx.tx)
        .await?
        .iter()
        .map(|c| c.id.to_string())
        .collect();
    let paying: Vec<Value> = paying_ids
        .iter()
        .filter_map(|id| connections.iter().find(|v| v["id"] == *id).cloned())
        .collect();
    let default = paying.iter().find(|v| v["is_default"] == true).cloned();

    let bank = cx.bank().ok();
    Ok(json!({
        // The default paying connection (kept under its old name).
        "connection": default,
        "paying": paying,
        "connections": connections,
        "ramp_available": bank.is_some_and(|b| b.ramp.is_some()),
        "nacha_available": cx.nacha_vault().is_ok(),
        "outbound_ips": bank.map(|b| b.outbound_ips.clone()).unwrap_or_default(),
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetDefault {
    connection_id: Uuid,
}

/// `bank.set_default`: which paying bank pays a vendor that has no
/// preferred bank (and auto-pays it). Person-only, Admin.
pub async fn set_default(cx: &mut Cx<'_>, input: SetDefault) -> Result<Value, CommandError> {
    store::lock_bank(&mut cx.tx, cx.org).await?;
    let c = live_by_id(cx, input.connection_id).await?;
    let before = store::default_paying_connection(&mut cx.tx).await?;
    if !store::set_default_connection(&mut cx.tx, c.id).await? {
        return Err(CommandError::Conflict(format!(
            "{} is already the default paying bank",
            c.account_name
        )));
    }
    cx.emit(
        "bank.default_set",
        c.id,
        json!({ "connection_id": c.id, "provider": c.provider, "account_name": c.account_name,
                "previous": before.as_ref().map(|b| json!({ "connection_id": b.id, "account_name": b.account_name })) }),
    )
    .await?;
    let c = store::get_connection(&mut cx.tx, c.id).await?.unwrap_or(c);
    Ok(json!({ "connection": c,
               "note": "Vendors without a preferred bank are paid through this one from now on, by release and by auto-pay. Payments already sent keep their bank." }))
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
pub struct Disconnect {
    provider: Option<String>,
    /// Which connection; needed when several paying banks are live.
    connection_id: Option<Uuid>,
}

pub async fn disconnect(cx: &mut Cx<'_>, input: Disconnect) -> Result<Value, CommandError> {
    store::lock_bank(&mut cx.tx, cx.org).await?;
    let named = input.provider.as_deref().map(Provider::parse);
    let c = match (input.connection_id, named) {
        (Some(id), _) => {
            let c = match store::get_connection(&mut cx.tx, id).await? {
                Some(c) if c.retired_at.is_none() => c,
                _ => return Err(CommandError::NotFound("live bank connection")),
            };
            if named.is_some_and(|p| p != Provider::of(&c).ok()) {
                return Err(CommandError::NotFound("live bank connection"));
            }
            c
        }
        (None, Some(Some(p))) if p.read_only() => live_read_only(cx, p).await?,
        (None, named) => {
            // Without an id, the one live paying connection (of that
            // provider, when named). Several: say which.
            let mut found = Vec::new();
            for c in store::live_paying_connections(&mut cx.tx).await? {
                if named.is_none_or(|p| p == Provider::of(&c).ok()) {
                    found.push(c);
                }
            }
            match found.len() {
                0 if named.is_some() => {
                    return Err(CommandError::NotFound("live bank connection"));
                }
                0 => return Err(none_connected()),
                1 => found.remove(0),
                _ => {
                    return Err(CommandError::Invalid(
                        "several paying banks are connected; say which with connection_id".into(),
                    ));
                }
            }
        }
    };
    let p = Provider::of(&c)?;
    ensure_card_limits_can_disconnect(cx, &c).await?;
    let (_, cleared) = store::retire_connection(&mut cx.tx, c.id, cx.now, &cx.actor.name).await?;
    remove_webhook(cx, &c).await;
    // Only this connection's payees and cards stop applying. A sole
    // remaining paying bank becomes the default, as it pays everything
    // anyway; with several left, a person chooses (bank.set_default).
    let mut promoted = None;
    if c.is_default {
        let left = store::live_paying_connections(&mut cx.tx).await?;
        if let [only] = left.as_slice()
            && store::set_default_connection(&mut cx.tx, only.id).await?
        {
            promoted = Some(json!({ "connection_id": only.id, "account_name": only.account_name }));
        }
    }
    cx.emit(
        "bank.disconnected",
        c.id,
        json!({ "connection_id": c.id, "provider": c.provider, "account_name": c.account_name,
                "was_default": c.is_default, "default_now": promoted,
                "preferred_cleared_for": cleared }),
    )
    .await?;
    let remaining = store::live_paying_connections(&mut cx.tx).await?;
    let note = if p.read_only() {
        "This read-only connection stops reporting. Nothing about payments changes.".to_owned()
    } else if c.is_default && promoted.is_none() && !remaining.is_empty() {
        "No new payments are sent through it; payments already sent are still tracked until they finish. Its payees and cards stop applying; the other banks' don't. There is no default paying bank now: choose one with bank.set_default. Until then automatic payments wait unless the vendor has a preferred bank.".to_owned()
    } else {
        "No new payments are sent through it; payments already sent are still tracked until they finish. Its payees and cards stop applying; the other banks' don't.".to_owned()
    };
    Ok(json!({
        "disconnected": c.id,
        "provider": c.provider,
        "default_now": promoted,
        "preferred_cleared_for": cleared,
        "note": note,
    }))
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
pub struct Accounts {}

pub async fn accounts(cx: &mut Cx<'_>, _input: Accounts) -> Result<Value, CommandError> {
    const WHAT: Capability = Capability::ReadAccounts;
    let c = live_reader(cx, WHAT).await?;
    let p = provider::require(&c, WHAT)?;
    let accounts = match p {
        Provider::Rho => json!(rho_client(cx, &c, WHAT)?.accounts().await?),
        Provider::Airwallex => super::airwallex::accounts(cx, &c).await?,
        Provider::Mercury | Provider::Ramp | Provider::Nacha => return Err(p.unsupported(WHAT)),
    };
    Ok(json!({ "provider": p.as_str(), "accounts": accounts }))
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
pub struct Transactions {
    account_id: Option<String>,
    posted_after: Option<String>,
    posted_before: Option<String>,
    initiated_after: Option<String>,
    initiated_before: Option<String>,
    search: Option<String>,
    limit: Option<usize>,
}

pub async fn transactions(cx: &mut Cx<'_>, input: Transactions) -> Result<Value, CommandError> {
    const WHAT: Capability = Capability::ReadTransactions;
    let c = live_reader(cx, WHAT).await?;
    let p = provider::require(&c, WHAT)?;
    let txns = match p {
        Provider::Rho => json!(
            rho_client(cx, &c, WHAT)?
                .transactions(&RhoTransactionQuery {
                    account_id: text(input.account_id),
                    posted_after: text(input.posted_after),
                    posted_before: text(input.posted_before),
                    initiated_after: text(input.initiated_after),
                    initiated_before: text(input.initiated_before),
                    search: text(input.search),
                    limit: input.limit.unwrap_or(100),
                })
                .await?
        ),
        Provider::Airwallex => {
            super::airwallex::transactions(
                cx,
                &c,
                super::airwallex::TransactionsInput {
                    filtered_otherwise: text(input.initiated_after).is_some()
                        || text(input.initiated_before).is_some()
                        || text(input.search).is_some(),
                    account_id: text(input.account_id),
                    posted_after: text(input.posted_after),
                    posted_before: text(input.posted_before),
                    limit: input.limit.unwrap_or(100),
                },
            )
            .await?
        }
        Provider::Mercury | Provider::Ramp | Provider::Nacha => return Err(p.unsupported(WHAT)),
    };
    Ok(json!({ "provider": p.as_str(), "transactions": txns }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Recipients {
    search: Option<String>,
    recipient_id: Option<Uuid>,
    /// Which paying bank to list; default: the default bank when it can.
    connection_id: Option<Uuid>,
}

pub async fn recipients(cx: &mut Cx<'_>, input: Recipients) -> Result<Value, CommandError> {
    const WHAT: Capability = Capability::ListPayees;
    let c = pick(cx, input.connection_id, WHAT).await?;
    match provider::require(&c, WHAT)? {
        Provider::Mercury => mercury_recipients(cx, &c, input).await,
        Provider::Ramp => ramp_recipients(cx, &c, input).await,
        Provider::Airwallex => {
            if input.recipient_id.is_some() {
                return Err(CommandError::Invalid(
                    "recipient_id is for Ramp; Airwallex lists its beneficiaries".into(),
                ));
            }
            super::airwallex::recipients(cx, &c, text(input.search)).await
        }
        p @ (Provider::Rho | Provider::Nacha) => Err(p.unsupported(WHAT)),
    }
}

async fn ramp_recipients(
    cx: &mut Cx<'_>,
    c: &BankConnection,
    input: Recipients,
) -> Result<Value, CommandError> {
    let client = super::ramp::client(cx, c).await?;
    if let Some(id) = input.recipient_id {
        let destinations = super::ramp::destinations(cx, c, id).await?;
        return Ok(json!({"provider":"ramp","connection_id":c.id,"destinations":destinations}));
    }
    let search = text(input.search);
    if search.as_ref().is_some_and(|s| s.len() > 120) {
        return Err(CommandError::Invalid(
            "Search is limited to 120 characters".into(),
        ));
    }
    let all = match &search {
        Some(name) => client.search_vendors(name).await?,
        None => client.vendors().await?,
    };
    let needle = search.map(|s| s.to_lowercase());
    let vendors: Vec<_> = all
        .into_iter()
        .filter(|v| {
            v.is_active
                && needle
                    .as_ref()
                    .is_none_or(|n| v.name.to_lowercase().contains(n))
        })
        .collect();
    Ok(json!({"provider":"ramp","connection_id":c.id,"vendors":vendors}))
}

async fn mercury_recipients(
    cx: &mut Cx<'_>,
    c: &BankConnection,
    input: Recipients,
) -> Result<Value, CommandError> {
    let all = mercury(cx, c, Capability::ListPayees)?.recipients().await?;
    let needle = text(input.search).map(|s| s.to_lowercase());
    let found: Vec<_> = all
        .into_iter()
        .filter(|r| {
            needle
                .as_deref()
                .is_none_or(|n| r.name.to_lowercase().contains(n))
        })
        .collect();
    Ok(json!({ "connection_id": c.id, "recipients": found }))
}

// ── Payees ──────────────────────────────────────────────────────────────────

/// Sign-in people in this company whose current roles carry the permission
/// `vendor.accept_payee` requires.
pub(crate) async fn payee_accepters(cx: &mut Cx<'_>) -> Result<Vec<String>, CommandError> {
    let perm = payvy_domain::commands::find("vendor.accept_payee")
        .expect("vendor.accept_payee is registered")
        .permission;
    let roles: Vec<&'static str> = perm
        .granting_roles()
        .into_iter()
        .map(payvy_domain::permissions::Role::as_str)
        .collect();
    Ok(store::people_with_roles(&mut cx.tx, cx.org, &roles).await?)
}

/// Evaluates whether the caller in `cx` may accept `p`, given the company's
/// current `accepters`.
pub(crate) fn check_payee_accept(
    cx: &Cx<'_>,
    p: &store::Payee,
    accepters: &[String],
) -> payvy_domain::duties::PayeeAccept {
    let origin = p.origin();
    let other_accepters_exist = accepters.iter().any(|a| a != origin);
    payvy_domain::duties::payee_accept(
        origin,
        &cx.actor.name,
        cx.actor.kind == payvy_store::ActorKind::Person,
        cx.can("vendor.accept_payee"),
        other_accepters_exist,
    )
}

/// Serializes a payee for read/write responses, adding `origin`, and for open
/// proposals adding `can_accept`, `sole_approver` and (when false) `accept_refusal`.
pub(crate) fn payee_view(cx: &Cx<'_>, p: &store::Payee, accepters: &[String]) -> Value {
    let mut value = json!(p);
    value["origin"] = json!(p.origin());
    if payvy_domain::portal_payee::from_vendor_portal(p.origin()) {
        value["from_vendor_portal"] = json!(true);
        value["confirm_by_phone"] = json!(super::portal_payee::CONFIRM_BY_PHONE);
    }
    if p.status == "proposed" {
        let check = check_payee_accept(cx, p, accepters);
        value["can_accept"] = json!(check.can_accept);
        value["sole_approver"] = json!(check.sole_approver);
        if let Some(refusal) = check.refusal {
            value["accept_refusal"] = json!(refusal.read_message());
        }
    }
    value
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProposePayee {
    connection_id: Option<Uuid>,
    instrument_id: Option<Uuid>,
    instrument_fingerprint: Option<String>,
    vendor_id: Uuid,
    recipient_id: String,
    method: String,
    reason: Option<String>,
}

pub async fn propose_payee(cx: &mut Cx<'_>, input: ProposePayee) -> Result<Value, CommandError> {
    store::lock_bank(&mut cx.tx, cx.org).await?;
    let method = Method::parse(&input.method).ok_or_else(|| {
        CommandError::Invalid(
            "method is ach, check, domestic_wire, real_time_payment or fednow".into(),
        )
    })?;
    let vendor = store::get_vendor(&mut cx.tx, input.vendor_id)
        .await?
        .ok_or(CommandError::NotFound("vendor"))?;
    const WHAT: Capability = Capability::ListPayees;
    // The bank the payee is for: named, else the default when it can (#242).
    let c = pick(cx, input.connection_id, WHAT).await?;
    match provider::require(&c, WHAT)? {
        Provider::Mercury if method == Method::FedNow => Err(CommandError::Invalid(
            "Mercury doesn't send FedNow; choose ach, check, domestic_wire or real_time_payment"
                .into(),
        )),
        Provider::Mercury => propose_mercury_payee(cx, &c, &vendor, method, input).await,
        Provider::Ramp => propose_ramp_payee(cx, &c, &vendor, input).await,
        Provider::Airwallex => {
            if input.instrument_id.is_some()
                || input.instrument_fingerprint.is_some()
                || input.connection_id.is_some_and(|id| id != c.id)
            {
                return Err(CommandError::Invalid(
                    "These mapping details do not match the current bank".into(),
                ));
            }
            super::airwallex::propose(
                cx,
                &c,
                &vendor,
                method,
                &input.recipient_id,
                text(input.reason),
            )
            .await
        }
        p @ (Provider::Rho | Provider::Nacha) => Err(p.unsupported(WHAT)),
    }
}

async fn propose_ramp_payee(
    cx: &mut Cx<'_>,
    c: &BankConnection,
    vendor: &store::Vendor,
    input: ProposePayee,
) -> Result<Value, CommandError> {
    if input.method != "ach" || input.connection_id != Some(c.id) {
        return Err(CommandError::Invalid(
            "Choose an ACH account on the current Ramp connection".into(),
        ));
    }
    let instrument = input
        .instrument_id
        .ok_or_else(|| CommandError::Invalid("Ramp needs an explicit instrument_id".into()))?;
    let recipient = Uuid::parse_str(&input.recipient_id)
        .map_err(|_| CommandError::Invalid("Ramp recipient_id must be a UUID".into()))?;
    let details = super::ramp::destination(cx, c, recipient, instrument).await?;
    if details["fingerprint"].as_str() != input.instrument_fingerprint.as_deref() {
        return Err(CommandError::Conflict(
            "Ramp destination changed; choose the account again".into(),
        ));
    }
    let fingerprint = details["fingerprint"].as_str().unwrap();
    let p = store::insert_payee_proposal(
        &mut cx.tx,
        cx.org,
        &NewPayee {
            vendor_id: vendor.id,
            connection_id: c.id,
            recipient_id: &recipient.to_string(),
            recipient_name: details["recipient_name"].as_str().unwrap(),
            method: "ach",
            destination: details["destination"].as_str().unwrap(),
            reason: text(input.reason).as_deref(),
            proposed_by: &cx.actor.name,
            originated_by: None,
            created_at: cx.now,
        },
    )
    .await?;
    let p = store::ramp::set_instrument(&mut cx.tx, p.id, instrument, fingerprint).await?;
    let accepters = payee_accepters(cx).await?;
    let view = payee_view(cx, &p, &accepters);
    cx.emit(
        "vendor.payee_proposed",
        vendor.id,
        json!({"vendor_id":vendor.id,"proposal_id":p.id,"provider":"ramp","origin":p.origin(),"details":details}),
    )
    .await?;
    Ok(
        json!({"proposal":view,"next":"A person verifies the destination and accepts it with vendor.accept_payee. Ramp payments remain disabled."}),
    )
}

async fn propose_mercury_payee(
    cx: &mut Cx<'_>,
    c: &BankConnection,
    vendor: &store::Vendor,
    method: Method,
    input: ProposePayee,
) -> Result<Value, CommandError> {
    if input.instrument_id.is_some()
        || input.instrument_fingerprint.is_some()
        || input.connection_id.is_some_and(|id| id != c.id)
    {
        return Err(CommandError::Invalid(
            "These mapping details do not match the current bank".into(),
        ));
    }
    let recipient = mercury(cx, c, Capability::ListPayees)?
        .recipient_by_id(input.recipient_id.trim())
        .await?
        .ok_or(CommandError::NotFound("recipient in the bank"))?;
    if !recipient.active {
        return Err(CommandError::Invalid(format!(
            "{} is deleted in the bank",
            recipient.name
        )));
    }
    let Some(destination) = recipient.destination(method) else {
        let can: Vec<&str> = recipient
            .methods
            .iter()
            .map(|m| m.method.as_str())
            .collect();
        return Err(CommandError::Invalid(format!(
            "{} has no {} details in the bank; it can be paid by {}",
            recipient.name,
            method.as_str(),
            if can.is_empty() {
                "nothing yet".into()
            } else {
                can.join(", ")
            }
        )));
    };
    let p = store::insert_payee_proposal(
        &mut cx.tx,
        cx.org,
        &NewPayee {
            vendor_id: vendor.id,
            connection_id: c.id,
            recipient_id: &recipient.id,
            recipient_name: &recipient.name,
            method: method.as_str(),
            destination,
            reason: text(input.reason).as_deref(),
            proposed_by: &cx.actor.name,
            originated_by: None,
            created_at: cx.now,
        },
    )
    .await?;
    let accepters = payee_accepters(cx).await?;
    let view = payee_view(cx, &p, &accepters);
    cx.emit(
        "vendor.payee_proposed",
        vendor.id,
        json!({ "vendor_id": vendor.id, "proposal_id": p.id, "recipient_name": p.recipient_name,
                "method": p.method, "destination": p.destination, "origin": p.origin() }),
    )
    .await?;
    Ok(json!({ "proposal": view, "next": "a person accepts it with vendor.accept_payee" }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateRecipient {
    vendor_id: Uuid,
    method: String,
    /// Defaults to the vendor's name.
    name: Option<String>,
    /// Defaults to the vendor's email; Mercury requires one.
    email: Option<String>,
    #[serde(default)]
    account_number: String,
    #[serde(default)]
    routing_number: String,
    /// ACH only: business_checking (default), business_savings,
    /// personal_checking or personal_savings.
    account_type: Option<String>,
    /// Mercury (required there).
    address: Option<payvy_pay::Address>,
    /// Airwallex: company (default) or personal.
    entity_type: Option<String>,
    /// Airwallex: values keyed by the path `bank.recipient_form` gives.
    fields: Option<std::collections::BTreeMap<String, String>>,
    /// Which paying bank to create it at; default: the default bank when
    /// it can.
    connection_id: Option<Uuid>,
}

/// ABA routing numbers carry a check digit: 3·(d1+d4+d7) + 7·(d2+d5+d8) +
/// (d3+d6+d9) is a multiple of 10.
fn routing_ok(r: &str) -> bool {
    let d: Vec<u32> = r.chars().filter_map(|c| c.to_digit(10)).collect();
    r.len() == 9
        && d.len() == 9
        && (3 * (d[0] + d[3] + d[6]) + 7 * (d[1] + d[4] + d[7]) + (d[2] + d[5] + d[8]))
            .is_multiple_of(10)
}

fn last4(n: &str) -> String {
    format!("…{}", &n[n.len().saturating_sub(4)..])
}

/// A person types a vendor's bank details; Payvy creates the recipient in
/// Mercury and proposes it as the vendor's payee, which a person still
/// accepts. The numbers go straight to Mercury: they are never stored,
/// logged, or put in a result or event. Mercury has no idempotency key for
/// this, so an unclear answer is never retried. On Airwallex the details
/// are its form schema's fields (`airwallex_beneficiaries`).
pub async fn create_recipient(
    cx: &mut Cx<'_>,
    input: CreateRecipient,
) -> Result<Value, CommandError> {
    const WHAT: Capability = Capability::CreatePayees;
    let kind = if input.fields.is_some() || input.entity_type.is_some() {
        Some(Provider::Airwallex)
    } else if input.address.is_some() || !input.account_number.is_empty() {
        Some(Provider::Mercury)
    } else {
        None
    };
    let c = pick_kind(cx, input.connection_id, WHAT, kind).await?;
    match provider::require(&c, WHAT)? {
        Provider::Mercury => {}
        Provider::Airwallex => {
            if input.name.is_some()
                || input.email.is_some()
                || !input.account_number.is_empty()
                || !input.routing_number.is_empty()
                || input.account_type.is_some()
                || input.address.is_some()
            {
                return Err(CommandError::Invalid(
                    "Airwallex takes the bank details as fields, keyed by the paths bank.recipient_form lists".into(),
                ));
            }
            return super::airwallex_beneficiaries::create_recipient(
                cx,
                &c,
                super::airwallex_beneficiaries::Create {
                    vendor_id: input.vendor_id,
                    method: input.method,
                    entity_type: input.entity_type,
                    fields: input.fields.unwrap_or_default(),
                },
            )
            .await;
        }
        p @ (Provider::Rho | Provider::Ramp | Provider::Nacha) => {
            return Err(p.unsupported(WHAT));
        }
    }
    if input.entity_type.is_some() || input.fields.is_some() {
        return Err(CommandError::Invalid(
            "entity_type and fields are for Airwallex; Mercury takes name, email, account_number, routing_number, account_type and address".into(),
        ));
    }
    let Some(address) = input.address else {
        return Err(CommandError::Invalid(
            "Mercury needs the vendor's address".into(),
        ));
    };
    let method = Method::parse(&input.method).ok_or_else(|| {
        CommandError::Invalid("method is ach, check, domestic_wire or real_time_payment".into())
    })?;
    if method == Method::FedNow {
        return Err(CommandError::Invalid(
            "Mercury doesn't send FedNow; choose ach, check, domestic_wire or real_time_payment"
                .into(),
        ));
    }
    let vendor = store::get_vendor(&mut cx.tx, input.vendor_id)
        .await?
        .ok_or(CommandError::NotFound("vendor"))?;
    let name = text(input.name).unwrap_or_else(|| vendor.name.clone());
    let email = text(input.email)
        .or_else(|| vendor.email.clone())
        .ok_or_else(|| CommandError::Invalid("Mercury needs the vendor's email".into()))?;
    if !email
        .split_once('@')
        .is_some_and(|(l, d)| !l.is_empty() && d.contains('.'))
    {
        return Err(CommandError::Invalid(
            "enter the vendor's email address".into(),
        ));
    }
    let account = input.account_number.trim().to_owned();
    let routing = input.routing_number.trim().to_owned();
    if method != Method::Check {
        if !(4..=17).contains(&account.len()) || !account.chars().all(|c| c.is_ascii_digit()) {
            return Err(CommandError::Invalid(
                "the account number is 4 to 17 digits".into(),
            ));
        }
        if !routing_ok(&routing) {
            return Err(CommandError::Invalid(
                "that isn't a valid 9-digit routing number; check it with the vendor".into(),
            ));
        }
    } else if !account.is_empty() || !routing.is_empty() {
        return Err(CommandError::Invalid(
            "a check needs only the mailing address".into(),
        ));
    }
    let account_type = match input.account_type.as_deref().unwrap_or("business_checking") {
        "business_checking" => "businessChecking",
        "business_savings" => "businessSavings",
        "personal_checking" => "personalChecking",
        "personal_savings" => "personalSavings",
        _ => {
            return Err(CommandError::Invalid(
                "account_type is business_checking, business_savings, personal_checking or personal_savings".into(),
            ));
        }
    };
    let a = &address;
    if [&a.address1, &a.city, &a.region, &a.postal_code, &a.country]
        .iter()
        .any(|f| f.trim().is_empty())
    {
        return Err(CommandError::Invalid(
            "the address needs a street, city, state, ZIP and country".into(),
        ));
    }
    let client = mercury(cx, &c, WHAT)?;
    let destination = if method == Method::Check {
        format!("check to {}, {}", a.city.trim(), a.region.trim())
    } else {
        last4(&account)
    };
    let summary = json!({ "vendor_name": vendor.name, "recipient_name": name, "email": email,
        "method": method, "destination": destination, "bank": c.account_name,
        "next": "Mercury creates the recipient; a person accepts it as this vendor's payee before it's paid" });
    if cx.preview {
        return Ok(summary);
    }
    let made = client
        .create_recipient(&payvy_pay::NewRecipient {
            name: &name,
            email: &email,
            method,
            account_number: &account,
            routing_number: &routing,
            account_type,
            address: a,
        })
        .await
        .map_err(|e| match e {
            BankError::Refused(m) | BankError::Unauthorized(m) => {
                CommandError::Bank(format!("Mercury refused the recipient: {m}"))
            }
            BankError::Unclear(m) => CommandError::Bank(format!(
                "{m}. Mercury may have created it: if it's there, propose it with vendor.propose_payee instead of entering the details again"
            )),
        })?;
    // Check what Mercury made against what was typed, by its last four.
    let destination = made.destination(method).map(str::to_owned).ok_or_else(|| {
        CommandError::Bank(format!(
            "Mercury created recipient {} without {} details; look at it in Mercury",
            made.id,
            method.as_str()
        ))
    })?;
    let p = store::insert_payee_proposal(
        &mut cx.tx,
        cx.org,
        &NewPayee {
            vendor_id: vendor.id,
            connection_id: c.id,
            recipient_id: &made.id,
            recipient_name: &made.name,
            method: method.as_str(),
            destination: &destination,
            reason: Some(&format!("Details entered in Payvy by {}", cx.actor.name)),
            proposed_by: &cx.actor.name,
            originated_by: None,
            created_at: cx.now,
        },
    )
    .await?;
    let accepters = payee_accepters(cx).await?;
    let view = payee_view(cx, &p, &accepters);
    cx.emit(
        "vendor.recipient_created",
        vendor.id,
        json!({ "vendor_id": vendor.id, "recipient_id": made.id, "recipient_name": made.name,
                "method": method, "destination": destination }),
    )
    .await?;
    cx.emit(
        "vendor.payee_proposed",
        vendor.id,
        json!({ "vendor_id": vendor.id, "proposal_id": p.id, "recipient_name": p.recipient_name,
                "method": p.method, "destination": p.destination, "origin": p.origin() }),
    )
    .await?;
    Ok(json!({ "proposal": view, "recipient_id": made.id,
               "next": "a person accepts it with vendor.accept_payee, after checking the details with the vendor by phone" }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DecidePayee {
    proposal_id: Uuid,
    reason: Option<String>,
    /// Accepting only: email the vendor that its payment details changed.
    /// On unless set to false.
    notify_vendor: Option<bool>,
}

pub async fn decide_payee(
    cx: &mut Cx<'_>,
    input: DecidePayee,
    accept: bool,
) -> Result<Value, CommandError> {
    store::lock_bank(&mut cx.tx, cx.org).await?;
    let p = store::get_payee(&mut cx.tx, input.proposal_id)
        .await?
        .ok_or(CommandError::NotFound("payee proposal"))?;
    if p.status != "proposed" {
        return Err(CommandError::Conflict(format!(
            "this proposal is {}",
            p.status
        )));
    }
    let reason = text(input.reason);
    let sole_approver = if accept {
        let notify_vendor = input.notify_vendor.unwrap_or(true);
        accept_proposal(cx, &p, Acceptor::Person { notify_vendor }, reason, None).await?
    } else {
        store::decide_payee(&mut cx.tx, p.id, p.vendor_id, false, &cx.actor.name, cx.now).await?;
        cx.emit(
            "vendor.payee_declined",
            p.vendor_id,
            json!({ "vendor_id": p.vendor_id, "proposal_id": p.id, "recipient_name": p.recipient_name,
                    "connection_id": p.connection_id,
                    "method": p.method, "destination": p.destination, "origin": p.origin(),
                    "replaced": null, "reason": reason }),
        )
        .await?;
        false
    };
    let accepters = payee_accepters(cx).await?;
    let payees: Vec<Value> = store::vendor_payees(&mut cx.tx, p.vendor_id)
        .await?
        .into_iter()
        .map(|row| payee_view(cx, &row, &accepters))
        .collect();
    if accept {
        Ok(json!({ "payees": payees, "sole_approver": sole_approver }))
    } else {
        Ok(json!({ "payees": payees }))
    }
}

/// Who accepts a payee proposal.
pub(crate) enum Acceptor<'a> {
    /// A person at the company, under the two-person payee rule
    /// ([`check_payee_accept`]). They may untick the change email.
    Person { notify_vendor: bool },
    /// The vendor contact the details came from (`vendor_contact:<id>`), in
    /// the same transaction as the proposal, because the company has not
    /// turned on `require_payee_approval` (#234; the caller checked it with
    /// `portal_payee::accepts_as`). Nobody at the company accepts, so the
    /// two-person rule is deliberately not applied: the company's setting
    /// is the authority. The change email always goes out and the company
    /// is told.
    VendorContact(&'a str),
}

/// Accepts open proposal `p`: every check an acceptance makes, the write
/// and its event, then what follows (held portal details close, the change
/// email, and for a vendor contact the company's notice). `held` is the
/// portal submission the payee was created from, if any. Takes the bank
/// lock. Returns whether a sole approver accepted.
pub(crate) async fn accept_proposal(
    cx: &mut Cx<'_>,
    p: &store::Payee,
    by: Acceptor<'_>,
    reason: Option<String>,
    held: Option<Uuid>,
) -> Result<bool, CommandError> {
    store::lock_bank(&mut cx.tx, cx.org).await?;
    let (actor, notify, sole_approver, auto) = match by {
        Acceptor::Person { notify_vendor } => {
            let accepters = payee_accepters(cx).await?;
            let check = check_payee_accept(cx, p, &accepters);
            if let Some(refusal) = check.refusal {
                return Err(CommandError::Forbidden(refusal.refusal_message().into()));
            }
            (
                cx.actor.name.clone(),
                notify_vendor,
                check.sole_approver,
                false,
            )
        }
        // No check_payee_accept here, on purpose (see `Acceptor`). Only the
        // contact the details came from accepts its own proposal.
        Acceptor::VendorContact(contact) => {
            if !payvy_domain::portal_payee::from_vendor_portal(contact) || p.origin() != contact {
                return Err(anyhow::anyhow!(
                    "a payee is accepted without a person only as the vendor contact it came from"
                )
                .into());
            }
            (contact.to_owned(), true, false, true)
        }
    };
    // The proposal's own connection must still be live; accepting it
    // touches only that bank's payee, never another bank's (#242).
    let Some(c) = store::live_paying_connection_by_id(&mut cx.tx, p.connection_id).await? else {
        return Err(CommandError::Conflict(
            "this was proposed for a bank connection that has since been disconnected or replaced; propose it again".into(),
        ));
    };
    // Banks whose payee is a destination Payvy fingerprinted read it
    // again: a change since the proposal needs a new one.
    match Provider::of(&c)? {
        Provider::Ramp => {
            let instrument = p.instrument_id.ok_or_else(|| {
                CommandError::Conflict("Propose a specific Ramp account again".into())
            })?;
            let vendor = Uuid::parse_str(&p.recipient_id)
                .map_err(|_| CommandError::Conflict("Invalid Ramp vendor mapping".into()))?;
            let details = super::ramp::destination(cx, &c, vendor, instrument).await?;
            if details["fingerprint"].as_str() != p.instrument_fingerprint.as_deref() {
                return Err(CommandError::Conflict("The Ramp vendor or account details changed after this proposal; propose them again".into()));
            }
        }
        Provider::Airwallex => super::airwallex::check_accept(cx, &c, p).await?,
        Provider::Mercury | Provider::Nacha | Provider::Rho => {}
    }
    let previous = store::active_payee_on(&mut cx.tx, p.vendor_id, c.id).await?;
    store::decide_payee(&mut cx.tx, p.id, p.vendor_id, true, &actor, cx.now).await?;
    let event = json!({ "vendor_id": p.vendor_id, "proposal_id": p.id, "recipient_name": p.recipient_name,
            "connection_id": c.id, "bank": c.account_name,
            "method": p.method, "destination": p.destination, "origin": p.origin(),
            "replaced": previous.as_ref().map(|x| json!({ "recipient_name": x.recipient_name, "method": x.method, "destination": x.destination })),
            "reason": reason, "sole_approver": sole_approver, "notify_vendor": notify,
            "auto_accepted": auto });
    if auto {
        cx.emit_as(&actor, "vendor.payee_accepted", p.vendor_id, event)
            .await?;
    } else {
        cx.emit("vendor.payee_accepted", p.vendor_id, event).await?;
    }
    super::portal_payee::accepted(cx, p, notify, &actor, held).await?;
    if auto {
        super::portal_payee::tell_company(cx, p, previous.as_ref(), &actor).await?;
    }
    Ok(sole_approver)
}
