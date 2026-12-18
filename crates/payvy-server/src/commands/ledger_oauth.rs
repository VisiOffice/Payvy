//! Shared OAuth 2.0 staged authorization, entity selection, atomic refresh-token
//! rotation, and health monitoring for accounting ledgers (#275).
//!
//! Credentials are sealed under `PAYVY_SECRETS_KEY` bound to `(org_id, purpose)`
//! and never appear in command results, events, or logs. Mutable OAuth runtime
//! tokens live in `ledger_oauth_tokens` and refresh in a standalone short
//! transaction under a per-connection Postgres advisory lock with a hard HTTP
//! timeout, so concurrent workers never race on rotating refresh tokens, a
//! rolled-back posting transaction cannot discard a rotated token, and outer
//! row locks on `ledger_connections` never self-deadlock a refresh.

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Arc;

use base64::Engine as _;
use chrono::{DateTime, Duration, Utc};
use payvy_ledger::Provider;
use payvy_ledger::oauth::{DiscoveredEntity, LedgerOAuthProvider, OAuthError, OAuthTokens};
use payvy_store::{self as store, ledger_oauth as db};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::{CommandError, Cx};
use crate::secrets::Sealer;

const AUTH_TTL: Duration = Duration::minutes(10);
const RENEW_EARLY: Duration = Duration::minutes(10);
const JIT_RENEW_EARLY: Duration = Duration::minutes(2);
const CHECK_EVERY: Duration = Duration::minutes(15);
const MIN_INTERVAL: Duration = Duration::minutes(1);
const MAX_FAILURES: i32 = 5;
/// Hard bound on every outbound OAuth HTTP call so a hung provider can never
/// hold the per-connection refresh advisory lock or stall a command forever.
const OAUTH_HTTP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
const REVOKE_HTTP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

/// Configured OAuth 2.0 ledger providers on this server (e.g. QBO, Xero).
#[derive(Clone, Default)]
pub struct Registry {
    providers: BTreeMap<Provider, Arc<dyn LedgerOAuthProvider>>,
}

impl Registry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert(&mut self, provider: Arc<dyn LedgerOAuthProvider>) {
        self.providers.insert(provider.provider(), provider);
    }

    pub fn get(&self, provider: Provider) -> Option<&Arc<dyn LedgerOAuthProvider>> {
        self.providers.get(&provider)
    }

    pub fn is_configured(&self, provider: Provider) -> bool {
        self.providers.contains_key(&provider)
    }

    pub fn is_empty(&self) -> bool {
        self.providers.is_empty()
    }
}

/// Queued during `ledger.disconnect` and executed ONLY after `tx.commit()`
/// succeeds, with no DB lock held. Deliberately omits `Debug`.
pub(crate) struct PendingRevoke {
    provider: Provider,
    connection_id: Uuid,
    refresh_token: String,
}

async fn bounded<T>(
    limit: std::time::Duration,
    fut: impl Future<Output = Result<T, OAuthError>>,
) -> Result<T, OAuthError> {
    match tokio::time::timeout(limit, fut).await {
        Ok(result) => result,
        Err(_elapsed) => Err(OAuthError::Unavailable),
    }
}

fn hash(value: &[u8]) -> String {
    hex::encode(Sha256::digest(value))
}

fn stage_purpose(provider: Provider, id: Uuid) -> String {
    format!("ledger-oauth-stage:{}:{id}", provider.as_str())
}

fn pkce_purpose(provider: Provider, id: Uuid) -> String {
    format!("ledger-oauth-pkce:{}:{id}", provider.as_str())
}

pub(crate) fn connection_purpose(provider: Provider, id: Uuid) -> String {
    format!("ledger:{}:{id}", provider.as_str())
}

fn conflict(message: impl Into<String>) -> CommandError {
    CommandError::Conflict(message.into())
}

fn parse_oauth_provider(raw: &str) -> Result<Provider, CommandError> {
    let provider = Provider::parse(raw)
        .ok_or_else(|| CommandError::Invalid(format!("unknown ledger provider {raw}")))?;
    if provider.capabilities().auth_kind != payvy_ledger::AuthKind::OAuth2AuthorizationCode {
        return Err(CommandError::Invalid(format!(
            "{} connects with an API key, not OAuth",
            provider.display_name()
        )));
    }
    Ok(provider)
}

fn provider_client<'a>(
    cx: &'a Cx<'_>,
    provider: Provider,
) -> Result<&'a Arc<dyn LedgerOAuthProvider>, CommandError> {
    cx.ledger_oauth
        .get(provider)
        .ok_or(CommandError::NotConfigured(
            "this ledger's OAuth app is not configured on this server",
        ))
}

fn deadline(now: DateTime<Utc>, seconds: u64) -> Result<DateTime<Utc>, OAuthError> {
    i64::try_from(seconds)
        .ok()
        .and_then(Duration::try_seconds)
        .and_then(|d| now.checked_add_signed(d))
        .ok_or(OAuthError::InvalidResponse)
}

fn next_check(now: DateTime<Utc>, access_expires: DateTime<Utc>) -> DateTime<Utc> {
    (access_expires - RENEW_EARLY)
        .min(now + CHECK_EVERY)
        .max(now + MIN_INTERVAL)
}

// Serialize ONLY as plaintext input to the sealer; never return in JSON or logs.
#[derive(Serialize, Deserialize)]
pub(crate) struct Credentials {
    pub(crate) access: String,
    pub(crate) access_expires: DateTime<Utc>,
    pub(crate) refresh: Option<String>,
    pub(crate) refresh_expires: Option<DateTime<Utc>>,
}

impl Credentials {
    fn from_tokens(tokens: OAuthTokens, now: DateTime<Utc>) -> Result<Self, OAuthError> {
        if tokens.access_token.trim().is_empty() || tokens.expires_in == 0 {
            return Err(OAuthError::InvalidResponse);
        }
        Ok(Self {
            access: tokens.access_token,
            access_expires: deadline(now, tokens.expires_in)?,
            refresh: tokens.refresh_token.filter(|t| !t.trim().is_empty()),
            refresh_expires: tokens
                .refresh_token_expires_in
                .map(|s| deadline(now, s))
                .transpose()?,
        })
    }

    fn seal(&self, sealer: &Sealer, org: Uuid, purpose: &str) -> Result<Vec<u8>, CommandError> {
        let json = serde_json::to_string(self).map_err(anyhow::Error::from)?;
        Ok(sealer.seal(org, purpose, &json)?)
    }

    fn open(
        sealer: &Sealer,
        org: Uuid,
        purpose: &str,
        sealed: &[u8],
    ) -> Result<Self, CommandError> {
        let raw = sealer.open(org, purpose, sealed)?;
        serde_json::from_str(&raw).map_err(|_| CommandError::Ledger {
            code: "needs_auth",
            detail: "Ledger credentials could not be read; reconnect the ledger.".into(),
        })
    }
}

fn check_stage(
    cx: &Cx<'_>,
    auth: &db::LedgerAuthorization,
    expected_provider: Provider,
    expected_status: &str,
) -> Result<Arc<dyn LedgerOAuthProvider>, CommandError> {
    let client = provider_client(cx, expected_provider)?;
    if auth.provider != expected_provider.as_str()
        || auth.actor != cx.actor.name
        || auth.expires_at <= cx.now
        || auth.status != expected_status
    {
        return Err(conflict(
            "Ledger authorization is expired, already used, or belongs to another person; start again",
        ));
    }
    if auth.environment != client.environment()
        || auth.client_id != client.client_id()
        || auth.redirect_uri != client.redirect_uri()
    {
        return Err(conflict(
            "Ledger OAuth app configuration changed; start authorization again",
        ));
    }
    Ok(Arc::clone(client))
}

fn random_hex(len: usize) -> Result<String, CommandError> {
    let mut bytes = vec![0u8; len];
    getrandom::fill(&mut bytes).map_err(|_| anyhow::anyhow!("could not generate OAuth secret"))?;
    Ok(hex::encode(bytes))
}

fn random_pkce_verifier() -> Result<String, CommandError> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|_| anyhow::anyhow!("could not generate PKCE verifier"))?;
    Ok(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes))
}

// ── Commands: authorize, complete_authorization, authorization, activate ────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Authorize {
    provider: String,
}

pub async fn authorize(cx: &mut Cx<'_>, input: Authorize) -> Result<Value, CommandError> {
    let provider = parse_oauth_provider(&input.provider)?;
    let client = Arc::clone(provider_client(cx, provider)?);
    // Ensure the server can seal credentials before sending anyone to OAuth.
    let sealer = &cx.bank()?.sealer;
    let id = Uuid::new_v4();
    let state = random_hex(32)?;
    let (pkce_sealed, pkce_challenge) = if client.uses_pkce() {
        let verifier = random_pkce_verifier()?;
        let challenge = payvy_ledger::oauth::pkce_challenge(&verifier);
        let sealed = sealer.seal(cx.org, &pkce_purpose(provider, id), &verifier)?;
        (Some(sealed), Some(challenge))
    } else {
        (None, None)
    };
    let authorize_url = client
        .authorize_url(&state, pkce_challenge.as_deref())
        .map_err(|e| CommandError::Invalid(e.to_string()))?;
    let expires_at = cx.now + AUTH_TTL;
    db::insert_authorization(
        &mut cx.tx,
        cx.org,
        &db::NewLedgerAuthorization {
            id,
            actor: &cx.actor.name,
            provider: provider.as_str(),
            environment: client.environment(),
            client_id: client.client_id(),
            redirect_uri: client.redirect_uri(),
            state_hash: &hash(state.as_bytes()),
            pkce_verifier_sealed: pkce_sealed.as_deref(),
            expires_at,
            created_at: cx.now,
        },
    )
    .await?;
    cx.emit(
        "ledger.authorization_started",
        id,
        json!({
            "provider": provider.as_str(),
            "authorization_id": id,
            "environment": client.environment(),
        }),
    )
    .await?;
    Ok(json!({
        "authorization_id": id,
        "provider": provider.as_str(),
        "environment": client.environment(),
        "authorize_url": if cx.preview { None } else { Some(authorize_url) },
        "expires_at": expires_at,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CompleteAuthorization {
    provider: String,
    state: String,
    code: String,
    realm_id: Option<String>,
}

pub async fn complete_authorization(
    cx: &mut Cx<'_>,
    input: CompleteAuthorization,
) -> Result<Value, CommandError> {
    let provider = parse_oauth_provider(&input.provider)?;
    if input.code.trim().is_empty() || input.state.trim().is_empty() {
        return Err(CommandError::Invalid(
            "OAuth state and authorization code are required".into(),
        ));
    }
    let state_hash = hash(input.state.as_bytes());

    if cx.preview {
        let auth = db::authorization_by_state(&mut cx.tx, &state_hash)
            .await?
            .ok_or(CommandError::NotFound("ledger authorization"))?;
        check_stage(cx, &auth, provider, "pending")?;
        return Ok(json!({
            "authorization_id": auth.id,
            "provider": provider.as_str(),
            "status": "pending",
            "note": "Preview does not exchange the authorization code",
        }));
    }

    // Consume the single-use OAuth state (`pending` → `exchanging`) in its own
    // committed transaction BEFORE outbound HTTP so a failed, timed-out, or
    // crashed exchange can never replay the state or code.
    let (auth, client, pkce_verifier) = {
        let mut consume_tx = cx.store.begin(cx.org).await?;
        let auth = db::authorization_by_state(&mut consume_tx, &state_hash)
            .await?
            .ok_or(CommandError::NotFound("ledger authorization"))?;
        let client = check_stage(cx, &auth, provider, "pending")?;
        let pkce_verifier = match &auth.pkce_verifier_sealed {
            Some(sealed) => Some(cx.bank()?.sealer.open(
                cx.org,
                &pkce_purpose(provider, auth.id),
                sealed,
            )?),
            None => None,
        };
        if !db::consume_pending_authorization(&mut consume_tx, auth.id).await? {
            return Err(conflict(
                "Ledger authorization was already used; start again",
            ));
        }
        consume_tx.commit().await.map_err(anyhow::Error::from)?;
        (auth, client, pkce_verifier)
    };

    let exchanged = bounded(
        OAUTH_HTTP_TIMEOUT,
        client.exchange_code(
            input.code.trim(),
            &auth.redirect_uri,
            pkce_verifier.as_deref(),
            input.realm_id.as_deref(),
        ),
    )
    .await;

    match exchanged {
        Ok((tokens, entities)) => {
            if entities.is_empty() {
                db::mark_authorization_failed(&mut cx.tx, auth.id).await?;
                cx.emit(
                    "ledger.authorization_failed",
                    auth.id,
                    json!({
                        "provider": provider.as_str(),
                        "authorization_id": auth.id,
                        "reason": "no_entities",
                    }),
                )
                .await?;
                return Ok(json!({
                    "authorization_id": auth.id,
                    "provider": provider.as_str(),
                    "status": "failed",
                    "error": format!("{} did not return any accessible company or tenant", provider.display_name()),
                    "next": "Start a new authorization",
                }));
            }
            let creds = match Credentials::from_tokens(tokens, (cx.clock)()) {
                Ok(c) => c,
                Err(err) => {
                    db::mark_authorization_failed(&mut cx.tx, auth.id).await?;
                    cx.emit(
                        "ledger.authorization_failed",
                        auth.id,
                        json!({
                            "provider": provider.as_str(),
                            "authorization_id": auth.id,
                            "reason": "invalid_tokens",
                        }),
                    )
                    .await?;
                    return Ok(json!({
                        "authorization_id": auth.id,
                        "provider": provider.as_str(),
                        "status": "failed",
                        "error": err.to_string(),
                        "next": "Start a new authorization",
                    }));
                }
            };
            let sealed = creds.seal(
                &cx.bank()?.sealer,
                cx.org,
                &stage_purpose(provider, auth.id),
            )?;
            let entities_json = serde_json::to_value(&entities).map_err(anyhow::Error::from)?;
            db::mark_authorization_ready(&mut cx.tx, auth.id, &sealed, &entities_json).await?;
            cx.emit(
                "ledger.authorization_completed",
                auth.id,
                json!({
                    "provider": provider.as_str(),
                    "authorization_id": auth.id,
                    "entity_count": entities.len(),
                }),
            )
            .await?;
            Ok(json!({
                "authorization_id": auth.id,
                "provider": provider.as_str(),
                "status": "ready",
                "entities": entities,
                "next": "Review with ledger.authorization, then preview and confirm ledger.activate",
            }))
        }
        Err(err) => {
            db::mark_authorization_failed(&mut cx.tx, auth.id).await?;
            cx.emit(
                "ledger.authorization_failed",
                auth.id,
                json!({
                    "provider": provider.as_str(),
                    "authorization_id": auth.id,
                    "reason": oauth_error_code(&err),
                }),
            )
            .await?;
            Ok(json!({
                "authorization_id": auth.id,
                "provider": provider.as_str(),
                "status": "failed",
                "error": err.to_string(),
                "next": "Start a new authorization",
            }))
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuthorizationInput {
    authorization_id: Uuid,
}

fn replacing_summary(connection: Option<&store::LedgerConnection>) -> Value {
    match connection {
        Some(c) => json!({
            "id": c.id,
            "provider": c.provider,
            "environment": c.environment,
            "entity": c.account_id,
            "entity_name": c.entity_name,
            "currency": c.currency,
            "status": c.status,
        }),
        None => Value::Null,
    }
}

pub async fn authorization(
    cx: &mut Cx<'_>,
    input: AuthorizationInput,
) -> Result<Value, CommandError> {
    let auth = db::get_authorization(&mut cx.tx, input.authorization_id)
        .await?
        .ok_or(CommandError::NotFound("ledger authorization"))?;
    let provider = parse_oauth_provider(&auth.provider)?;
    check_stage(cx, &auth, provider, "ready")?;
    let entities: Vec<DiscoveredEntity> =
        serde_json::from_value(auth.discovered_entities.clone()).map_err(anyhow::Error::from)?;
    let existing = store::live_ledger_connection(&mut cx.tx).await?;
    Ok(json!({
        "authorization_id": auth.id,
        "provider": auth.provider,
        "display_name": provider.display_name(),
        "environment": auth.environment,
        "entities": entities,
        "replacing": replacing_summary(existing.as_ref()),
        "expires_at": auth.expires_at,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Activate {
    authorization_id: Uuid,
    entity_id: String,
    post_when: Option<String>,
    // Required, explicit null when there is no live ledger connection to replace.
    #[serde(deserialize_with = "required_option")]
    replacing_connection_id: Option<Uuid>,
}

fn required_option<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<Uuid>, D::Error> {
    Option::deserialize(d)
}

pub async fn activate(cx: &mut Cx<'_>, input: Activate) -> Result<Value, CommandError> {
    let auth = db::get_authorization(&mut cx.tx, input.authorization_id)
        .await?
        .ok_or(CommandError::NotFound("ledger authorization"))?;
    let provider = parse_oauth_provider(&auth.provider)?;
    check_stage(cx, &auth, provider, "ready")?;
    let entities: Vec<DiscoveredEntity> =
        serde_json::from_value(auth.discovered_entities.clone()).map_err(anyhow::Error::from)?;
    let selected = entities
        .into_iter()
        .find(|e| e.entity_id == input.entity_id.trim())
        .ok_or_else(|| {
            conflict("Selected entity is not part of this authorization; choose again")
        })?;
    let existing = store::live_ledger_connection(&mut cx.tx).await?;
    if existing.as_ref().map(|c| c.id) != input.replacing_connection_id {
        return Err(conflict(
            "The current ledger connection changed; review the activation again",
        ));
    }
    // Same books requires provider, environment (sandbox vs production), AND
    // entity_id to match — a sandbox grant with a colliding ID must never
    // update a production connection in place or inherit its links.
    let same_books = existing.as_ref().is_some_and(|c| {
        c.provider == provider.as_str()
            && c.environment == auth.environment
            && c.account_id == selected.entity_id
    });
    let post_when = match input.post_when.as_deref() {
        Some("approval") => "approval".to_owned(),
        Some("payment") => "payment".to_owned(),
        Some(other) => {
            return Err(CommandError::Invalid(format!(
                "post_when is approval or payment, not {other}"
            )));
        }
        None => existing
            .as_ref()
            .filter(|_| same_books)
            .map(|c| c.post_when.clone())
            .unwrap_or_else(|| "approval".to_owned()),
    };
    let creds_sealed = auth
        .credentials_sealed
        .as_deref()
        .ok_or_else(|| conflict("Ledger authorization has no staged credentials"))?;
    let sealer = &cx.bank()?.sealer;
    let creds = Credentials::open(
        sealer,
        cx.org,
        &stage_purpose(provider, auth.id),
        creds_sealed,
    )?;
    let check_at = next_check(cx.now, creds.access_expires);

    let (connection_id, resumed_jobs, cancelled_jobs) = if same_books {
        let current = existing.as_ref().expect("same_books implies existing");
        let re_sealed = creds.seal(sealer, cx.org, &connection_purpose(provider, current.id))?;
        db::rotate_oauth_connection_in_place(
            &mut cx.tx,
            cx.org,
            current.id,
            &auth.client_id,
            &selected.entity_name,
            &selected.currency,
            &post_when,
            &re_sealed,
            creds.access_expires,
            creds.refresh_expires,
            cx.now,
            check_at,
        )
        .await?;
        let resumed = store::resume_paused_ledger_jobs(&mut cx.tx, cx.now).await?;
        (current.id, resumed, 0)
    } else {
        let cancelled = if let Some(old) = &existing {
            queue_revoke_after_commit(cx, old).await;
            db::delete_oauth_tokens(&mut cx.tx, old.id).await?;
            store::disable_ledger_connection(&mut cx.tx, old.id).await?;
            store::cancel_queued_ledger_jobs(&mut cx.tx, "Ledger connection replaced", cx.now)
                .await?
        } else {
            0
        };
        let id = Uuid::new_v4();
        let re_sealed = creds.seal(sealer, cx.org, &connection_purpose(provider, id))?;
        db::insert_oauth_connection(
            &mut cx.tx,
            cx.org,
            &db::NewOAuthLedgerConnection {
                id,
                provider: provider.as_str(),
                environment: &auth.environment,
                account_id: &selected.entity_id,
                entity_name: &selected.entity_name,
                currency: &selected.currency,
                oauth_client_id: &auth.client_id,
                credentials_sealed: &re_sealed,
                token_expires_at: creds.access_expires,
                refresh_expires_at: creds.refresh_expires,
                post_when: &post_when,
                checked_at: cx.now,
                next_check_at: check_at,
                created_at: cx.now,
                created_by: &cx.actor.name,
            },
        )
        .await?;
        (id, 0, cancelled)
    };
    db::mark_authorization_used(&mut cx.tx, auth.id).await?;
    cx.emit(
        "ledger.connected",
        connection_id,
        json!({
            "provider": provider.as_str(),
            "environment": auth.environment,
            "entity": selected.entity_id,
            "entity_name": selected.entity_name,
            "currency": selected.currency,
            "post_when": post_when,
            "rotated_in_place": same_books,
            "replaced_connection_id": if same_books { None } else { input.replacing_connection_id },
            "resumed_jobs": resumed_jobs,
            "cancelled_jobs": cancelled_jobs,
        }),
    )
    .await?;
    let connection = store::live_ledger_connection(&mut cx.tx).await?;
    let tokens = match &connection {
        Some(c) => db::get_oauth_tokens(&mut cx.tx, c.id).await?,
        None => None,
    };
    let mut out = super::ledger::connection_view(cx, connection.as_ref(), tokens.as_ref());
    out["rotated_in_place"] = json!(same_books);
    out["resumed_jobs"] = json!(resumed_jobs);
    out["cancelled_jobs"] = json!(cancelled_jobs);
    out["note"] = json!(if same_books {
        format!(
            "{} credentials refreshed for {}. Existing vendor and bill links stand.",
            provider.display_name(),
            selected.entity_name
        )
    } else if existing.is_some() {
        format!(
            "{} connected for {} ({}). Prior ledger retired; sync accounts and link vendors before posting.",
            provider.display_name(),
            selected.entity_name,
            selected.currency
        )
    } else {
        format!(
            "{} connected for {} ({}). Sync accounts and link vendors before posting.",
            provider.display_name(),
            selected.entity_name,
            selected.currency
        )
    });
    Ok(out)
}

// ── Atomic token refresh, maintenance, health & post-commit revoke ──────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConnectionId {
    connection_id: Uuid,
}

fn oauth_error_code(err: &OAuthError) -> &'static str {
    match err {
        OAuthError::InvalidGrant => "authorization_rejected",
        OAuthError::Unauthorized => "authorization_rejected",
        OAuthError::RateLimited { .. } => "rate_limited",
        OAuthError::Unavailable => "provider_unavailable",
        OAuthError::InvalidResponse => "invalid_response",
        OAuthError::InvalidConfig(_) => "configuration_changed",
    }
}

pub(crate) fn health_view(
    c: &store::LedgerConnection,
    tokens: Option<&db::OAuthTokenRow>,
    now: DateTime<Utc>,
) -> Value {
    let Some(t) = tokens else {
        return json!({
            "status": if c.status == "needs_auth" { "needs_auth" } else { "connected" },
            "reason": Value::Null,
            "access_expired": false,
            "access_expires_at": Value::Null,
            "refresh_expires_at": Value::Null,
            "last_checked_at": Value::Null,
            "next_check_at": Value::Null,
            "failures": 0,
        });
    };
    let expired = t.token_expires_at <= now + Duration::seconds(30);
    let status = if c.status == "needs_auth" || t.needs_reauth {
        "needs_auth"
    } else if t.health_failures >= MAX_FAILURES {
        "paused"
    } else if t.last_health_error.is_some() || expired {
        "retrying"
    } else {
        "connected"
    };
    json!({
        "status": status,
        "reason": t.last_health_error,
        "access_expired": expired,
        "access_expires_at": t.token_expires_at,
        "refresh_expires_at": t.refresh_expires_at,
        "last_checked_at": t.last_health_check_at,
        "next_check_at": t.next_health_check_at,
        "failures": t.health_failures,
    })
}

/// Result of an atomic OAuth token check/refresh on a live connection.
pub struct FreshAccess {
    pub access_token: String,
    pub renewed: bool,
    pub credentials_sealed: Vec<u8>,
}

/// Atomically obtain a fresh access token for an OAuth ledger connection,
/// refreshing and committing rotated credentials in a **standalone short
/// transaction** on `ledger_oauth_tokens` under a per-connection advisory lock
/// — NEVER touching `ledger_connections` during normal refresh, so an outer
/// command holding `FOR UPDATE` on `ledger_connections` cannot self-deadlock.
///
/// Concurrent callers serialize on the advisory lock: the second caller sees
/// the freshly committed credentials and makes zero HTTP calls.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn ensure_fresh_access_token(
    store: &store::Store,
    clock: &crate::Clock,
    sealer: &Sealer,
    client: &Arc<dyn LedgerOAuthProvider>,
    org: Uuid,
    connection_id: Uuid,
    actor_name: &str,
    early_window: Duration,
) -> Result<FreshAccess, CommandError> {
    let provider = client.provider();
    let mut tx = store.begin(org).await?;
    db::lock_oauth_refresh(&mut tx, org, connection_id).await?;
    let now = (clock)();
    // Non-locking MVCC read of `ledger_connections` + `ledger_oauth_tokens`.
    let conn = store::ledger_connection_by_id(&mut tx, connection_id)
        .await?
        .filter(|c| c.provider == provider.as_str() && c.auth_kind == "authorization_code")
        .ok_or(CommandError::NotFound("OAuth ledger connection"))?;
    if conn.status == "disabled" {
        return Err(CommandError::NotFound("live OAuth ledger connection"));
    }
    let token_row = db::get_oauth_tokens(&mut tx, conn.id)
        .await?
        .ok_or(CommandError::NotFound("OAuth ledger credentials"))?;
    if conn.status == "needs_auth" || token_row.needs_reauth {
        return Err(CommandError::Ledger {
            code: "needs_auth",
            detail: format!(
                "Reconnect {} in Settings → Ledger to restore access.",
                provider.display_name()
            ),
        });
    }
    if conn.oauth_client_id.as_deref() != Some(client.client_id())
        || conn.environment != client.environment()
    {
        record_auth_loss_tx(
            &mut tx,
            org,
            &conn,
            &token_row.credentials_sealed,
            actor_name,
            now,
            "configuration_changed",
            "Ledger OAuth app configuration changed; reconnect the ledger.",
        )
        .await?;
        tx.commit().await.map_err(anyhow::Error::from)?;
        return Err(CommandError::Ledger {
            code: "needs_auth",
            detail: "Ledger OAuth app configuration changed; reconnect in Settings → Ledger."
                .into(),
        });
    }
    let creds = match Credentials::open(
        sealer,
        org,
        &connection_purpose(provider, conn.id),
        &token_row.credentials_sealed,
    ) {
        Ok(c) => c,
        Err(_) => {
            record_auth_loss_tx(
                &mut tx,
                org,
                &conn,
                &token_row.credentials_sealed,
                actor_name,
                now,
                "credentials_unreadable",
                "Ledger credentials could not be read; reconnect the ledger.",
            )
            .await?;
            tx.commit().await.map_err(anyhow::Error::from)?;
            return Err(CommandError::Ledger {
                code: "needs_auth",
                detail: "Ledger credentials could not be read; reconnect in Settings → Ledger."
                    .into(),
            });
        }
    };
    if creds.access_expires > now + early_window {
        tx.rollback().await.map_err(anyhow::Error::from)?;
        return Ok(FreshAccess {
            access_token: creds.access,
            renewed: false,
            credentials_sealed: token_row.credentials_sealed,
        });
    }
    if creds.refresh_expires.is_some_and(|exp| exp <= now) {
        record_auth_loss_tx(
            &mut tx,
            org,
            &conn,
            &token_row.credentials_sealed,
            actor_name,
            now,
            "grant_expired",
            "Ledger authorization expired; reconnect in Settings → Ledger.",
        )
        .await?;
        tx.commit().await.map_err(anyhow::Error::from)?;
        return Err(CommandError::Ledger {
            code: "needs_auth",
            detail: "Ledger authorization expired; reconnect in Settings → Ledger.".into(),
        });
    }
    let Some(refresh_token) = creds.refresh.as_deref() else {
        record_auth_loss_tx(
            &mut tx,
            org,
            &conn,
            &token_row.credentials_sealed,
            actor_name,
            now,
            "no_refresh_grant",
            "Ledger did not provide a refresh token; reconnect in Settings → Ledger.",
        )
        .await?;
        tx.commit().await.map_err(anyhow::Error::from)?;
        return Err(CommandError::Ledger {
            code: "needs_auth",
            detail: "Ledger did not provide a refresh token; reconnect in Settings → Ledger."
                .into(),
        });
    };

    // Advisory lock serializes concurrent refreshes for this connection while
    // leaving `ledger_connections` unlocked. Bounded by a hard timeout so a
    // hung provider cannot hold the advisory lock indefinitely.
    let refreshed = bounded(OAUTH_HTTP_TIMEOUT, client.refresh(refresh_token)).await;
    let now = (clock)();
    match refreshed {
        Ok(tokens) => {
            let mut next = match Credentials::from_tokens(tokens, now) {
                Ok(c) => c,
                Err(_) => {
                    record_transient_health_tx(
                        &mut tx,
                        conn.id,
                        &token_row,
                        now,
                        "invalid_response",
                        None,
                    )
                    .await?;
                    tx.commit().await.map_err(anyhow::Error::from)?;
                    return Err(CommandError::Ledger {
                        code: "timeout",
                        detail: "Ledger returned an unreadable token response; retry shortly."
                            .into(),
                    });
                }
            };
            // Preserve the existing refresh token and deadline if the provider
            // omitted a rotated refresh token on this refresh (e.g. QBO).
            if next.refresh.is_none() {
                next.refresh = creds.refresh;
                next.refresh_expires = creds.refresh_expires;
            } else if next.refresh_expires.is_none() {
                next.refresh_expires = creds.refresh_expires;
            }
            let new_sealed = next.seal(sealer, org, &connection_purpose(provider, conn.id))?;
            let check_at = next_check(now, next.access_expires);
            let saved = db::update_oauth_credentials(
                &mut tx,
                conn.id,
                &token_row.credentials_sealed,
                &new_sealed,
                next.access_expires,
                next.refresh_expires,
                now,
                check_at,
            )
            .await?;
            if !saved {
                tx.rollback().await.map_err(anyhow::Error::from)?;
                return Err(conflict(
                    "Ledger connection changed during token refresh; retry",
                ));
            }
            store::append_event(
                &mut tx,
                org,
                "ledger.credentials_renewed",
                Some(conn.id),
                actor_name,
                &json!({
                    "connection_id": conn.id,
                    "provider": conn.provider,
                    "access_expires_at": next.access_expires,
                }),
                now,
            )
            .await?;
            tx.commit().await.map_err(anyhow::Error::from)?;
            Ok(FreshAccess {
                access_token: next.access,
                renewed: true,
                credentials_sealed: new_sealed,
            })
        }
        Err(err @ (OAuthError::InvalidGrant | OAuthError::Unauthorized)) => {
            let reason = oauth_error_code(&err);
            let detail = err.to_string();
            record_auth_loss_tx(
                &mut tx,
                org,
                &conn,
                &token_row.credentials_sealed,
                actor_name,
                now,
                reason,
                &detail,
            )
            .await?;
            tx.commit().await.map_err(anyhow::Error::from)?;
            Err(CommandError::Ledger {
                code: "needs_auth",
                detail,
            })
        }
        Err(err) => {
            let retry_after = match err {
                OAuthError::RateLimited {
                    retry_after_seconds,
                } => retry_after_seconds,
                _ => None,
            };
            record_transient_health_tx(
                &mut tx,
                conn.id,
                &token_row,
                now,
                oauth_error_code(&err),
                retry_after,
            )
            .await?;
            tx.commit().await.map_err(anyhow::Error::from)?;
            let code = match err {
                OAuthError::RateLimited { .. } => "concurrency",
                _ => "timeout",
            };
            Err(CommandError::Ledger {
                code,
                detail: err.to_string(),
            })
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn record_auth_loss_tx(
    tx: &mut store::Tx,
    org: Uuid,
    conn: &store::LedgerConnection,
    expected_credentials_sealed: &[u8],
    actor: &str,
    now: DateTime<Utc>,
    reason: &str,
    detail: &str,
) -> anyhow::Result<()> {
    if db::mark_oauth_needs_auth(tx, conn.id, expected_credentials_sealed, now, reason).await? {
        let paused = store::pause_org_ledger_jobs_for_auth(tx, detail, now).await?;
        store::append_event(
            tx,
            org,
            "ledger.auth_lost",
            Some(conn.id),
            actor,
            &json!({
                "connection_id": conn.id,
                "provider": conn.provider,
                "reason": reason,
                "detail": detail,
                "paused_jobs": paused,
            }),
            now,
        )
        .await?;
    }
    Ok(())
}

async fn record_transient_health_tx(
    tx: &mut store::Tx,
    connection_id: Uuid,
    token_row: &db::OAuthTokenRow,
    now: DateTime<Utc>,
    reason: &str,
    retry_after_seconds: Option<u64>,
) -> anyhow::Result<()> {
    let failures = (token_row.health_failures + 1).min(MAX_FAILURES);
    let delay_secs = match retry_after_seconds {
        Some(s) => s.clamp(60, 86_400) as i64,
        None => (60i64 << (failures - 1)).min(3600),
    };
    let next = (failures < MAX_FAILURES).then_some(now + Duration::seconds(delay_secs));
    db::record_oauth_health(
        tx,
        connection_id,
        &token_row.credentials_sealed,
        now,
        next,
        Some(reason),
        failures,
    )
    .await?;
    Ok(())
}

/// Background (`ledger.maintain`) and manual Admin (`ledger.renew`) health
/// check and early token renewal for an active OAuth ledger connection.
pub async fn maintain(
    cx: &mut Cx<'_>,
    input: ConnectionId,
    manual: bool,
) -> Result<Value, CommandError> {
    let conn = store::ledger_connection_by_id(&mut cx.tx, input.connection_id)
        .await?
        .filter(|c| c.auth_kind == "authorization_code" && c.status != "disabled")
        .ok_or(CommandError::NotFound("OAuth ledger connection"))?;
    let provider = parse_oauth_provider(&conn.provider)?;
    let token_row = db::get_oauth_tokens(&mut cx.tx, conn.id)
        .await?
        .ok_or(CommandError::NotFound("OAuth ledger credentials"))?;
    if conn.status == "needs_auth" || token_row.needs_reauth {
        return Err(conflict(format!(
            "Reconnect {} in Settings → Ledger to restore access",
            provider.display_name()
        )));
    }
    if !manual
        && (token_row.health_failures >= MAX_FAILURES
            || token_row.next_health_check_at.is_some_and(|at| at > cx.now))
    {
        return Err(conflict("Ledger connection is not due for a check yet"));
    }
    if manual
        && token_row.last_health_error.as_deref() == Some("rate_limited")
        && token_row.next_health_check_at.is_some_and(|at| at > cx.now)
    {
        return Err(conflict(
            "Ledger asked Payvy to wait; try again after the retry window",
        ));
    }
    if cx.preview {
        return Ok(json!({
            "connection_id": conn.id,
            "health": health_view(&conn, Some(&token_row), cx.now),
            "note": "Preview does not check or renew credentials",
        }));
    }

    let client = provider_client(cx, provider)?;
    let sealer = &cx.bank()?.sealer;
    let fresh = ensure_fresh_access_token(
        cx.store,
        cx.clock,
        sealer,
        client,
        cx.org,
        conn.id,
        &cx.actor.name,
        RENEW_EARLY,
    )
    .await;

    let fresh = match fresh {
        Ok(f) => f,
        Err(CommandError::Ledger {
            code: "needs_auth",
            detail,
        }) => {
            let latest_conn = store::ledger_connection_by_id(&mut cx.tx, conn.id)
                .await?
                .unwrap_or(conn);
            let latest_tokens = db::get_oauth_tokens(&mut cx.tx, latest_conn.id).await?;
            let status = if latest_tokens.as_ref().is_some_and(|t| t.needs_reauth) {
                "needs_auth"
            } else {
                latest_conn.status.as_str()
            };
            return Ok(json!({
                "connection_id": latest_conn.id,
                "renewed": false,
                "status": status,
                "health": health_view(&latest_conn, latest_tokens.as_ref(), (cx.clock)()),
                "error": detail,
            }));
        }
        Err(err) => return Err(err),
    };

    // Probe the remote entity using the fresh access token (already durably
    // committed if renewed) and update health in a short CAS write.
    let probed = bounded(
        OAUTH_HTTP_TIMEOUT,
        client.probe(&fresh.access_token, &conn.account_id),
    )
    .await;
    let now = (cx.clock)();
    let mut tx = cx.store.begin(cx.org).await?;
    let current = store::ledger_connection_by_id(&mut tx, conn.id)
        .await?
        .filter(|c| c.status == "active")
        .ok_or_else(|| {
            conflict("Ledger connection changed during maintenance; result discarded")
        })?;
    let current_tokens = db::get_oauth_tokens(&mut tx, current.id)
        .await?
        .filter(|t| !t.needs_reauth && t.credentials_sealed == fresh.credentials_sealed)
        .ok_or_else(|| {
            conflict("Ledger connection changed during maintenance; result discarded")
        })?;

    match probed {
        Ok(entity) if entity.entity_id == current.account_id => {
            let next = next_check(now, current_tokens.token_expires_at);
            db::record_oauth_health(
                &mut tx,
                current.id,
                &fresh.credentials_sealed,
                now,
                Some(next),
                None,
                0,
            )
            .await?;
            store::append_event(
                &mut tx,
                cx.org,
                "ledger.connection_checked",
                Some(current.id),
                &cx.actor.name,
                &json!({
                    "connection_id": current.id,
                    "provider": current.provider,
                    "status": "connected",
                    "renewed": fresh.renewed,
                }),
                now,
            )
            .await?;
        }
        Ok(_) => {
            record_auth_loss_tx(
                &mut tx,
                cx.org,
                &current,
                &fresh.credentials_sealed,
                &cx.actor.name,
                now,
                "entity_changed",
                "Ledger returned a different entity; reconnect and review the books.",
            )
            .await?;
        }
        Err(err @ (OAuthError::InvalidGrant | OAuthError::Unauthorized)) => {
            record_auth_loss_tx(
                &mut tx,
                cx.org,
                &current,
                &fresh.credentials_sealed,
                &cx.actor.name,
                now,
                oauth_error_code(&err),
                &err.to_string(),
            )
            .await?;
        }
        Err(err) => {
            let retry_after = match err {
                OAuthError::RateLimited {
                    retry_after_seconds,
                } => retry_after_seconds,
                _ => None,
            };
            record_transient_health_tx(
                &mut tx,
                current.id,
                &current_tokens,
                now,
                oauth_error_code(&err),
                retry_after,
            )
            .await?;
            store::append_event(
                &mut tx,
                cx.org,
                "ledger.connection_checked",
                Some(current.id),
                &cx.actor.name,
                &json!({
                    "connection_id": current.id,
                    "provider": current.provider,
                    "status": "retrying",
                    "reason": oauth_error_code(&err),
                    "renewed": fresh.renewed,
                }),
                now,
            )
            .await?;
        }
    }
    let updated = store::ledger_connection_by_id(&mut tx, current.id)
        .await?
        .unwrap_or(current);
    let updated_tokens = db::get_oauth_tokens(&mut tx, updated.id).await?;
    tx.commit().await.map_err(anyhow::Error::from)?;
    let status = if updated_tokens.as_ref().is_some_and(|t| t.needs_reauth) {
        "needs_auth"
    } else {
        updated.status.as_str()
    };
    Ok(json!({
        "connection_id": updated.id,
        "renewed": fresh.renewed,
        "status": status,
        "health": health_view(&updated, updated_tokens.as_ref(), now),
    }))
}

pub async fn renew(cx: &mut Cx<'_>, input: ConnectionId) -> Result<Value, CommandError> {
    maintain(cx, input, true).await
}

/// Just-in-time access token helper for OAuth adapters (`qbo`, `xero`) inside
/// posting, sync, and void commands. Refreshes atomically on
/// `ledger_oauth_tokens` in a standalone short transaction when within 2
/// minutes of expiry — never contending with `ledger_connections` row locks.
pub async fn access_token_for_connection(
    state: &crate::AppState,
    org: Uuid,
    connection_id: Uuid,
    provider: Provider,
    actor_name: &str,
) -> Result<FreshAccess, CommandError> {
    let client = state
        .ledger_oauth
        .get(provider)
        .ok_or(CommandError::NotConfigured(
            "this ledger's OAuth app is not configured on this server",
        ))?;
    let sealer = &state
        .bank
        .as_deref()
        .ok_or(CommandError::NotConfigured(
            "PAYVY_SECRETS_KEY is not configured",
        ))?
        .sealer;
    ensure_fresh_access_token(
        &state.store,
        &state.clock,
        sealer,
        client,
        org,
        connection_id,
        actor_name,
        JIT_RENEW_EARLY,
    )
    .await
}

pub(crate) async fn access_token_for(
    cx: &Cx<'_>,
    connection: &store::LedgerConnection,
) -> Result<String, CommandError> {
    let provider = parse_oauth_provider(&connection.provider)?;
    let client = provider_client(cx, provider)?;
    let sealer = &cx.bank()?.sealer;
    let fresh = ensure_fresh_access_token(
        cx.store,
        cx.clock,
        sealer,
        client,
        cx.org,
        connection.id,
        &cx.actor.name,
        JIT_RENEW_EARLY,
    )
    .await?;
    Ok(fresh.access_token)
}

/// Stage an OAuth refresh token for best-effort revocation AFTER `tx.commit()`
/// succeeds, with no DB lock held. Never runs on preview or if commit fails.
pub(crate) async fn queue_revoke_after_commit(
    cx: &mut Cx<'_>,
    connection: &store::LedgerConnection,
) {
    if cx.preview || connection.auth_kind != "authorization_code" {
        return;
    }
    let Some(provider) = Provider::parse(&connection.provider) else {
        return;
    };
    if !cx.ledger_oauth.is_configured(provider) {
        return;
    }
    let Ok(Some(token_row)) = db::get_oauth_tokens(&mut cx.tx, connection.id).await else {
        return;
    };
    let Ok(bank) = cx.bank() else {
        return;
    };
    let Ok(creds) = Credentials::open(
        &bank.sealer,
        cx.org,
        &connection_purpose(provider, connection.id),
        &token_row.credentials_sealed,
    ) else {
        return;
    };
    let Some(refresh_token) = creds.refresh else {
        return;
    };
    cx.ledger_oauth_revokes_after_commit.push(PendingRevoke {
        provider,
        connection_id: connection.id,
        refresh_token,
    });
}

/// Execute queued best-effort OAuth revocations after the disconnect
/// transaction has committed and all database locks have been released.
pub(crate) async fn run_post_commit_revokes(registry: &Registry, revokes: Vec<PendingRevoke>) {
    for revoke in revokes {
        let Some(client) = registry.get(revoke.provider) else {
            continue;
        };
        if let Err(err) = bounded(REVOKE_HTTP_TIMEOUT, client.revoke(&revoke.refresh_token)).await {
            tracing::warn!(
                connection = %revoke.connection_id,
                provider = %revoke.provider.as_str(),
                "best-effort ledger OAuth revoke failed: {err}"
            );
        }
    }
}
