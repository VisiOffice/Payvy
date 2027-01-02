pub mod airwallex_webhook;
pub mod auth;
pub mod bill_batch_worker;
pub mod billing;
pub mod commands;
pub mod confirm;
pub mod convert;
pub mod directory;
pub mod directory_webhook;
pub mod directory_worker;
pub mod dns;
pub mod emails;
pub mod entitlements;
pub mod eval;
pub mod extract_worker;
pub mod inbound;
pub mod ledger_oauth_worker;
pub mod ledger_sync_worker;
pub mod ledger_worker;
pub mod mailer;
pub mod mcp;
pub mod mercury_webhook;
pub mod notification_worker;
pub mod oauth;
pub mod oidc;
pub mod operator;
pub mod page_count;
pub mod payment_worker;
pub mod portal;
pub mod qbo;
pub mod scan;
pub mod secrets;
pub mod sigv4;
pub mod source_text;
pub mod sso_auth;
pub mod suite_auth;
pub mod webhook_delivery;
pub mod webhook_worker;
pub mod xero;

mod permissions;

use std::sync::Arc;

use axum::extract::{Path, Request, State};
use axum::http::{StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Extension, Json, Router};
use chrono::{DateTime, Utc};
use payvy_domain::email;
use payvy_store::{ActorKind, Store};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::commands::{CommandError, Mode};
use crate::confirm::Confirmer;

/// Who is calling: every command and event records this. People can sign
/// off (approve, release, accept a workflow); agents can do everything else.
#[derive(Debug, Clone)]
pub struct Actor {
    pub org_id: Uuid,
    pub name: String,
    pub kind: ActorKind,
    bootstrap: bool,
    /// Set when this caller authenticated with an `api_keys` row.
    /// The bootstrap admin key, a session cookie, and OAuth connections have none.
    pub key_id: Option<Uuid>,
    /// Set when this caller authenticated with an OAuth agent connection.
    pub connection_id: Option<Uuid>,
    /// Granted OAuth scopes when `connection_id` is `Some`.
    pub scopes: Option<Vec<String>>,
    /// Optional MCP toolsets configured on an OAuth agent connection.
    /// Narrowing only: filters `tools/list` and never changes permissions.
    pub toolsets: Option<Vec<String>>,
    /// Set when this caller's current browser session came from an SSO connection.
    pub sso_connection_id: Option<Uuid>,
    /// Set when this caller has verified their identity via shared OIDC sign-in.
    pub suite_sub: Option<String>,
    /// Set only for a vendor contact signed in to the vendor portal: the
    /// vendor and contact its session carries (`ActorKind::VendorContact`).
    pub portal: Option<PortalAccess>,
    /// Set when this caller authenticated with a vendor API key row
    /// (`vendor_api_keys`), never with an `api_keys` row.
    pub vendor_key_id: Option<Uuid>,
    /// Set only by [`Actor::previewing`]: a person at the company looking at
    /// this vendor's portal as the vendor sees it (`vendor.portal_preview`).
    /// The actor stays the person; it is never a vendor contact.
    preview_vendor: Option<Uuid>,
}

/// What a vendor contact's portal session carries besides its company.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PortalAccess {
    pub vendor_id: Uuid,
    pub contact_id: Uuid,
}

impl Actor {
    /// Trusted server/CLI operator only. Never derive this from an actor name.
    pub fn administrator(org_id: Uuid, name: impl Into<String>) -> Self {
        Self {
            org_id,
            name: name.into(),
            kind: ActorKind::Person,
            bootstrap: true,
            key_id: None,
            connection_id: None,
            scopes: None,
            toolsets: None,
            sso_connection_id: None,
            suite_sub: None,
            portal: None,
            vendor_key_id: None,
            preview_vendor: None,
        }
    }

    pub fn person(org_id: Uuid, name: impl Into<String>) -> Self {
        Self {
            org_id,
            name: name.into(),
            kind: ActorKind::Person,
            bootstrap: false,
            key_id: None,
            connection_id: None,
            scopes: None,
            toolsets: None,
            sso_connection_id: None,
            suite_sub: None,
            portal: None,
            vendor_key_id: None,
            preview_vendor: None,
        }
    }

    pub fn agent(org_id: Uuid, name: impl Into<String>) -> Self {
        Self {
            org_id,
            name: name.into(),
            kind: ActorKind::Agent,
            bootstrap: false,
            key_id: None,
            connection_id: None,
            scopes: None,
            toolsets: None,
            sso_connection_id: None,
            suite_sub: None,
            portal: None,
            vendor_key_id: None,
            preview_vendor: None,
        }
    }

    /// An OAuth agent connection. Always `ActorKind::Agent`, never has `key_id`.
    pub fn connection(
        org_id: Uuid,
        connection_id: Uuid,
        name: impl Into<String>,
        scopes: Vec<String>,
    ) -> Self {
        Self {
            org_id,
            name: name.into(),
            kind: ActorKind::Agent,
            bootstrap: false,
            key_id: None,
            connection_id: Some(connection_id),
            scopes: Some(scopes),
            toolsets: None,
            sso_connection_id: None,
            suite_sub: None,
            portal: None,
            vendor_key_id: None,
            preview_vendor: None,
        }
    }

    /// A vendor contact signed in to the vendor portal. It runs only
    /// `portal.*` commands (`permissions::allowed`), and every portal read
    /// re-checks the contact through `payvy_store::portal::scope`.
    pub fn vendor_contact(org_id: Uuid, vendor_id: Uuid, contact_id: Uuid) -> Self {
        Self {
            org_id,
            name: payvy_store::portal::actor_name(contact_id),
            kind: ActorKind::VendorContact,
            bootstrap: false,
            key_id: None,
            connection_id: None,
            scopes: None,
            toolsets: None,
            sso_connection_id: None,
            suite_sub: None,
            portal: Some(PortalAccess {
                vendor_id,
                contact_id,
            }),
            vendor_key_id: None,
            preview_vendor: None,
        }
    }

    /// A vendor's read-only API key. It runs only read-only `portal.*`
    /// commands (`permissions::allowed`), and every portal read re-checks
    /// the key through `payvy_store::portal::scope_for_key`.
    pub fn vendor_key(org_id: Uuid, vendor_id: Uuid, contact_id: Uuid, key_id: Uuid) -> Self {
        Self {
            org_id,
            name: payvy_store::vendor_api_keys::key_actor_name(key_id),
            kind: ActorKind::VendorKey,
            bootstrap: false,
            key_id: None,
            connection_id: None,
            scopes: None,
            toolsets: None,
            sso_connection_id: None,
            suite_sub: None,
            portal: Some(PortalAccess {
                vendor_id,
                contact_id,
            }),
            vendor_key_id: Some(key_id),
            preview_vendor: None,
        }
    }

    /// This person, previewing a vendor's portal: it may run the portal
    /// reads in `PORTAL_PREVIEW_COMMANDS` for that vendor and no other
    /// portal command. Nobody but a person previews: for an agent, a
    /// connection, a vendor contact or a vendor key this changes nothing.
    /// The command route calls it only after checking the preview ticket
    /// (`commands::preview_actor`); every read still checks that the person
    /// may see the vendor.
    pub fn previewing(mut self, vendor_id: Uuid) -> Self {
        if self.kind == ActorKind::Person && self.connection_id.is_none() {
            self.preview_vendor = Some(vendor_id);
        }
        self
    }

    /// The vendor whose portal this person is previewing, if any.
    pub fn preview_vendor(&self) -> Option<Uuid> {
        self.preview_vendor
            .filter(|_| self.kind == ActorKind::Person)
    }

    /// The `api_keys` row this caller authenticated as.
    pub fn with_key(mut self, key_id: Uuid) -> Self {
        self.key_id = Some(key_id);
        self
    }

    /// Sets the optional MCP toolset filter carried by an OAuth connection.
    pub fn with_toolsets(mut self, toolsets: Option<Vec<String>>) -> Self {
        self.toolsets = toolsets;
        self
    }

    /// Marks this person caller as authenticated via the given SSO connection.
    pub fn with_sso_connection(mut self, sso_connection_id: Uuid) -> Self {
        self.sso_connection_id = Some(sso_connection_id);
        self
    }

    /// Attaches a verified shared sign-in OIDC subject to this person caller.
    pub fn with_suite_sub(mut self, suite_sub: impl Into<String>) -> Self {
        self.suite_sub = Some(suite_sub.into());
        self
    }

    /// True when this actor is an OAuth connection without the `prepare` scope.
    pub fn is_read_only(&self) -> bool {
        self.scopes
            .as_ref()
            .is_some_and(|s| !s.iter().any(|scope| scope == "prepare"))
    }
}

/// Where "now" comes from. The only place the server reads the clock, so
/// tests can move time to see a hold finish.
pub type Clock = Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>;

#[derive(Clone)]
pub struct AppState {
    pub store: Store,
    /// The bootstrap key from PAYVY_API_KEY. It authenticates as the person
    /// `admin` in the default organization and signs confirm tokens. Keys
    /// for named people and agents live in `api_keys`.
    pub admin_key: Arc<str>,
    /// Cross-company service credential from PAYVY_OPERATOR_KEY. Never stored
    /// in `api_keys` and not tied to any company (`org_id`).
    pub operator_key: Option<Arc<str>>,
    /// Hosted Payvy (`PAYVY_HOSTED=true`): each company's plan entitlement
    /// gates the built-in reader and new payments (`entitlements.rs`).
    /// Self-hosted (false) has no plans: everything is on.
    pub hosted: bool,
    pub confirm: Arc<Confirmer>,
    pub clock: Clock,
    /// None when no object store is configured: document commands then say
    /// so instead of failing obscurely.
    pub storage: Option<Arc<payvy_storage::Storage>>,
    /// None when email intake isn't configured: the webhook answers 404 and
    /// the email commands say so.
    pub inbound: Option<Arc<inbound::Inbound>>,
    /// None when no model is configured to read documents: document.extract
    /// says so, and the background reader doesn't run.
    pub extractor: Option<Arc<payvy_extract::Extractor>>,
    /// Tests only: where a company's own model key is sent instead of its
    /// provider's address. Nothing in configuration sets it, so in
    /// production a company key only ever goes to Anthropic or OpenAI.
    pub reader_key_origin: Option<String>,
    /// None when PAYVY_SECRETS_KEY isn't set: bank commands say so, and
    /// bills are paid outside Payvy and marked paid.
    pub bank: Option<Arc<Bank>>,
    /// None when PAYVY_NACHA_KEY isn't set: NACHA connect and recipient/batch
    /// writes return NotConfigured with a plain message.
    pub nacha_vault: Option<Arc<dyn secrets::BankVault>>,
    /// None when PAYVY_PUBLIC_URL isn't set: nobody can sign in to the web
    /// app, and API keys still work.
    pub auth: Option<Arc<auth::Auth>>,
    /// Woken when someone asks for bills from a file of several invoices,
    /// so the batch worker starts at once instead of on its next pass.
    pub bill_batches: Arc<tokio::sync::Notify>,
    pub card_window_changed: Arc<tokio::sync::Notify>,
    /// The built web app (web/dist), served for every path the API doesn't
    /// claim. None serves only the API.
    pub web_dir: Option<std::path::PathBuf>,
    /// None until a ledger adapter is configured. Posting then says so.
    /// Tests pass a fake. Production does not talk to a ledger yet.
    pub ledger: Option<Arc<dyn payvy_ledger::Ledger + Send + Sync>>,
    /// Configured OAuth 2.0 ledger providers (QBO, Xero, etc.). Empty when none
    /// are configured on this server.
    pub ledger_oauth: Arc<commands::LedgerOAuthRegistry>,
    /// Hosted only: the management app's billing API (PAYVY_BILLING_URL and
    /// PAYVY_BILLING_KEY), behind Settings > Billing. None: billing.* say
    /// billing isn't available here.
    pub billing: Option<Arc<billing::Billing>>,
    /// Additional `Origin` values allowed on `/mcp` beside `PAYVY_PUBLIC_URL`
    /// (`PAYVY_MCP_ALLOWED_ORIGINS`).
    pub mcp_allowed_origins: Arc<Vec<String>>,
    /// Per-address sliding-window rate limiter for `/oauth/register` and `/oauth/token`.
    pub oauth_limiter: Arc<oauth::RateLimiter>,
    /// Bounded JWKS cache for OIDC single sign-on ID token verification.
    pub jwks_cache: oidc::JwksCache,
    /// Server-wide shared OIDC sign-in configuration (`PAYVY_SUITE_*`).
    /// `None` leaves self-hosted behaviour completely unchanged.
    pub suite: Option<Arc<suite_auth::SuiteConfig>>,
    /// Upstream organisation directory (`PAYVY_DIRECTORY_URL`).
    /// `None` when shared sign-in is unset.
    pub directory: Option<Arc<dyn directory::OrganisationDirectory>>,
    /// Signed directory membership webhook (`PAYVY_MEMBERSHIP_WEBHOOK_SECRET`).
    pub membership_webhook: Option<Arc<directory_webhook::MembershipWebhookConfig>>,
    /// Bounded 5-minute cache of positive directory membership checks.
    pub membership_cache: directory::MembershipCache,
    /// Injectable DNS TXT resolver for `sso.domain_verify`.
    pub txt_resolver: Arc<dyn dns::TxtResolver>,
    /// None when the vendor portal is off on this server (`PAYVY_PORTAL=off`,
    /// or no `PAYVY_PUBLIC_URL`): portal routes answer `not_configured` and
    /// nobody can be invited.
    pub portal: Option<Arc<portal::Portal>>,
    /// None when no malware scan is configured (`PAYVY_CLAMAV_ADDR`): files
    /// vendors upload through the portal go to the inbox unscanned, like
    /// every other upload.
    pub scanner: Option<Arc<scan::Scanner>>,
    /// None when no Office converter is configured
    /// (`PAYVY_OFFICE_CONVERTER`): Word and Excel files are refused.
    pub office_converter: Option<Arc<dyn convert::OfficeConverter>>,
    /// Per-key sliding-window rate limiter for vendor API keys.
    pub vendor_key_limiter: Arc<oauth::RateLimiter>,
    /// Per-org paging cursor for `payment_worker::suggest_po_matches`.
    pub po_suggestion_cursors: Arc<
        std::sync::Mutex<
            std::collections::HashMap<Uuid, payvy_store::purchase_orders::PoSuggestionCursor>,
        >,
    >,
}

/// Paying through the customer's bank: the key bank tokens are sealed with,
/// and where each bank's API is (tests point these at a fake).
pub struct Bank {
    pub sealer: secrets::Sealer,
    pub ramp: Option<ramp::Config>,
    pub mercury_production: String,
    pub mercury_sandbox: String,
    pub rho_production: String,
    pub rho_sandbox: String,
    pub airwallex: AirwallexConfig,
    /// Where Mercury can reach this server (PAYVY_WEBHOOK_URL, e.g.
    /// https://dev.payvy.com). With it, connecting Mercury registers a
    /// webhook so payment updates arrive at once; without it the payment
    /// checker's polling is the only path.
    pub webhook_base: Option<String>,
    /// The addresses this server's requests to a bank come from
    /// (PAYVY_OUTBOUND_IP). Mercury's direct mode only accepts a token from
    /// addresses on its allowlist, so Settings > Bank shows these to copy.
    /// The server doesn't work them out: it can't see its own public
    /// address from behind NAT or a proxy.
    pub outbound_ips: Vec<std::net::IpAddr>,
}

/// PAYVY_OUTBOUND_IP: one address or several separated by commas.
pub fn parse_outbound_ips(value: &str) -> anyhow::Result<Vec<std::net::IpAddr>> {
    let mut ips = Vec::new();
    for part in value.split(',').map(str::trim).filter(|p| !p.is_empty()) {
        let ip: std::net::IpAddr = part
            .parse()
            .map_err(|_| anyhow::anyhow!("PAYVY_OUTBOUND_IP: {part:?} is not an IP address"))?;
        anyhow::ensure!(
            !ip.is_loopback() && !ip.is_unspecified(),
            "PAYVY_OUTBOUND_IP: {ip} is not an address a bank could see"
        );
        if !ips.contains(&ip) {
            ips.push(ip);
        }
    }
    Ok(ips)
}

/// Where Airwallex connections talk to, and the clients they share. One
/// client per connection and key keeps Airwallex's 30-minute bearer token
/// in memory, so every call for a connection reuses one login (Airwallex
/// allows 100 logins a minute per key). The token is never stored.
#[derive(Clone)]
pub struct AirwallexConfig {
    pub production: String,
    /// `PAYVY_AIRWALLEX_SANDBOX_URL` points this at a local fake (debug
    /// builds only).
    pub sandbox: String,
    pub(crate) clients: AirwallexClients,
}

/// Clients by connection, with a hash of the sealed key they were made
/// from: a replaced key makes a new client.
pub(crate) type AirwallexClients = std::sync::Arc<
    std::sync::Mutex<
        std::collections::HashMap<
            uuid::Uuid,
            ([u8; 32], std::sync::Arc<payvy_pay::airwallex::Airwallex>),
        >,
    >,
>;

impl AirwallexConfig {
    /// Both environments at one base URL, for tests against a fake.
    pub fn at(base: &str) -> Self {
        Self {
            production: base.into(),
            sandbox: base.into(),
            clients: Default::default(),
        }
    }
}

impl Default for AirwallexConfig {
    fn default() -> Self {
        Self {
            production: payvy_pay::airwallex::AIRWALLEX_PRODUCTION.into(),
            sandbox: payvy_pay::airwallex::AIRWALLEX_SANDBOX.into(),
            clients: Default::default(),
        }
    }
}

impl Bank {
    pub fn new(sealer: secrets::Sealer) -> Self {
        Self {
            sealer,
            ramp: None,
            mercury_production: payvy_pay::MERCURY_PRODUCTION.into(),
            mercury_sandbox: payvy_pay::MERCURY_SANDBOX.into(),
            rho_production: payvy_pay::RHO_PRODUCTION.into(),
            rho_sandbox: payvy_pay::RHO_SANDBOX.into(),
            airwallex: AirwallexConfig::default(),
            webhook_base: None,
            outbound_ips: Vec::new(),
        }
    }
}

impl AppState {
    pub async fn connect(database_url: &str, admin_key: &str) -> anyhow::Result<Self> {
        Ok(Self::new(Store::connect(database_url).await?, admin_key))
    }

    pub fn new(store: Store, admin_key: &str) -> Self {
        Self {
            store,
            admin_key: admin_key.into(),
            operator_key: None,
            hosted: false,
            confirm: Arc::new(Confirmer::new(admin_key.as_bytes())),
            clock: Arc::new(Utc::now),
            storage: None,
            inbound: None,
            extractor: None,
            reader_key_origin: None,
            bank: None,
            nacha_vault: None,
            auth: None,
            bill_batches: Arc::new(tokio::sync::Notify::new()),
            card_window_changed: Arc::new(tokio::sync::Notify::new()),
            web_dir: None,
            ledger: None,
            ledger_oauth: Arc::new(commands::LedgerOAuthRegistry::new()),
            billing: None,
            mcp_allowed_origins: Arc::new(
                oauth::DEFAULT_MCP_ALLOWED_ORIGINS
                    .iter()
                    .map(|s| (*s).to_owned())
                    .collect(),
            ),
            oauth_limiter: Arc::new(oauth::RateLimiter::default()),
            jwks_cache: oidc::JwksCache::new(),
            suite: None,
            directory: None,
            membership_webhook: None,
            membership_cache: directory::MembershipCache::new(),
            txt_resolver: Arc::new(dns::SystemTxtResolver),
            portal: None,
            scanner: None,
            office_converter: None,
            vendor_key_limiter: Arc::new(oauth::RateLimiter::default()),
            po_suggestion_cursors: Arc::new(
                std::sync::Mutex::new(std::collections::HashMap::new()),
            ),
        }
    }

    pub fn with_scanner(mut self, scanner: scan::Scanner) -> Self {
        self.scanner = Some(Arc::new(scanner));
        self
    }

    pub fn with_office_converter(mut self, converter: Arc<dyn convert::OfficeConverter>) -> Self {
        self.office_converter = Some(converter);
        self
    }

    pub fn with_portal(mut self, portal: portal::Portal) -> Self {
        self.portal = Some(Arc::new(portal));
        self
    }

    pub fn with_txt_resolver(mut self, resolver: Arc<dyn dns::TxtResolver>) -> Self {
        self.txt_resolver = resolver;
        self
    }

    pub fn with_mcp_allowed_origins(mut self, origins: Vec<String>) -> Self {
        self.mcp_allowed_origins = Arc::new(origins);
        self
    }

    pub fn with_storage(mut self, storage: payvy_storage::Storage) -> Self {
        self.storage = Some(Arc::new(storage));
        self
    }

    pub fn with_inbound(mut self, inbound: inbound::Inbound) -> Self {
        self.inbound = Some(Arc::new(inbound));
        self
    }

    pub fn with_extractor(mut self, extractor: payvy_extract::Extractor) -> Self {
        self.extractor = Some(Arc::new(extractor));
        self
    }

    pub fn with_bank(mut self, bank: Bank) -> Self {
        self.bank = Some(Arc::new(bank));
        self
    }

    pub fn with_nacha_vault(mut self, vault: Arc<dyn secrets::BankVault>) -> Self {
        self.nacha_vault = Some(vault);
        self
    }

    pub fn with_auth(mut self, auth: auth::Auth) -> Self {
        self.auth = Some(Arc::new(auth));
        self
    }

    pub fn with_web(mut self, dir: impl Into<std::path::PathBuf>) -> Self {
        self.web_dir = Some(dir.into());
        self
    }

    pub fn with_clock(mut self, clock: Clock) -> Self {
        self.clock = clock;
        self
    }

    pub fn with_ledger(mut self, ledger: impl payvy_ledger::Ledger + 'static) -> Self {
        self.ledger = Some(Arc::new(ledger));
        self
    }

    pub fn with_ledger_oauth(
        mut self,
        provider: impl payvy_ledger::oauth::LedgerOAuthProvider + 'static,
    ) -> Self {
        let mut reg = (*self.ledger_oauth).clone();
        reg.insert(Arc::new(provider));
        self.ledger_oauth = Arc::new(reg);
        self
    }

    pub fn with_billing(mut self, billing: billing::Billing) -> Self {
        self.billing = Some(Arc::new(billing));
        self
    }

    pub fn with_suite(mut self, suite: suite_auth::SuiteConfig) -> Self {
        self.suite = Some(Arc::new(suite));
        self
    }

    pub fn with_directory(mut self, directory: Arc<dyn directory::OrganisationDirectory>) -> Self {
        self.directory = Some(directory);
        self
    }

    pub fn with_membership_webhook(
        mut self,
        webhook: directory_webhook::MembershipWebhookConfig,
    ) -> Self {
        self.membership_webhook = Some(Arc::new(webhook));
        self
    }

    pub fn with_operator_key(mut self, key: &str) -> Self {
        assert!(
            key.len() >= 32,
            "operator_key must be at least 32 characters"
        );
        assert!(
            !secret_eq(key, &self.admin_key),
            "operator_key must differ from admin_key"
        );
        self.operator_key = Some(key.into());
        self
    }

    /// Hosted mode: plan entitlements are enforced. Requires the operator
    /// key, since only the operator can grant one.
    pub fn hosted(mut self) -> Self {
        assert!(
            self.operator_key.is_some(),
            "hosted mode needs the operator key (PAYVY_OPERATOR_KEY)"
        );
        self.hosted = true;
        self
    }

    pub(crate) fn is_admin_key(&self, given: &str) -> bool {
        !self.admin_key.is_empty() && secret_eq(given, &self.admin_key)
    }

    pub(crate) fn is_operator_key(&self, given: &str) -> bool {
        self.operator_key
            .as_deref()
            .is_some_and(|op| !op.is_empty() && secret_eq(given, op))
    }
}

/// A new random API key and the hash that gets stored. The key is shown once.
pub fn new_api_key() -> anyhow::Result<(String, String)> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|e| anyhow::anyhow!("no randomness: {e}"))?;
    let key = format!("pv_{}", hex::encode(bytes));
    let hash = hash_key(&key);
    Ok((key, hash))
}

pub fn hash_key(key: &str) -> String {
    hex::encode(Sha256::digest(key.as_bytes()))
}

/// A new vendor API key and the hash that gets stored. The key carries its
/// company id (`pvk_<org>_<secret>`) so authentication can open that
/// company's row-level-security scope; the secret is shown once.
pub fn new_vendor_api_key(org_id: Uuid) -> anyhow::Result<(String, String)> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|e| anyhow::anyhow!("no randomness: {e}"))?;
    let key = format!("pvk_{org_id}_{}", hex::encode(bytes));
    let hash = hash_key(&key);
    Ok((key, hash))
}

/// The company a vendor API key claims, from its plain-text prefix. The
/// hash lookup inside that company's scope decides whether it is real.
pub fn vendor_key_org(token: &str) -> Option<Uuid> {
    let rest = token.strip_prefix("pvk_")?;
    let (org, secret) = rest.split_once('_')?;
    if secret.len() != 64 || !secret.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    org.parse().ok()
}

/// Vendor API keys may make at most this many authenticated calls in the
/// limiter's 15-minute window.
pub const VENDOR_KEY_LIMIT: usize = 600;

pub(crate) enum VendorKeyLookup {
    Actor(Box<Actor>),
    RateLimited,
    Refused,
}

/// Authenticates a presented vendor API key: hash lookup in the company's
/// scope, then the per-key rate limit. Called only by the portal's command
/// route and `/mcp`, never by the company's routes.
pub(crate) async fn actor_for_vendor_key(state: &AppState, token: &str) -> VendorKeyLookup {
    // A server with no vendor portal has no vendor keys either, on any route.
    if state.portal.is_none() {
        return VendorKeyLookup::Refused;
    }
    let Some(org) = vendor_key_org(token) else {
        return VendorKeyLookup::Refused;
    };
    let now = (state.clock)();
    match state
        .store
        .actor_for_vendor_key_hash(org, &hash_key(token), now)
        .await
    {
        Ok(Some(auth)) => {
            if !state.vendor_key_limiter.check(
                &format!("vendor_key:{}", auth.key_id),
                now,
                VENDOR_KEY_LIMIT,
            ) {
                return VendorKeyLookup::RateLimited;
            }
            VendorKeyLookup::Actor(Box::new(Actor::vendor_key(
                org,
                auth.vendor_id,
                auth.contact_id,
                auth.key_id,
            )))
        }
        Ok(None) => VendorKeyLookup::Refused,
        Err(e) => {
            tracing::error!("vendor api key lookup: {e:#}");
            VendorKeyLookup::Refused
        }
    }
}

pub fn router(state: AppState) -> Router {
    let authed = Router::new()
        .route("/api/commands", get(list_commands))
        .route("/api/commands/{name}", post(run_command))
        .route("/api/documents/{id}/file", get(document_file))
        .route("/api/documents/{id}/cover", get(document_cover))
        .route("/api/vendor-documents/{id}/file", get(vendor_document_file))
        .route("/api/nacha-batches/download", post(nacha_batch_download))
        // A 25 MB document arrives as about 34 MB of base64 in JSON.
        .layer(axum::extract::DefaultBodyLimit::max(36 * 1024 * 1024))
        .route_layer(middleware::from_fn_with_state(state.clone(), authenticate));
    let mcp_routes = Router::new()
        .route(
            "/mcp",
            post(mcp::handle)
                .get(mcp_method_not_allowed)
                .delete(mcp_method_not_allowed),
        )
        .layer(axum::extract::DefaultBodyLimit::max(36 * 1024 * 1024))
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            authenticate_mcp,
        ));
    // Signed by the mail front end instead of an API key; see `inbound`.
    let webhooks = Router::new()
        .route("/webhooks/email", post(inbound::webhook))
        .route(
            "/webhooks/mercury/{org}/{connection}",
            post(mercury_webhook::webhook),
        )
        .route(
            "/webhooks/airwallex/{connection}",
            post(airwallex_webhook::webhook),
        )
        .route("/webhooks/directory", post(directory_webhook::webhook))
        .layer(axum::extract::DefaultBodyLimit::max(
            email::MAX_RAW_BYTES + 1024,
        ));
    let web_dir = state.web_dir.clone();
    let operator_routes = operator::routes(state.clone());
    // Debug builds only: lets browser tests tick the webhook worker
    // instead of waiting for its pass. It writes no business data and
    // bypasses no command; a release build never registers the route.
    let debug_routes = if cfg!(debug_assertions) {
        Router::new().route("/debug/tick-webhooks", post(debug_tick_webhooks))
    } else {
        Router::new()
    };
    let api = Router::new()
        .route("/health", get(health))
        .merge(debug_routes)
        .merge(authed)
        .merge(mcp_routes)
        .merge(operator_routes)
        .merge(webhooks)
        .merge(auth::routes())
        .merge(portal::routes())
        .merge(sso_auth::routes())
        .merge(suite_auth::routes())
        .merge(oauth::routes())
        .with_state(state);
    match web_dir {
        // The app routes in the browser, so any other path gets index.html.
        Some(dir) => api.fallback_service(
            tower_http::services::ServeDir::new(&dir)
                .fallback(tower_http::services::ServeFile::new(dir.join("index.html"))),
        ),
        None => api,
    }
}

/// Whether this build registers the debug test hooks. A release build
/// never does (the browser tests' tick route then 404s like any path).
pub fn debug_hooks_registered() -> bool {
    cfg!(debug_assertions)
}

async fn debug_tick_webhooks(State(state): State<AppState>) -> Response {
    match crate::webhook_worker::tick(&state).await {
        Ok(attempted) => Json(json!({ "attempted": attempted })).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": { "code": "tick_failed", "message": format!("{e:#}") } })),
        )
            .into_response(),
    }
}

async fn mcp_method_not_allowed() -> Response {
    (
        StatusCode::METHOD_NOT_ALLOWED,
        [(header::ALLOW, "POST")],
        Json(json!({
            "error": {
                "code": "method_not_allowed",
                "message": "Use POST /mcp."
            }
        })),
    )
        .into_response()
}

fn mcp_unauthorized(state: &AppState) -> Response {
    let mut res = (
        StatusCode::UNAUTHORIZED,
        Json(json!({
            "error": { "code": "unauthorized", "message": "Invalid or missing bearer token" }
        })),
    )
        .into_response();
    if let Some(auth) = state.auth.as_ref() {
        let header_val = format!(
            "Bearer resource_metadata=\"{}/.well-known/oauth-protected-resource/mcp\"",
            auth.public_url
        );
        if let Ok(v) = axum::http::HeaderValue::from_str(&header_val) {
            res.headers_mut().insert(header::WWW_AUTHENTICATE, v);
        }
    }
    res
}

async fn authenticate_mcp(State(state): State<AppState>, mut req: Request, next: Next) -> Response {
    // GET and DELETE /mcp answer 405 before auth.
    if matches!(
        *req.method(),
        axum::http::Method::GET | axum::http::Method::DELETE
    ) {
        return mcp_method_not_allowed().await;
    }
    if let Some(origin) = req.headers().get(header::ORIGIN) {
        let Ok(origin) = origin.to_str() else {
            return (
                StatusCode::FORBIDDEN,
                Json(json!({
                    "error": { "code": "forbidden", "message": "Origin not allowed" }
                })),
            )
                .into_response();
        };
        let allowed_public = state
            .auth
            .as_ref()
            .is_some_and(|a| a.public_url.eq_ignore_ascii_case(origin));
        let allowed_extra = state
            .mcp_allowed_origins
            .iter()
            .any(|o| o.eq_ignore_ascii_case(origin));
        if !allowed_public && !allowed_extra {
            return (
                StatusCode::FORBIDDEN,
                Json(json!({
                    "error": { "code": "forbidden", "message": "Origin not allowed" }
                })),
            )
                .into_response();
        }
    }
    let given = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::to_owned);
    if let Some(ref k) = given
        && state.is_operator_key(k)
    {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({
                "error": {
                    "code": "forbidden",
                    "message": "operator credential cannot be used on company endpoints"
                }
            })),
        )
            .into_response();
    }
    // Sessions cannot authenticate /mcp; only API keys or OAuth access tokens.
    let Some(token) = given else {
        return mcp_unauthorized(&state);
    };
    if crate::vendor_key_org(&token).is_some() {
        return match crate::actor_for_vendor_key(&state, &token).await {
            crate::VendorKeyLookup::Actor(actor) => {
                req.extensions_mut().insert(*actor);
                next.run(req).await
            }
            crate::VendorKeyLookup::RateLimited => (
                StatusCode::TOO_MANY_REQUESTS,
                Json(json!({
                    "error": { "code": "rate_limited", "message": "Too many requests with this vendor API key. Wait a few minutes and try again." }
                })),
            )
                .into_response(),
            crate::VendorKeyLookup::Refused => mcp_unauthorized(&state),
        };
    }
    let actor = if state.is_admin_key(&token) {
        Some(Actor::administrator(payvy_store::DEFAULT_ORG, "admin"))
    } else {
        let hash = hash_key(&token);
        match state.store.actor_for_key_hash(&hash).await {
            Ok(Some((org_id, key_id, name, kind))) => Some(Actor {
                org_id,
                name,
                kind,
                bootstrap: false,
                key_id: Some(key_id),
                connection_id: None,
                scopes: None,
                toolsets: None,
                sso_connection_id: None,
                suite_sub: None,
                portal: None,
                vendor_key_id: None,
                preview_vendor: None,
            }),
            Ok(None) if state.auth.is_some() => {
                let now = (state.clock)();
                match state.store.actor_for_access_token_hash(&hash, now).await {
                    Ok(Some(oa)) => Some(
                        Actor::connection(oa.org_id, oa.connection_id, oa.actor, oa.scopes)
                            .with_toolsets(oa.toolsets),
                    ),
                    Ok(None) => None,
                    Err(e) => {
                        tracing::error!("oauth token lookup: {e:#}");
                        return StatusCode::SERVICE_UNAVAILABLE.into_response();
                    }
                }
            }
            Ok(None) => None,
            Err(e) => {
                tracing::error!("api key lookup: {e:#}");
                return StatusCode::SERVICE_UNAVAILABLE.into_response();
            }
        }
    };
    let Some(actor) = actor else {
        return mcp_unauthorized(&state);
    };
    req.extensions_mut().insert(actor);
    next.run(req).await
}

async fn health(State(state): State<AppState>) -> Response {
    match state.store.ping().await {
        Ok(()) => Json(json!({ "ok": true })).into_response(),
        Err(e) => {
            tracing::error!("health: {e:#}");
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({ "ok": false })),
            )
                .into_response()
        }
    }
}

async fn authenticate(State(state): State<AppState>, mut req: Request, next: Next) -> Response {
    let given = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::to_owned);
    if let Some(ref k) = given
        && state.is_operator_key(k)
    {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({
                "error": {
                    "code": "forbidden",
                    "message": "operator credential cannot be used on company endpoints"
                }
            })),
        )
            .into_response();
    }
    // A vendor's key is nobody on the company's routes (commands, document
    // files, NACHA downloads): it is refused here before any lookup, real
    // or not, and works only on the portal's command route and `/mcp`.
    if let Some(k) = &given
        && crate::vendor_key_org(k).is_some()
    {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": { "code": "unauthorized", "message": "missing or wrong API key" } })),
        )
            .into_response();
    }
    let actor = match given {
        Some(k) if state.is_admin_key(&k) => {
            Some(Actor::administrator(payvy_store::DEFAULT_ORG, "admin"))
        }
        Some(k) => match state.store.actor_for_key_hash(&hash_key(&k)).await {
            Ok(found) => found.map(|(org_id, key_id, name, kind)| Actor {
                org_id,
                name,
                kind,
                bootstrap: false,
                key_id: Some(key_id),
                connection_id: None,
                scopes: None,
                toolsets: None,
                sso_connection_id: None,
                suite_sub: None,
                portal: None,
                vendor_key_id: None,
                preview_vendor: None,
            }),
            Err(e) => {
                tracing::error!("api key lookup: {e:#}");
                return StatusCode::SERVICE_UNAVAILABLE.into_response();
            }
        },
        // The web app: a session cookie, on a call that carries the client
        // header (a cross-site form can't add one).
        None if req.headers().contains_key(auth::CLIENT_HEADER) => {
            match auth::signed_in(&state, req.headers()).await {
                Ok(s) => s.map(|s| {
                    let mut a = Actor::person(s.person.org_id, s.person.actor);
                    if let Some(cid) = s.sso_connection_id {
                        a = a.with_sso_connection(cid);
                    }
                    if let Some(sub) = s.suite_sub {
                        a = a.with_suite_sub(sub);
                    }
                    a
                }),
                Err(e) => {
                    tracing::error!("session lookup: {e:#}");
                    return StatusCode::SERVICE_UNAVAILABLE.into_response();
                }
            }
        }
        None => None,
    };
    match actor {
        Some(actor) => {
            if actor.kind == ActorKind::Person {
                match permissions::visible(&state, &actor).await {
                    Ok(commands) if !commands.is_empty() => {},
                    Ok(_) => return (StatusCode::FORBIDDEN, Json(json!({ "error": { "code": "forbidden", "message": "No company roles are assigned to this person" } }))).into_response(),
                    Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
                }
            }
            req.extensions_mut().insert(actor);
            next.run(req).await
        }
        None => (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": { "code": "unauthorized", "message": "missing or wrong API key" } })),
        )
            .into_response(),
    }
}

/// Constant-time comparison over fixed-size SHA-256 digests so neither secret
/// contents nor secret lengths leak via timing.
pub fn secret_eq(a: &str, b: &str) -> bool {
    let ha = Sha256::digest(a.as_bytes());
    let hb = Sha256::digest(b.as_bytes());
    ha.iter()
        .zip(hb.iter())
        .fold(0u8, |acc, (x, y)| acc | (x ^ y))
        == 0
}

/// The commands this caller may run: an agent doesn't see person-only ones.
async fn list_commands(
    State(state): State<AppState>,
    Extension(actor): Extension<Actor>,
) -> Result<Json<Value>, StatusCode> {
    let visible = permissions::visible(&state, &actor)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(Json(json!({ "commands": visible })))
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum ModeName {
    Preview,
    Commit,
}

#[derive(Deserialize)]
struct RunBody {
    #[serde(default = "empty_object")]
    input: Value,
    #[serde(default = "default_mode")]
    mode: ModeName,
    confirm_token: Option<String>,
}

fn empty_object() -> Value {
    json!({})
}

fn default_mode() -> ModeName {
    ModeName::Commit
}

async fn run_command(
    State(state): State<AppState>,
    Extension(actor): Extension<Actor>,
    Path(name): Path<String>,
    headers: axum::http::HeaderMap,
    Json(body): Json<RunBody>,
) -> Result<Json<Value>, CommandError> {
    let mode = match body.mode {
        ModeName::Preview => Mode::Preview,
        ModeName::Commit => Mode::Commit {
            confirm_token: body.confirm_token,
        },
    };
    // A person previewing a vendor's portal: the header carries the ticket
    // `vendor.portal_preview` gave them.
    let actor = commands::preview_actor(&state, actor, &name, &headers)?;
    commands::run(&state, &actor, &name, body.input, mode)
        .await
        .map(Json)
}

/// A document's file, from storage, for the web app's viewer: same-origin,
/// so the storage bucket needs no CORS. Only PDFs and images are stored
/// (`documents::check`); they're served inline with no sniffing, and a
/// sandbox in case a browser renders one as a page.
/// Bill documents are the company's business: a person needs a role with
/// company-wide access (a Vendor owner alone doesn't have one). "Not found"
/// rather than "forbidden", so ids can't be probed.
async fn company_reader(tx: &mut payvy_store::Tx, actor: &Actor) -> Result<(), CommandError> {
    if actor.kind == payvy_store::ActorKind::Person {
        let roles = permissions::roles(tx, actor).await?;
        if !payvy_domain::permissions::Permission::Read.allows(&roles) {
            return Err(CommandError::NotFound("document"));
        }
    }
    Ok(())
}

/// A file attached to a request or filed with a vendor. Whoever can read
/// that request (`request.get`) or vendor (`vendor.get`) can open it; the
/// commands decide, so the rule lives in one place. A W-9 or W-8 filed with
/// a vendor also needs a company-wide reader: it carries the full taxpayer
/// ID, which a vendor owner is not shown.
async fn vendor_document_file(
    State(state): State<AppState>,
    Extension(actor): Extension<Actor>,
    Path(id): Path<Uuid>,
) -> Result<Response, CommandError> {
    let storage = state
        .storage
        .as_deref()
        .ok_or(CommandError::NotConfigured("document storage"))?;
    let mut tx = state.store.begin(actor.org_id).await?;
    let doc = payvy_store::requests::get_vendor_document(&mut tx, id)
        .await?
        .ok_or(CommandError::NotFound("document"))?;
    let company_wide = company_reader(&mut tx, &actor).await.is_ok();
    tx.rollback().await.map_err(anyhow::Error::from)?;
    if doc.removed_at.is_some() {
        return Err(CommandError::NotFound("document"));
    }
    let readable = |name: &'static str, input: serde_json::Value| {
        let state = &state;
        let actor = &actor;
        async move {
            commands::run(
                state,
                actor,
                name,
                input,
                commands::Mode::Commit {
                    confirm_token: None,
                },
            )
            .await
            .is_ok()
        }
    };
    let ok = match (doc.request_id, doc.vendor_id) {
        (Some(r), _) if readable("request.get", serde_json::json!({ "request_id": r })).await => {
            true
        }
        (_, Some(_)) if commands::tax_form(&doc.kind) && !company_wide => false,
        (_, Some(v)) => readable("vendor.get", serde_json::json!({ "vendor_id": v })).await,
        _ => false,
    };
    if !ok {
        return Err(CommandError::NotFound("document"));
    }
    let bytes = storage.get(&doc.storage_key).await?;
    Ok((
        [
            (header::CONTENT_TYPE, doc.content_type),
            (header::CONTENT_DISPOSITION, "inline".to_owned()),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff".to_owned()),
            (header::CONTENT_SECURITY_POLICY, "sandbox".to_owned()),
            (header::CACHE_CONTROL, "private, max-age=3600".to_owned()),
        ],
        bytes,
    )
        .into_response())
}

#[derive(Deserialize)]
struct FileQuery {
    original: Option<String>,
}

async fn document_file(
    State(state): State<AppState>,
    Extension(actor): Extension<Actor>,
    Path(id): Path<Uuid>,
    axum::extract::Query(q): axum::extract::Query<FileQuery>,
) -> Result<Response, CommandError> {
    let storage = state
        .storage
        .as_deref()
        .ok_or(CommandError::NotConfigured("document storage"))?;
    let mut tx = state.store.begin(actor.org_id).await?;
    company_reader(&mut tx, &actor).await?;
    let doc = payvy_store::get_document(&mut tx, id)
        .await?
        .ok_or(CommandError::NotFound("document"))?;
    tx.rollback().await.map_err(anyhow::Error::from)?;
    // `?original=1`: the Word or Excel file a converted document came from,
    // under the same authorization as the PDF itself. A document with no
    // original is not found, like a missing one.
    let (key, content_type, disposition) = if matches!(q.original.as_deref(), Some("1" | "true")) {
        let (Some(kind), Some(sha)) = (
            doc.original_kind
                .as_deref()
                .and_then(payvy_domain::documents::OfficeKind::from_stored),
            doc.original_sha256.as_deref(),
        ) else {
            return Err(CommandError::NotFound("document"));
        };
        let filename = payvy_domain::documents::clean_filename(
            doc.original_filename.as_deref().unwrap_or("document"),
        );
        (
            payvy_domain::documents::original_storage_key(&actor.org_id.to_string(), sha, kind),
            kind.content_type().to_owned(),
            payvy_domain::documents::attachment_disposition(&filename),
        )
    } else {
        (
            doc.storage_key.clone(),
            doc.content_type.clone(),
            "inline".to_owned(),
        )
    };
    let bytes = storage.get(&key).await?;
    Ok((
        [
            (header::CONTENT_TYPE, content_type),
            (header::CONTENT_DISPOSITION, disposition),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff".to_owned()),
            (header::CONTENT_SECURITY_POLICY, "sandbox".to_owned()),
            (header::CACHE_CONTROL, "private, max-age=3600".to_owned()),
        ],
        bytes,
    )
        .into_response())
}

#[derive(Deserialize)]
struct CoverQuery {
    page: Option<u32>,
}

/// A small image of one page (the first by default), for document lists.
/// An image document is its own cover.
async fn document_cover(
    State(state): State<AppState>,
    Extension(actor): Extension<Actor>,
    Path(id): Path<Uuid>,
    axum::extract::Query(q): axum::extract::Query<CoverQuery>,
) -> Result<Response, CommandError> {
    let storage = state
        .storage
        .as_deref()
        .ok_or(CommandError::NotConfigured("document storage"))?;
    let mut tx = state.store.begin(actor.org_id).await?;
    company_reader(&mut tx, &actor).await?;
    let doc = payvy_store::get_document(&mut tx, id)
        .await?
        .ok_or(CommandError::NotFound("document"))?;
    tx.rollback().await.map_err(anyhow::Error::from)?;
    let bytes = storage.get(&doc.storage_key).await?;
    let (content_type, body) = if doc.content_type == "application/pdf" {
        let page = q.page.unwrap_or(1).max(1);
        let png = source_text::cover(&bytes, page)
            .await
            .ok_or(CommandError::NotFound("page"))?;
        ("image/png".to_owned(), png)
    } else {
        (doc.content_type, bytes.to_vec())
    };
    Ok((
        [
            (header::CONTENT_TYPE, content_type),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff".to_owned()),
            (header::CONTENT_SECURITY_POLICY, "sandbox".to_owned()),
            // The file never changes; the page asked for is in the URL.
            (header::CACHE_CONTROL, "private, max-age=86400".to_owned()),
        ],
        body,
    )
        .into_response())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NachaDownloadBody {
    ticket: String,
}

/// Redeems a single-use, 60-second download ticket issued by
/// `nacha.batch_download` and streams the decrypted `.ach` file.
///
/// The ticket arrives in the JSON POST body (never in the URL or query string).
/// Requires a person caller whose current Postgres `actor_roles` grant
/// `Permission::Pay`, consumes the ticket atomically for `(org_id, actor)`,
/// verifies SHA-256 integrity, and writes zero business events.
async fn nacha_batch_download(
    State(state): State<AppState>,
    Extension(actor): Extension<Actor>,
    Json(body): Json<NachaDownloadBody>,
) -> Result<Response, CommandError> {
    if actor.kind != ActorKind::Person {
        return Err(CommandError::PersonOnly("nacha.batch_download"));
    }
    let vault = state
        .nacha_vault
        .as_deref()
        .ok_or(CommandError::NotConfigured(
            "NACHA batch export requires PAYVY_NACHA_KEY to be configured on this server",
        ))?;
    let ticket = body.ticket.trim();
    if ticket.is_empty() {
        return Err(CommandError::Forbidden(
            "download ticket is invalid, expired, or already used".into(),
        ));
    }
    let now = (state.clock)();
    let token_hash = hash_key(ticket);

    let mut tx = state.store.begin(actor.org_id).await?;
    let roles = permissions::roles(&mut tx, &actor).await?;
    if !payvy_domain::permissions::Permission::Pay.allows(&roles) {
        return Err(CommandError::Forbidden(
            "nacha.batch_download requires the Payment releaser or Admin role".into(),
        ));
    }
    let Some(batch_id) = payvy_store::nacha::consume_download_ticket(
        &mut tx,
        actor.org_id,
        &token_hash,
        &actor.name,
        now,
    )
    .await?
    else {
        return Err(CommandError::Forbidden(
            "download ticket is invalid, expired, or already used".into(),
        ));
    };
    let batch = payvy_store::nacha::read_batch(&mut tx, batch_id)
        .await?
        .ok_or(CommandError::NotFound("nacha batch"))?;
    let sealed = batch.file_sealed.as_deref().ok_or_else(|| {
        CommandError::Conflict(
            "this NACHA file was purged 14 days after the batch closed; its hash and totals remain on record"
                .into(),
        )
    })?;
    let plain = vault.open(
        actor.org_id,
        &commands::nacha_batch_file_purpose(batch.id),
        sealed,
    )?;
    let actual_sha = hex::encode(Sha256::digest(&plain));
    if actual_sha != batch.sha256 {
        return Err(CommandError::Internal(anyhow::anyhow!(
            "NACHA batch {} failed SHA-256 integrity check on download",
            batch.id
        )));
    }
    tx.commit().await.map_err(anyhow::Error::from)?;

    let safe_name: String = batch
        .filename
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_' || *c == '.')
        .collect();
    let disposition = format!(
        "attachment; filename=\"{}\"",
        if safe_name.is_empty() {
            "payvy-ach.ach"
        } else {
            &safe_name
        }
    );
    Ok((
        [
            (
                header::CONTENT_TYPE,
                "text/plain; charset=us-ascii".to_owned(),
            ),
            (header::CONTENT_DISPOSITION, disposition),
            (header::CACHE_CONTROL, "no-store".to_owned()),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff".to_owned()),
        ],
        plain,
    )
        .into_response())
}

impl IntoResponse for CommandError {
    fn into_response(self) -> Response {
        let message = match &self {
            CommandError::Internal(e) => {
                tracing::error!("{e:#}");
                "internal error".to_owned()
            }
            other => other.to_string(),
        };
        (
            self.status(),
            Json(json!({ "error": { "code": self.code(), "message": message } })),
        )
            .into_response()
    }
}

pub mod ramp;

pub mod ramp_worker;

#[cfg(test)]
mod outbound_ip_tests {
    use super::parse_outbound_ips;

    #[test]
    fn one_or_several_addresses_without_repeats() {
        let ips = parse_outbound_ips(" 203.0.113.7, 2001:db8::1 ,203.0.113.7,").unwrap();
        let shown: Vec<String> = ips.iter().map(ToString::to_string).collect();
        assert_eq!(shown, ["203.0.113.7", "2001:db8::1"]);
        assert!(parse_outbound_ips("").unwrap().is_empty());
    }

    #[test]
    fn refuses_what_a_bank_could_never_see() {
        for bad in [
            "dev.payvy.com",
            "203.0.113.7/32",
            "127.0.0.1",
            "0.0.0.0",
            "::1",
        ] {
            assert!(parse_outbound_ips(bad).is_err(), "{bad} was accepted");
        }
    }
}

#[cfg(test)]
mod debug_hook_tests {
    /// The tick route exists exactly when this build registers debug
    /// hooks; the router adds it under the same `cfg!`, so a release
    /// build (this test compiled out of the assertion's meaning there)
    /// never serves it.
    #[test]
    fn debug_hooks_follow_the_build_profile() {
        assert_eq!(super::debug_hooks_registered(), cfg!(debug_assertions));
    }
}
