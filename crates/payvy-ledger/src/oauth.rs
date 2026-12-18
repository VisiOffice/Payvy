//! Provider-neutral OAuth 2.0 contract for accounting ledgers (QuickBooks Online,
//! Xero, etc.). Tokens deliberately do not implement `Debug` or `Serialize` so
//! credentials cannot leak into logs, events, or command results.

use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use base64::Engine as _;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::Provider;

pub type OAuthCall<'a, T> = Pin<Box<dyn Future<Output = Result<T, OAuthError>> + Send + 'a>>;

/// Raw OAuth 2.0 tokens returned by an exchange or refresh. Intentionally
/// omits `Debug` and `Serialize` so tokens are only ever sealed immediately.
#[derive(Clone)]
pub struct OAuthTokens {
    pub access_token: String,
    pub expires_in: u64,
    pub refresh_token: Option<String>,
    pub refresh_token_expires_in: Option<u64>,
    pub scope: Option<String>,
}

/// Non-secret company/tenant discovered from an OAuth grant so an Admin can
/// pick which set of books to activate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoveredEntity {
    pub entity_id: String,
    pub entity_name: String,
    /// ISO 4217 home currency of the books (e.g. "USD", "CAD", "GBP").
    pub currency: String,
}

/// Fixed safe error categories for OAuth exchanges, refreshes, and probes.
/// Raw provider response bodies are never carried here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OAuthError {
    /// Code or refresh token was rejected, expired, or revoked (`invalid_grant`).
    InvalidGrant,
    /// Access token rejected (401).
    Unauthorized,
    /// Provider rate-limited the call (429).
    RateLimited { retry_after_seconds: Option<u64> },
    /// Network timeout, 5xx, or unreachable provider.
    Unavailable,
    /// Provider returned an unreadable or incomplete payload.
    InvalidResponse,
    /// Server-side OAuth configuration is invalid or incomplete.
    InvalidConfig(&'static str),
}

impl std::fmt::Display for OAuthError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidGrant => {
                write!(
                    f,
                    "the ledger rejected the authorization; reconnect to restore access"
                )
            }
            Self::Unauthorized => {
                write!(
                    f,
                    "the ledger refused the access token; reconnect to restore access"
                )
            }
            Self::RateLimited { .. } => {
                write!(f, "the ledger asked Payvy to wait before trying again")
            }
            Self::Unavailable => write!(f, "the ledger could not be reached; try again shortly"),
            Self::InvalidResponse => {
                write!(
                    f,
                    "the ledger returned an unreadable authorization response"
                )
            }
            Self::InvalidConfig(msg) => write!(f, "{msg}"),
        }
    }
}

impl std::error::Error for OAuthError {}

/// Compute RFC 7636 `S256` PKCE code challenge: `BASE64URL-NOPAD(SHA256(verifier))`.
pub fn pkce_challenge(verifier: &str) -> String {
    let digest = Sha256::digest(verifier.as_bytes());
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(digest)
}

/// OAuth 2.0 client implemented by each OAuth-authenticated ledger provider
/// (QuickBooks Online, Xero, etc.).
pub trait LedgerOAuthProvider: Send + Sync {
    fn provider(&self) -> Provider;
    fn environment(&self) -> &'static str;
    fn client_id(&self) -> &str;
    fn redirect_uri(&self) -> &str;
    fn uses_pkce(&self) -> bool;

    fn authorize_url(
        &self,
        state: &str,
        pkce_challenge: Option<&str>,
    ) -> Result<String, OAuthError>;

    fn exchange_code<'a>(
        &'a self,
        code: &'a str,
        redirect_uri: &'a str,
        pkce_verifier: Option<&'a str>,
        realm_id: Option<&'a str>,
    ) -> OAuthCall<'a, (OAuthTokens, Vec<DiscoveredEntity>)>;

    fn refresh<'a>(&'a self, refresh_token: &'a str) -> OAuthCall<'a, OAuthTokens>;

    fn probe<'a>(
        &'a self,
        access_token: &'a str,
        entity_id: &'a str,
    ) -> OAuthCall<'a, DiscoveredEntity>;

    fn revoke<'a>(&'a self, refresh_token: &'a str) -> OAuthCall<'a, ()>;

    /// Construct a read/write [`crate::Ledger`] adapter authenticated with
    /// `access_token` for `entity_id` (e.g. QBO `realmId` or Xero `tenantId`).
    fn build_ledger(
        &self,
        _access_token: &str,
        _entity_id: &str,
    ) -> Result<Box<dyn crate::Ledger>, crate::LedgerError> {
        Err(crate::LedgerError::new(
            crate::Code::Unsupported,
            "this ledger adapter is not implemented yet",
        ))
    }
}

// ── In-memory fake for deterministic tests (no network) ─────────────────────

#[derive(Default)]
struct FakeInner {
    exchange_script: VecDeque<Result<(OAuthTokens, Vec<DiscoveredEntity>), OAuthError>>,
    refresh_script: VecDeque<Result<OAuthTokens, OAuthError>>,
    probe_script: VecDeque<Result<DiscoveredEntity, OAuthError>>,
    calls: Vec<String>,
    revoked: Vec<String>,
    refresh_delay_ms: u64,
    next_token: u64,
    entities: Vec<DiscoveredEntity>,
    rotate_refresh: bool,
}

/// In-memory [`LedgerOAuthProvider`] for tests: scripts exchanges, rotating or
/// preserved refresh tokens, probes, rate limits, and auth loss with zero HTTP.
#[derive(Clone)]
pub struct FakeLedgerOAuth {
    provider: Provider,
    environment: &'static str,
    client_id: String,
    redirect_uri: String,
    uses_pkce: bool,
    inner: Arc<Mutex<FakeInner>>,
}

impl FakeLedgerOAuth {
    pub fn new(
        provider: Provider,
        environment: &'static str,
        client_id: impl Into<String>,
        redirect_uri: impl Into<String>,
        uses_pkce: bool,
    ) -> Self {
        Self {
            provider,
            environment,
            client_id: client_id.into(),
            redirect_uri: redirect_uri.into(),
            uses_pkce,
            inner: Arc::new(Mutex::new(FakeInner {
                entities: vec![DiscoveredEntity {
                    entity_id: "realm-1".into(),
                    entity_name: "Acme Books LLC".into(),
                    currency: "USD".into(),
                }],
                rotate_refresh: true,
                ..Default::default()
            })),
        }
    }

    pub fn set_entities(&self, entities: Vec<DiscoveredEntity>) {
        self.inner.lock().expect("fake oauth").entities = entities;
    }

    pub fn set_rotate_refresh(&self, rotate: bool) {
        self.inner.lock().expect("fake oauth").rotate_refresh = rotate;
    }

    pub fn set_refresh_delay_ms(&self, ms: u64) {
        self.inner.lock().expect("fake oauth").refresh_delay_ms = ms;
    }

    pub fn script_exchange(&self, res: Result<(OAuthTokens, Vec<DiscoveredEntity>), OAuthError>) {
        self.inner
            .lock()
            .expect("fake oauth")
            .exchange_script
            .push_back(res);
    }

    pub fn script_refresh(&self, res: Result<OAuthTokens, OAuthError>) {
        self.inner
            .lock()
            .expect("fake oauth")
            .refresh_script
            .push_back(res);
    }

    pub fn script_probe(&self, res: Result<DiscoveredEntity, OAuthError>) {
        self.inner
            .lock()
            .expect("fake oauth")
            .probe_script
            .push_back(res);
    }

    pub fn calls(&self) -> Vec<String> {
        self.inner.lock().expect("fake oauth").calls.clone()
    }

    pub fn revoked(&self) -> Vec<String> {
        self.inner.lock().expect("fake oauth").revoked.clone()
    }
}

impl LedgerOAuthProvider for FakeLedgerOAuth {
    fn provider(&self) -> Provider {
        self.provider
    }

    fn environment(&self) -> &'static str {
        self.environment
    }

    fn client_id(&self) -> &str {
        &self.client_id
    }

    fn redirect_uri(&self) -> &str {
        &self.redirect_uri
    }

    fn uses_pkce(&self) -> bool {
        self.uses_pkce
    }

    fn authorize_url(
        &self,
        state: &str,
        pkce_challenge: Option<&str>,
    ) -> Result<String, OAuthError> {
        let mut url = format!(
            "https://oauth.{}.example/authorize?client_id={}&redirect_uri={}&state={}",
            self.provider.as_str(),
            self.client_id,
            self.redirect_uri,
            state,
        );
        if let Some(challenge) = pkce_challenge {
            url.push_str(&format!(
                "&code_challenge={challenge}&code_challenge_method=S256"
            ));
        }
        Ok(url)
    }

    fn exchange_code<'a>(
        &'a self,
        code: &'a str,
        _redirect_uri: &'a str,
        pkce_verifier: Option<&'a str>,
        realm_id: Option<&'a str>,
    ) -> OAuthCall<'a, (OAuthTokens, Vec<DiscoveredEntity>)> {
        Box::pin(async move {
            let mut inner = self.inner.lock().expect("fake oauth");
            inner.calls.push(format!(
                "exchange code={code} pkce={} realm={}",
                pkce_verifier.is_some(),
                realm_id.unwrap_or("")
            ));
            if let Some(scripted) = inner.exchange_script.pop_front() {
                return scripted;
            }
            inner.next_token += 1;
            let n = inner.next_token;
            let entities = match realm_id {
                Some(r) if !r.trim().is_empty() => vec![DiscoveredEntity {
                    entity_id: r.trim().into(),
                    entity_name: format!("Realm {r}"),
                    currency: inner
                        .entities
                        .first()
                        .map(|e| e.currency.clone())
                        .unwrap_or_else(|| "USD".into()),
                }],
                _ => inner.entities.clone(),
            };
            Ok((
                OAuthTokens {
                    access_token: format!("fake-access-{n}"),
                    expires_in: 3600,
                    refresh_token: Some(format!("fake-refresh-{n}")),
                    refresh_token_expires_in: Some(86_400 * 100),
                    scope: Some("accounting".into()),
                },
                entities,
            ))
        })
    }

    fn refresh<'a>(&'a self, refresh_token: &'a str) -> OAuthCall<'a, OAuthTokens> {
        Box::pin(async move {
            let delay = self.inner.lock().expect("fake oauth").refresh_delay_ms;
            if delay > 0 {
                tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
            }
            let mut inner = self.inner.lock().expect("fake oauth");
            inner.calls.push(format!("refresh {refresh_token}"));
            if let Some(scripted) = inner.refresh_script.pop_front() {
                return scripted;
            }
            inner.next_token += 1;
            let n = inner.next_token;
            let next_refresh = inner
                .rotate_refresh
                .then(|| format!("fake-refresh-rotated-{n}"));
            let next_refresh_expires = inner.rotate_refresh.then_some(86_400 * 100);
            Ok(OAuthTokens {
                access_token: format!("fake-access-refreshed-{n}"),
                expires_in: 3600,
                refresh_token: next_refresh,
                refresh_token_expires_in: next_refresh_expires,
                scope: Some("accounting".into()),
            })
        })
    }

    fn probe<'a>(
        &'a self,
        _access_token: &'a str,
        entity_id: &'a str,
    ) -> OAuthCall<'a, DiscoveredEntity> {
        Box::pin(async move {
            let mut inner = self.inner.lock().expect("fake oauth");
            inner.calls.push(format!("probe {entity_id}"));
            if let Some(scripted) = inner.probe_script.pop_front() {
                return scripted;
            }
            if let Some(found) = inner.entities.iter().find(|e| e.entity_id == entity_id) {
                return Ok(found.clone());
            }
            Ok(DiscoveredEntity {
                entity_id: entity_id.into(),
                entity_name: format!("Entity {entity_id}"),
                currency: "USD".into(),
            })
        })
    }

    fn revoke<'a>(&'a self, refresh_token: &'a str) -> OAuthCall<'a, ()> {
        Box::pin(async move {
            let mut inner = self.inner.lock().expect("fake oauth");
            inner.calls.push("revoke".into());
            inner.revoked.push(refresh_token.into());
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pkce_s256_matches_rfc_7636_test_vector() {
        // RFC 7636 Appendix B test vector.
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        assert_eq!(
            pkce_challenge(verifier),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
    }
}
