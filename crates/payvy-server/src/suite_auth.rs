//! Server-wide shared OIDC sign-in, company selection/creation for linked
//! directory organisations, membership re-checking, and OIDC Back-Channel
//! Logout 1.0.
//!
//! Separate from per-company SSO (`sso_auth.rs`):
//! - Own start (`/auth/suite/start`), callback (`/auth/suite/callback`), and
//!   back-channel logout (`/auth/suite/backchannel-logout`) routes and state.
//! - Reuses `oidc.rs` (auth code, PKCE S256, nonce, single-use state, exact
//!   issuer, RS256/ES256, `client_secret_basic`).
//! - Strictly requires `email_verified === true`.
//! - Never creates people on sign-in into a company; entering a linked company
//!   requires both current directory membership and a Payvy role there.
//! - Per-company subject binding `(org_id, issuer, person_id) <-> sub`: first
//!   sign-in binds by verified email only when exactly one active person in
//!   that company has it; a changed `sub` is refused until `suite.reset_person`.

use std::fmt;
use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::{Json, Router, routing::get, routing::post};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::Duration;
use payvy_domain::calendar::Tz;
use payvy_domain::directory::{
    DirectoryError, DirectoryOrganisation, DirectoryRole, EmailMatch, GrantState,
    app_enabled_in_claim, derive_grant_state, match_single_email,
};
use payvy_store::{self as store, SignedIn, suite as db};
use serde::Deserialize;
use serde_json::json;
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::commands::people::{
    EmailBindOutcome, PendingSeatAdd, PriorSeatAttempt, apply_pending_grant_in_tx,
    bind_person_by_verified_email_in_tx, execute_post_commit_seat, pending_seat_for_person_in_tx,
    remove_person_in_cx, suspend_unbound_person_in_cx,
};
use crate::commands::{self, CommandError};
use crate::directory::{FetchMembersOutcome, fetch_all_members};
use crate::secrets::Sealer;
use crate::{Actor, AppState, auth, hash_key, oidc, permissions};

pub const BIND_COOKIE: &str = "payvy_suite_bind";
pub const DEFAULT_APPS_CLAIM: &str = "apps";
pub const DEFAULT_APP_KEY: &str = "payvy";
pub const DEFAULT_END_SESSION_REDIRECT_PARAM: &str = "post_logout_redirect_uri";
const ATTEMPT_MINUTES: i64 = 10;
const CHOICE_MINUTES: i64 = 10;
/// Shared sign-in browser session lifetime (24 hours; ended immediately on
/// back-channel logout, membership webhook, or failed membership re-check).
pub const SUITE_SESSION_HOURS: i64 = 24;
const LOGOUT_MAX_BODY_BYTES: usize = 16 * 1024;

/// Server-wide shared OIDC sign-in configuration.
pub struct SuiteConfig {
    pub issuer: String,
    pub client_id: String,
    pub client_secret: Arc<str>,
    pub apps_claim: String,
    pub app_key: String,
    pub end_session_url: Option<String>,
    pub end_session_redirect_param: String,
    pub apps_url: Option<String>,
    sealer: Sealer,
}

impl fmt::Debug for SuiteConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SuiteConfig")
            .field("issuer", &self.issuer)
            .field("client_id", &self.client_id)
            .field("client_secret", &"<redacted>")
            .field("apps_claim", &self.apps_claim)
            .field("app_key", &self.app_key)
            .field("end_session_url", &self.end_session_url)
            .field(
                "end_session_redirect_param",
                &self.end_session_redirect_param,
            )
            .field("apps_url", &self.apps_url)
            .finish()
    }
}

impl SuiteConfig {
    pub fn new(
        issuer: &str,
        client_id: &str,
        client_secret: &str,
        apps_claim: Option<&str>,
        app_key: Option<&str>,
    ) -> anyhow::Result<Self> {
        Self::with_urls(
            issuer,
            client_id,
            client_secret,
            apps_claim,
            app_key,
            None,
            None,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn with_urls(
        issuer: &str,
        client_id: &str,
        client_secret: &str,
        apps_claim: Option<&str>,
        app_key: Option<&str>,
        end_session_url: Option<&str>,
        end_session_redirect_param: Option<&str>,
        apps_url: Option<&str>,
    ) -> anyhow::Result<Self> {
        let issuer = issuer.trim().trim_end_matches('/').to_owned();
        oidc::validate_endpoint_url(&issuer, cfg!(debug_assertions))
            .map_err(|e| anyhow::anyhow!("invalid PAYVY_SUITE_ISSUER: {e}"))?;
        let client_id = client_id.trim().to_owned();
        anyhow::ensure!(
            !client_id.is_empty() && !client_id.chars().any(char::is_control),
            "PAYVY_SUITE_CLIENT_ID must not be empty"
        );
        anyhow::ensure!(
            !client_secret.is_empty()
                && !client_secret.contains('\0')
                && !client_secret.contains('\r')
                && !client_secret.contains('\n'),
            "PAYVY_SUITE_CLIENT_SECRET must not be empty or contain line breaks"
        );
        let apps_claim = apps_claim
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(DEFAULT_APPS_CLAIM)
            .to_owned();
        let app_key = app_key
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(DEFAULT_APP_KEY)
            .to_owned();
        let end_session_url = match end_session_url.map(str::trim).filter(|s| !s.is_empty()) {
            Some(u) => {
                oidc::validate_endpoint_url(u, cfg!(debug_assertions))
                    .map_err(|e| anyhow::anyhow!("invalid PAYVY_SUITE_END_SESSION_URL: {e}"))?;
                Some(u.to_owned())
            }
            None => None,
        };
        let end_session_redirect_param = end_session_redirect_param
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(DEFAULT_END_SESSION_REDIRECT_PARAM)
            .to_owned();
        anyhow::ensure!(
            end_session_redirect_param
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'),
            "PAYVY_SUITE_END_SESSION_REDIRECT_PARAM must contain only ASCII letters, digits, '_' or '-'"
        );
        let apps_url = match apps_url.map(str::trim).filter(|s| !s.is_empty()) {
            Some(u) => {
                oidc::validate_endpoint_url(u, cfg!(debug_assertions))
                    .map_err(|e| anyhow::anyhow!("invalid PAYVY_SUITE_APPS_URL: {e}"))?;
                Some(u.to_owned())
            }
            None => None,
        };
        let mut h = Sha256::new();
        h.update(b"payvy-suite-pkce:");
        h.update(client_secret.as_bytes());
        let key_hex = hex::encode(h.finalize());
        let sealer = Sealer::from_hex(&key_hex)?;
        Ok(Self {
            issuer,
            client_id,
            client_secret: client_secret.into(),
            apps_claim,
            app_key,
            end_session_url,
            end_session_redirect_param,
            apps_url,
            sealer,
        })
    }

    pub fn redirect_uri(&self, public_url: &str) -> String {
        format!("{}/auth/suite/callback", public_url.trim_end_matches('/'))
    }

    /// Upstream RP-Initiated Logout URL to redirect the browser to after ending
    /// the local Payvy session.
    ///
    /// Uses `PAYVY_SUITE_END_SESSION_URL` when explicitly configured, or else
    /// the OIDC discovery `end_session_endpoint`. Returns `None` when neither
    /// is configured or advertised (no private path is guessed). Uses standard
    /// OIDC RP-Initiated Logout parameters (`client_id` and
    /// `post_logout_redirect_uri`, unless the redirect parameter name is
    /// overridden via `PAYVY_SUITE_END_SESSION_REDIRECT_PARAM`).
    pub fn upstream_signout_url(
        &self,
        public_url: &str,
        discovery_end_session: Option<&str>,
    ) -> Option<String> {
        let base = self.end_session_url.as_deref().or(discovery_end_session)?;
        let return_to = format!("{}/", public_url.trim_end_matches('/'));
        if let Ok(mut u) = reqwest::Url::parse(base) {
            u.query_pairs_mut()
                .append_pair("client_id", &self.client_id)
                .append_pair(&self.end_session_redirect_param, &return_to);
            Some(u.into())
        } else {
            None
        }
    }

    /// Optional upstream page where an organisation owner can enable this
    /// application (`PAYVY_SUITE_APPS_URL`). `None` when unconfigured.
    pub fn apps_admin_url(&self) -> Option<&str> {
        self.apps_url.as_deref()
    }

    pub(crate) fn seal_pkce(&self, state_hash: &str, verifier: &str) -> anyhow::Result<Vec<u8>> {
        self.sealer
            .seal(Uuid::nil(), &format!("suite-pkce:{state_hash}"), verifier)
    }

    pub(crate) fn open_pkce(&self, state_hash: &str, sealed: &[u8]) -> anyhow::Result<String> {
        self.sealer
            .open(Uuid::nil(), &format!("suite-pkce:{state_hash}"), sealed)
    }
}

pub fn issuer_sub_hash(issuer: &str, sub: &str) -> String {
    hash_key(&format!("{issuer}\0sub:{sub}"))
}

pub fn issuer_sid_hash(issuer: &str, sid: &str) -> String {
    hash_key(&format!("{issuer}\0sid:{sid}"))
}

pub fn issuer_jti_hash(issuer: &str, jti: &str) -> String {
    hash_key(&format!("{issuer}\0jti:{jti}"))
}

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/auth/suite/config", get(config))
        .route("/auth/suite/start", get(start))
        .route("/auth/suite/callback", get(callback))
        .route("/auth/suite/choice-info", post(choice_info))
        .route("/auth/suite/choose", post(choose))
        .route("/auth/suite/create-company", post(create_company_route))
        .route(
            "/auth/suite/backchannel-logout",
            post(backchannel_logout).layer(DefaultBodyLimit::max(LOGOUT_MAX_BODY_BYTES)),
        )
}

fn random_pkce_verifier() -> anyhow::Result<String> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|e| anyhow::anyhow!("no randomness: {e}"))?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

fn bind_cookie_value(headers: &HeaderMap) -> Option<String> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|c| c.trim().split_once('='))
        .find(|(k, _)| *k == BIND_COOKIE)
        .map(|(_, v)| v.to_owned())
}

fn clear_bind_cookie(secure: bool) -> HeaderValue {
    let s = format!(
        "{BIND_COOKIE}=; Path=/auth/suite/callback; HttpOnly; SameSite=Lax; Max-Age=0{}",
        if secure { "; Secure" } else { "" }
    );
    HeaderValue::from_str(&s).expect("cookie is ASCII")
}

fn session_cookie_header(token: &str, max_age_secs: i64, secure: bool) -> HeaderValue {
    let s = format!(
        "{}={token}; Path=/; HttpOnly; SameSite=Lax; Max-Age={max_age_secs}{}",
        auth::COOKIE,
        if secure { "; Secure" } else { "" }
    );
    HeaderValue::from_str(&s).expect("cookie is ASCII")
}

fn failure_redirect(reason: &str, secure: bool) -> Response {
    let mut res = (
        StatusCode::FOUND,
        [
            (header::LOCATION, format!("/sign-in?suite_error={reason}")),
            (header::CACHE_CONTROL, "no-store".to_owned()),
        ],
    )
        .into_response();
    res.headers_mut()
        .append(header::SET_COOKIE, clear_bind_cookie(secure));
    res
}

fn json_error(status: StatusCode, code: &str, message: &str) -> Response {
    (
        status,
        [(header::CACHE_CONTROL, "no-store")],
        Json(json!({ "error": { "code": code, "message": message } })),
    )
        .into_response()
}

// ── Membership re-check with 5-minute cache & automatic revocation ──────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MembershipCheckError {
    NotMember,
    AppNotEnabled,
    Unavailable,
}

/// Checks whether `sub` is currently a member of `directory_org_id` with this
/// application enabled (cached for ~5 minutes).
///
/// - Only an explicit `NotMember` (403 `not_a_member`) revokes that person's
///   sessions, person API keys, and MCP agent connections in `org_id` in one
///   transaction (reusing `remove_person_in_cx`).
/// - A per-person `AppNotEnabled` (or `app_enabled == false`) refuses ONLY
///   this sign-in; company-wide revocation happens exclusively on a signed
///   `app.disabled` webhook or reconciliation's organisation-level read.
/// - Any bare 404, outage, or unexpected response (`Unavailable`) removes NO ONE.
pub async fn check_and_enforce_membership(
    state: &AppState,
    org_id: Uuid,
    directory_org_id: Uuid,
    sub: &str,
) -> Result<DirectoryOrganisation, MembershipCheckError> {
    check_and_enforce_membership_with_email(state, org_id, directory_org_id, sub, None).await
}

/// Same as [`check_and_enforce_membership`], also matching an unbound active
/// person by verified email on `NotMember` (suspending rather than deleting,
/// respecting Vendor owner-only and last-Admin protection).
async fn check_and_enforce_membership_with_email(
    state: &AppState,
    org_id: Uuid,
    directory_org_id: Uuid,
    sub: &str,
    verified_email: Option<&str>,
) -> Result<DirectoryOrganisation, MembershipCheckError> {
    let (Some(suite), Some(dir)) = (state.suite.as_deref(), state.directory.as_deref()) else {
        return Err(MembershipCheckError::Unavailable);
    };
    let now = (state.clock)();
    if let Some(cached) = state.membership_cache.get(org_id, sub, now) {
        if cached.app_enabled {
            return Ok(cached);
        }
        state.membership_cache.invalidate_person(org_id, sub);
    }

    match dir.check_membership(sub, directory_org_id).await {
        Ok(dir_org) if dir_org.app_enabled => {
            state
                .membership_cache
                .put(org_id, sub, dir_org.clone(), now);
            Ok(dir_org)
        }
        Ok(_) | Err(DirectoryError::AppNotEnabled) => {
            // Per-person sign-in check only refuses this sign-in and never
            // revokes other people's access in the company.
            state.membership_cache.invalidate_person(org_id, sub);
            Err(MembershipCheckError::AppNotEnabled)
        }
        Err(DirectoryError::NotMember) => {
            state.membership_cache.invalidate_person(org_id, sub);
            if let Ok(mut tx) = state.store.begin(org_id).await {
                if let Ok(Some(person)) =
                    db::active_person_by_subject(&mut tx, org_id, &suite.issuer, sub).await
                {
                    let sys_actor = Actor::agent(org_id, "system:directory");
                    if let Ok(mut cx) =
                        commands::system_cx(state, tx, org_id, &sys_actor, now).await
                    {
                        let _ = remove_person_in_cx(
                            &mut cx,
                            &person.actor,
                            "system:directory",
                            Some("directory_not_a_member"),
                        )
                        .await;
                        let _ = cx.tx.commit().await;
                    }
                } else if let Some(email) = verified_email
                    .map(|e| e.trim().to_ascii_lowercase())
                    .filter(|e| !e.is_empty())
                {
                    let candidates = store::people_by_email_in_org(&mut tx, org_id, &email)
                        .await
                        .unwrap_or_default();
                    let mut unbound = Vec::new();
                    for c in candidates {
                        if matches!(
                            db::subject_for_person(&mut tx, org_id, &suite.issuer, c.id).await,
                            Ok(None)
                        ) {
                            unbound.push(c);
                        }
                    }
                    if unbound.is_empty() {
                        let _ = tx.rollback().await;
                    } else {
                        let sys_actor = Actor::agent(org_id, "system:directory");
                        if let Ok(mut cx) =
                            commands::system_cx(state, tx, org_id, &sys_actor, now).await
                        {
                            for p in unbound {
                                let _ = suspend_unbound_person_in_cx(
                                    &mut cx,
                                    &p.actor,
                                    "system:directory",
                                    "directory_not_a_member",
                                )
                                .await;
                            }
                            let _ = cx.tx.commit().await;
                        }
                    }
                } else {
                    let _ = tx.rollback().await;
                }
            }
            Err(MembershipCheckError::NotMember)
        }
        Err(_) => {
            // Directory outage, bare 404, or unexpected response: remove NO ONE.
            Err(MembershipCheckError::Unavailable)
        }
    }
}

/// Evaluates whether a verified `(issuer, sub, email)` may enter `org_id`.
enum EntryCheck {
    Allowed,
    SubjectChanged,
    NotEligible,
}

async fn preview_company_entry(
    state: &AppState,
    org_id: Uuid,
    issuer: &str,
    sub: &str,
    email: &str,
) -> anyhow::Result<EntryCheck> {
    let now = (state.clock)();
    let mut tx = state.store.begin(org_id).await?;
    let people = store::people_by_email_in_org(&mut tx, org_id, email).await?;
    let person = match match_single_email(people, email, |p| &p.email) {
        EmailMatch::Matched(p) => p,
        EmailMatch::NotFound => {
            // Check whether a single live, unexpired pending grant covers this
            // verified email in this linked company.
            let link = db::get_link(&mut tx).await?;
            let allowed = if let Some(link) = link.filter(|l| l.issuer == issuer) {
                let open = db::list_open_role_grants_for_email(&mut tx, org_id, email).await?;
                let live_count = open
                    .into_iter()
                    .filter(|g| {
                        g.directory_organisation_id == link.directory_organisation_id
                            && g.issuer == issuer
                            && derive_grant_state(g.granted_at, g.cancelled_at, g.applied_at, now)
                                == GrantState::Pending
                    })
                    .count();
                live_count == 1
                    && db::active_person_by_subject(&mut tx, org_id, issuer, sub)
                        .await?
                        .is_none()
            } else {
                false
            };
            tx.rollback().await?;
            return Ok(if allowed {
                EntryCheck::Allowed
            } else {
                EntryCheck::NotEligible
            });
        }
        EmailMatch::Ambiguous => {
            tx.rollback().await?;
            return Ok(EntryCheck::NotEligible);
        }
    };
    let roles = store::actor_roles(&mut tx, org_id, &person.actor).await?;
    if roles.is_empty() {
        tx.rollback().await?;
        return Ok(EntryCheck::NotEligible);
    }
    let subj = db::preview_subject_check(&mut tx, org_id, issuer, person.id, sub).await?;
    tx.rollback().await?;
    Ok(match subj {
        db::SubjectCheck::Matched | db::SubjectCheck::Bound => EntryCheck::Allowed,
        db::SubjectCheck::Conflict => EntryCheck::SubjectChanged,
    })
}

/// Finalizes shared sign-in into `org_id` in one RLS-scoped transaction:
/// verifies exact single-email match (or, when `allow_grant_apply` is true,
/// applies a single live pending grant for the verified email), active Payvy
/// role, binds `(org_id, issuer, person_id) <-> sub`, inserts the `suite`
/// session + logout routing row, and emits `suite.signed_in`. Any paid seat
/// addition (from a newly applied grant or an open `seat_pending` marker from
/// `person.set_roles`) runs after commit with zero database locks held.
#[allow(clippy::too_many_arguments)]
async fn complete_company_sign_in(
    state: &AppState,
    org_id: Uuid,
    issuer: &str,
    sub: &str,
    sid: Option<&str>,
    email: &str,
    display_name: Option<&str>,
    session_token: &str,
    allow_grant_apply: bool,
) -> anyhow::Result<Result<SignedIn, &'static str>> {
    let now = (state.clock)();
    let expires_at = now + Duration::hours(SUITE_SESSION_HOURS);
    let session_hash = hash_key(session_token);
    let sub_hash = issuer_sub_hash(issuer, sub);
    let sid_hash = sid.map(|s| issuer_sid_hash(issuer, s));

    let mut tx = state.store.begin(org_id).await?;
    let Some(org) = store::organization(&mut tx, org_id).await? else {
        tx.rollback().await?;
        return Ok(Err("account"));
    };
    let mut pending_seat: Option<PendingSeatAdd> = None;
    let person = match bind_person_by_verified_email_in_tx(
        &mut tx, org_id, issuer, email, true, sub, false, false, now,
    )
    .await?
    {
        EmailBindOutcome::Bound {
            person,
            roles,
            newly_bound,
            restored_suspension,
        } => {
            if restored_suspension {
                store::append_event(
                    &mut tx,
                    org_id,
                    "person.directory_restored",
                    Some(person.id),
                    "system:directory",
                    &json!({
                        "actor": person.actor,
                        "person_id": person.id,
                        "email": person.email,
                    }),
                    now,
                )
                .await?;
            }
            if newly_bound
                && let Some(link) = db::get_link(&mut tx)
                    .await?
                    .filter(|l| l.issuer == issuer && l.enforced())
            {
                pending_seat = pending_seat_for_person_in_tx(
                    &mut tx,
                    org_id,
                    link.directory_organisation_id,
                    &person,
                    &roles,
                    sub,
                    "system:directory",
                )
                .await?;
            }
            person
        }
        EmailBindOutcome::NotFound => {
            if !allow_grant_apply {
                tx.rollback().await?;
                return Ok(Err("account"));
            }
            db::lock_suite(&mut tx, org_id).await?;
            store::lock_roles(&mut tx, org_id).await?;
            store::lock_people(&mut tx, org_id).await?;
            let Some(link) = db::get_link_for_update(&mut tx)
                .await?
                .filter(|l| l.issuer == issuer && l.enforced())
            else {
                tx.rollback().await?;
                return Ok(Err("account"));
            };
            match apply_pending_grant_in_tx(
                &mut tx,
                org_id,
                link.directory_organisation_id,
                issuer,
                email,
                sub,
                display_name,
                "system:directory",
                now,
            )
            .await?
            {
                Some(applied) => {
                    pending_seat = applied.pending_seat;
                    if applied.roles.is_empty() {
                        tx.rollback().await?;
                        return Ok(Err("account"));
                    }
                    applied.person
                }
                None => {
                    tx.rollback().await?;
                    return Ok(Err("account"));
                }
            }
        }
        EmailBindOutcome::Refused => {
            tx.rollback().await?;
            return Ok(Err("account"));
        }
    };
    db::insert_suite_session_tx(
        &mut tx,
        &session_hash,
        person.id,
        sub,
        sid,
        &sub_hash,
        sid_hash.as_deref(),
        now,
        expires_at,
    )
    .await?;
    store::append_event(
        &mut tx,
        org_id,
        "suite.signed_in",
        Some(person.id),
        &person.actor,
        &json!({ "actor": person.actor, "issuer": issuer }),
        now,
    )
    .await?;
    tx.commit().await?;
    if let Some(seat) = pending_seat {
        let _ = execute_post_commit_seat(state, seat, PriorSeatAttempt::Fresh).await;
    }
    Ok(Ok(SignedIn {
        person,
        org_name: org.name,
        auth_method: "suite".to_owned(),
        sso_connection_id: None,
        suite_sub: Some(sub.to_owned()),
        suite_sid: sid.map(str::to_owned),
    }))
}

/// Switches an active `suite` browser session to another linked company that
/// this person belongs to (re-checking directory membership, Payvy role, and
/// per-company subject binding). Before applying any pending grant on switch,
/// re-confirms `current.person.email` against the directory member list for
/// `sub` outside any database transaction.
pub async fn switch_suite_company(
    state: &AppState,
    current_session_hash: &str,
    current: &SignedIn,
    target_org_id: Uuid,
    new_session_token: &str,
) -> anyhow::Result<Result<SignedIn, &'static str>> {
    let (Some(suite), Some(dir)) = (state.suite.as_deref(), state.directory.as_deref()) else {
        return Ok(Err("not_configured"));
    };
    let Some(sub) = current.suite_sub.as_deref() else {
        return Ok(Err("not_member"));
    };
    let Some(route) = state.store.suite_route_for_org(target_org_id).await? else {
        return Ok(Err("not_member"));
    };
    if route.issuer != suite.issuer {
        return Ok(Err("not_member"));
    }
    match check_and_enforce_membership_with_email(
        state,
        target_org_id,
        route.directory_organisation_id,
        sub,
        Some(&current.person.email),
    )
    .await
    {
        Ok(_) => {}
        Err(MembershipCheckError::NotMember) => return Ok(Err("not_member")),
        Err(MembershipCheckError::AppNotEnabled) => return Ok(Err("app_not_enabled")),
        Err(MembershipCheckError::Unavailable) => return Ok(Err("directory_unavailable")),
    }

    // Check in a short read-only transaction (rolled back before any outbound
    // HTTP) whether entering `target_org_id` would need to apply a pending
    // grant for `current.person.email`.
    let now = (state.clock)();
    let stored_email = current.person.email.trim().to_ascii_lowercase();
    let needs_grant_email_confirmation = {
        let mut tx = state.store.begin(target_org_id).await?;
        let existing_people =
            store::people_by_email_in_org(&mut tx, target_org_id, &stored_email).await?;
        let has_live_grant = if existing_people.is_empty() {
            let open =
                db::list_open_role_grants_for_email(&mut tx, target_org_id, &stored_email).await?;
            open.into_iter().any(|g| {
                g.directory_organisation_id == route.directory_organisation_id
                    && g.issuer == suite.issuer
                    && derive_grant_state(g.granted_at, g.cancelled_at, g.applied_at, now)
                        == GrantState::Pending
            })
        } else {
            false
        };
        tx.rollback().await?;
        has_live_grant
    };

    let allow_grant_apply = if needs_grant_email_confirmation {
        match fetch_all_members(dir, route.directory_organisation_id).await {
            FetchMembersOutcome::Members(members) => {
                let sub_matches = members
                    .iter()
                    .find(|m| m.sub == sub)
                    .is_some_and(|m| m.email.trim().to_ascii_lowercase() == stored_email);
                sub_matches
                    && matches!(
                        match_single_email(members, &stored_email, |m| &m.email),
                        EmailMatch::Matched(_)
                    )
            }
            FetchMembersOutcome::AppNotEnabled => return Ok(Err("app_not_enabled")),
            FetchMembersOutcome::PagingError(_) | FetchMembersOutcome::DirectoryError(_) => {
                return Ok(Err("directory_unavailable"));
            }
        }
    } else {
        false
    };

    match complete_company_sign_in(
        state,
        target_org_id,
        &suite.issuer,
        sub,
        current.suite_sid.as_deref(),
        &current.person.email,
        Some(&current.person.name),
        new_session_token,
        allow_grant_apply,
    )
    .await?
    {
        Ok(signed) => {
            let _ = state
                .store
                .end_session(current_session_hash, (state.clock)())
                .await;
            Ok(Ok(signed))
        }
        Err(_) => Ok(Err("not_member")),
    }
}

/// Lists the linked Payvy companies a `suite`-authenticated person can switch to.
pub async fn companies_for_suite_session(
    state: &AppState,
    signed: &SignedIn,
) -> anyhow::Result<Vec<store::Company>> {
    let (Some(suite), Some(dir)) = (state.suite.as_deref(), state.directory.as_deref()) else {
        return Ok(Vec::new());
    };
    let Some(sub) = signed.suite_sub.as_deref() else {
        return Ok(Vec::new());
    };
    let Ok(dir_orgs) = dir.list_organisations(sub).await else {
        return Ok(Vec::new());
    };
    let enabled_ids: Vec<Uuid> = dir_orgs
        .iter()
        .filter(|o| o.app_enabled)
        .map(|o| o.organisation_id)
        .collect();
    let routes = state
        .store
        .suite_routes_for_directory_orgs(&suite.issuer, &enabled_ids)
        .await?;
    let mut companies = Vec::new();
    for route in routes {
        if let Ok(EntryCheck::Allowed) = preview_company_entry(
            state,
            route.org_id,
            &suite.issuer,
            sub,
            &signed.person.email,
        )
        .await
            && let Ok(mut tx) = state.store.begin(route.org_id).await
        {
            if let Ok(Some(org)) = store::organization(&mut tx, route.org_id).await {
                companies.push(store::Company {
                    id: org.id,
                    name: org.name,
                });
            }
            let _ = tx.rollback().await;
        }
    }
    companies.sort_by_key(|a| a.name.to_lowercase());
    Ok(companies)
}

// ── Shared new-company-from-organisation helper ─────────────────────────────

pub fn derive_owner_actor(email: &str) -> String {
    let local = email.split_once('@').map(|(l, _)| l).unwrap_or(email);
    let base = local
        .split('+')
        .next()
        .unwrap_or(local)
        .to_ascii_lowercase();
    if crate::commands::valid_actor(&base) {
        return base;
    }
    let cleaned: String = base
        .chars()
        .filter(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "._-".contains(*c))
        .skip_while(|c| !(c.is_ascii_lowercase() || c.is_ascii_digit()))
        .take(64)
        .collect();
    if crate::commands::valid_actor(&cleaned) {
        cleaned
    } else {
        "admin".to_owned()
    }
}

// ── HTTP route handlers ─────────────────────────────────────────────────────

async fn config(State(state): State<AppState>) -> Response {
    match (&state.suite, &state.auth) {
        (Some(suite), Some(_)) => {
            let mut body = json!({
                "enabled": true,
                "start_url": "/auth/suite/start",
            });
            if let Some(apps_url) = suite.apps_admin_url() {
                body["apps_url"] = json!(apps_url);
            }
            (
                StatusCode::OK,
                [(header::CACHE_CONTROL, "no-store")],
                Json(body),
            )
                .into_response()
        }
        _ => (
            StatusCode::OK,
            [(header::CACHE_CONTROL, "no-store")],
            Json(json!({ "enabled": false })),
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
struct StartQuery {
    return_to: Option<String>,
    intent: Option<String>,
}

async fn start(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<StartQuery>,
) -> Response {
    let (Some(suite), Some(auth_cfg)) = (state.suite.clone(), state.auth.clone()) else {
        return json_error(
            StatusCode::NOT_FOUND,
            "not_configured",
            "Shared sign-in is not configured on this server.",
        );
    };
    let secure = auth_cfg.secure();

    // When started with `intent=link` from an existing Payvy Admin session,
    // bind the attempt to that company so the callback attaches `suite_sub`
    // to the existing session without switching companies or granting roles.
    let target_org_id = if q.intent.as_deref() == Some("link") {
        match auth::signed_in(&state, &headers).await {
            Ok(Some(s)) => {
                let actor = Actor::person(s.person.org_id, &s.person.actor);
                let is_admin = match state.store.begin(s.person.org_id).await {
                    Ok(mut tx) => {
                        let ok = permissions::roles(&mut tx, &actor)
                            .await
                            .is_ok_and(|r| payvy_domain::permissions::Permission::Admin.allows(&r));
                        let _ = tx.rollback().await;
                        ok
                    }
                    Err(_) => false,
                };
                is_admin.then_some(s.person.org_id)
            }
            _ => None,
        }
    } else {
        None
    };

    let doc = match oidc::fetch_discovery(&suite.issuer).await {
        Ok(d) => d,
        Err(_) => return failure_redirect("provider", secure),
    };

    let (state_tok, nonce, verifier, browser_tok) = match (
        auth::random_token(),
        auth::random_token(),
        random_pkce_verifier(),
        auth::random_token(),
    ) {
        (Ok(a), Ok(b), Ok(c), Ok(d)) => (a, b, c, d),
        _ => return failure_redirect("provider", secure),
    };

    let state_hash = hash_key(&state_tok);
    let browser_hash = hash_key(&browser_tok);
    let pkce_sealed = match suite.seal_pkce(&state_hash, &verifier) {
        Ok(s) => s,
        Err(_) => return failure_redirect("provider", secure),
    };
    let return_to = oidc::sanitize_return_to(q.return_to.as_deref());
    let now = (state.clock)();

    if state
        .store
        .insert_suite_attempt(&db::NewSuiteAttempt {
            state_hash: &state_hash,
            nonce: &nonce,
            pkce_verifier_sealed: &pkce_sealed,
            browser_hash: &browser_hash,
            return_to: &return_to,
            target_org_id,
            created_at: now,
            expires_at: now + Duration::minutes(ATTEMPT_MINUTES),
        })
        .await
        .is_err()
    {
        return failure_redirect("provider", secure);
    }

    let challenge = oidc::pkce_challenge(&verifier);
    let cb_uri = suite.redirect_uri(&auth_cfg.public_url);
    let auth_url = match oidc::build_authorize_url(
        &doc.authorization_endpoint,
        &suite.client_id,
        &cb_uri,
        &state_tok,
        &nonce,
        &challenge,
        None,
    ) {
        Ok(u) => u,
        Err(_) => return failure_redirect("provider", secure),
    };

    let bind_cookie = format!(
        "{BIND_COOKIE}={browser_tok}; Path=/auth/suite/callback; HttpOnly; SameSite=Lax; Max-Age={}{}",
        ATTEMPT_MINUTES * 60,
        if secure { "; Secure" } else { "" }
    );
    let mut res = (
        StatusCode::FOUND,
        [
            (header::LOCATION, auth_url),
            (header::CACHE_CONTROL, "no-store".to_owned()),
        ],
    )
        .into_response();
    res.headers_mut().append(
        header::SET_COOKIE,
        HeaderValue::from_str(&bind_cookie).expect("cookie is ASCII"),
    );
    res
}

#[derive(Deserialize)]
struct CallbackQuery {
    state: Option<String>,
    code: Option<String>,
    error: Option<String>,
}

async fn callback(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<CallbackQuery>,
) -> Response {
    let (Some(suite), Some(dir), Some(auth_cfg)) = (
        state.suite.clone(),
        state.directory.clone(),
        state.auth.clone(),
    ) else {
        return json_error(
            StatusCode::NOT_FOUND,
            "not_configured",
            "Shared sign-in is not configured on this server.",
        );
    };
    let secure = auth_cfg.secure();

    let Some(raw_state) = q.state.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
        return failure_redirect("expired", secure);
    };
    let Some(cookie_val) = bind_cookie_value(&headers) else {
        return failure_redirect("expired", secure);
    };
    let state_hash = hash_key(raw_state);
    let browser_hash = hash_key(&cookie_val);
    let now = (state.clock)();

    // Consume single-use state BEFORE any outbound HTTP call.
    let attempt = match state
        .store
        .consume_suite_attempt(&state_hash, &browser_hash, now)
        .await
    {
        Ok(Some(a)) => a,
        Ok(None) => return failure_redirect("expired", secure),
        Err(_) => return failure_redirect("provider", secure),
    };

    if q.error.is_some() || q.code.as_deref().is_none_or(|c| c.trim().is_empty()) {
        return failure_redirect("provider", secure);
    }
    let code = q.code.as_deref().unwrap().trim();
    let pkce_verifier = match suite.open_pkce(&state_hash, &attempt.pkce_verifier_sealed) {
        Ok(v) => v,
        Err(_) => return failure_redirect("provider", secure),
    };

    // Outbound OIDC exchange with zero DB locks held (client_secret_basic).
    let doc = match oidc::fetch_discovery(&suite.issuer).await {
        Ok(d) => d,
        Err(_) => return failure_redirect("provider", secure),
    };
    let cb_uri = suite.redirect_uri(&auth_cfg.public_url);
    let id_token = match oidc::exchange_code(
        &doc.token_endpoint,
        oidc::ClientAuthMethod::Basic,
        &suite.client_id,
        &suite.client_secret,
        code,
        &cb_uri,
        &pkce_verifier,
    )
    .await
    {
        Ok(t) => t,
        Err(_) => return failure_redirect("provider", secure),
    };

    let claims = match oidc::verify_suite_id_token_with_cache(
        &id_token,
        &doc.jwks_uri,
        &state.jwks_cache,
        &suite.issuer,
        &suite.client_id,
        &attempt.nonce,
        &suite.apps_claim,
        &state.clock,
    )
    .await
    {
        Ok(c) => c,
        Err(_) => return failure_redirect("provider", secure),
    };

    // If the ID token's app-access claim says this app isn't enabled, create
    // NO session and show the plain app-not-enabled page.
    if !app_enabled_in_claim(claims.apps.as_deref(), &suite.app_key) {
        return failure_redirect("app_not_enabled", secure);
    }

    // If started with `intent=link`, verify the browser still holds the Admin's
    // session for `target_org_id`, apply the exact same single-email and
    // per-company subject binding rules (refusing a changed `sub`), and attach
    // `suite_sub` to that session without switching companies or granting roles.
    if let Some(target_org) = attempt.target_org_id {
        let Some(raw_session) = auth::session_cookie(&headers) else {
            return failure_redirect("account", secure);
        };
        let Ok(Some(current)) = auth::signed_in(&state, &headers).await else {
            return failure_redirect("account", secure);
        };
        if current.person.org_id != target_org {
            return failure_redirect("account", secure);
        }
        let now = (state.clock)();
        let Ok(mut tx) = state.store.begin(target_org).await else {
            return failure_redirect("provider", secure);
        };
        let people = match store::people_by_email_in_org(
            &mut tx,
            target_org,
            &claims.email.trim().to_ascii_lowercase(),
        )
        .await
        {
            Ok(p) => p,
            Err(_) => {
                let _ = tx.rollback().await;
                return failure_redirect("provider", secure);
            }
        };
        let matched = match match_single_email(people, &claims.email, |p| &p.email) {
            EmailMatch::Matched(p) if p.id == current.person.id => p,
            _ => {
                let _ = tx.rollback().await;
                return failure_redirect("account", secure);
            }
        };
        let roles = match store::actor_roles(&mut tx, target_org, &matched.actor).await {
            Ok(r) => r,
            Err(_) => {
                let _ = tx.rollback().await;
                return failure_redirect("provider", secure);
            }
        };
        if !payvy_domain::permissions::Permission::Admin.allows(&roles) {
            let _ = tx.rollback().await;
            return failure_redirect("account", secure);
        }
        let link = match db::get_link(&mut tx).await {
            Ok(l) => l,
            Err(_) => {
                let _ = tx.rollback().await;
                return failure_redirect("provider", secure);
            }
        };
        let is_linked = link.is_some();
        let subj = if is_linked {
            db::check_or_bind_subject_with_restore(
                &mut tx,
                target_org,
                &suite.issuer,
                matched.id,
                &claims.sub,
                now,
            )
            .await
        } else {
            db::preview_subject_check(&mut tx, target_org, &suite.issuer, matched.id, &claims.sub)
                .await
                .map(|c| (c, false))
        };
        let mut pending_seat = None;
        match subj {
            Ok((check @ (db::SubjectCheck::Matched | db::SubjectCheck::Bound), restored)) => {
                if is_linked
                    && restored
                    && store::append_event(
                        &mut tx,
                        target_org,
                        "person.directory_restored",
                        Some(matched.id),
                        "system:directory",
                        &json!({
                            "actor": matched.actor,
                            "person_id": matched.id,
                            "email": matched.email,
                        }),
                        now,
                    )
                    .await
                    .is_err()
                {
                    let _ = tx.rollback().await;
                    return failure_redirect("provider", secure);
                }
                if check == db::SubjectCheck::Bound
                    && let Some(link) = link.filter(|l| l.issuer == suite.issuer && l.enforced())
                {
                    pending_seat = pending_seat_for_person_in_tx(
                        &mut tx,
                        target_org,
                        link.directory_organisation_id,
                        &matched,
                        &roles,
                        &claims.sub,
                        "system:directory",
                    )
                    .await
                    .ok()
                    .flatten();
                }
                if is_linked {
                    if tx.commit().await.is_err() {
                        return failure_redirect("provider", secure);
                    }
                } else {
                    let _ = tx.rollback().await;
                }
            }
            Ok((db::SubjectCheck::Conflict, _)) => {
                let _ = tx.rollback().await;
                return failure_redirect("account", secure);
            }
            Err(_) => {
                let _ = tx.rollback().await;
                return failure_redirect("provider", secure);
            }
        }
        if let Some(seat) = pending_seat {
            let _ = execute_post_commit_seat(&state, seat, PriorSeatAttempt::Fresh).await;
        }
        let sub_hash = issuer_sub_hash(&suite.issuer, &claims.sub);
        let sid_hash = claims
            .sid
            .as_deref()
            .map(|s| issuer_sid_hash(&suite.issuer, s));
        if state
            .store
            .attach_suite_identity_to_session(
                &hash_key(&raw_session),
                &claims.sub,
                claims.sid.as_deref(),
                &sub_hash,
                sid_hash.as_deref(),
                now,
            )
            .await
            .is_err()
        {
            return failure_redirect("provider", secure);
        }
        let dest = oidc::sanitize_return_to(Some(&attempt.return_to));
        let mut res = (
            StatusCode::FOUND,
            [
                (header::LOCATION, dest),
                (header::CACHE_CONTROL, "no-store".to_owned()),
            ],
        )
            .into_response();
        res.headers_mut()
            .append(header::SET_COOKIE, clear_bind_cookie(secure));
        return res;
    }

    // Fetch current directory organisations for this subject.
    let dir_orgs = match dir.list_organisations(&claims.sub).await {
        Ok(orgs) => orgs,
        Err(DirectoryError::NotMember) => {
            return failure_redirect("account", secure);
        }
        Err(DirectoryError::AppNotEnabled) => {
            return failure_redirect("app_not_enabled", secure);
        }
        Err(_) => return failure_redirect("provider", secure),
    };

    let enabled_orgs: Vec<DirectoryOrganisation> =
        dir_orgs.iter().filter(|o| o.app_enabled).cloned().collect();
    if enabled_orgs.is_empty() && !dir_orgs.is_empty() {
        return failure_redirect("app_not_enabled", secure);
    }

    // Enforce membership loss on any linked company where this subject was
    // previously bound, if the directory no longer lists them as a member.
    enforce_lost_memberships(&state, &suite.issuer, &claims.sub, &dir_orgs).await;

    // Resolve linked Payvy companies and owned unlinked directory organisations.
    let enabled_ids: Vec<Uuid> = enabled_orgs.iter().map(|o| o.organisation_id).collect();
    let routes = match state
        .store
        .suite_routes_for_directory_orgs(&suite.issuer, &enabled_ids)
        .await
    {
        Ok(r) => r,
        Err(_) => return failure_redirect("provider", secure),
    };

    let mut enterable_orgs: Vec<(Uuid, Uuid)> = Vec::new(); // (payvy_org_id, dir_org_id)
    let mut linked_dir_ids = std::collections::HashSet::new();
    for route in &routes {
        linked_dir_ids.insert(route.directory_organisation_id);
        // Populate 5-minute membership cache from this fresh directory answer.
        if let Some(d_org) = enabled_orgs
            .iter()
            .find(|o| o.organisation_id == route.directory_organisation_id)
        {
            state
                .membership_cache
                .put(route.org_id, &claims.sub, d_org.clone(), (state.clock)());
        }
        match preview_company_entry(
            &state,
            route.org_id,
            &suite.issuer,
            &claims.sub,
            &claims.email,
        )
        .await
        {
            Ok(EntryCheck::Allowed) => {
                enterable_orgs.push((route.org_id, route.directory_organisation_id));
            }
            Ok(EntryCheck::SubjectChanged | EntryCheck::NotEligible) => {}
            Err(_) => return failure_redirect("provider", secure),
        }
    }

    let owned_unlinked: Vec<&DirectoryOrganisation> = enabled_orgs
        .iter()
        .filter(|o| o.role.is_owner() && !linked_dir_ids.contains(&o.organisation_id))
        .collect();

    // Single linked company and nothing to create -> sign straight in!
    if enterable_orgs.len() == 1 && owned_unlinked.is_empty() {
        let (org_id, dir_org_id) = enterable_orgs[0];
        if check_and_enforce_membership_with_email(
            &state,
            org_id,
            dir_org_id,
            &claims.sub,
            Some(&claims.email),
        )
        .await
        .is_err()
        {
            return failure_redirect("account", secure);
        }
        let session_token = match auth::random_token() {
            Ok(t) => t,
            Err(_) => return failure_redirect("provider", secure),
        };
        match complete_company_sign_in(
            &state,
            org_id,
            &suite.issuer,
            &claims.sub,
            claims.sid.as_deref(),
            &claims.email,
            claims.name.as_deref(),
            &session_token,
            true,
        )
        .await
        {
            Ok(Ok(_)) => {
                let dest = oidc::sanitize_return_to(Some(&attempt.return_to));
                let mut res = (
                    StatusCode::FOUND,
                    [
                        (header::LOCATION, dest),
                        (header::CACHE_CONTROL, "no-store".to_owned()),
                    ],
                )
                    .into_response();
                res.headers_mut().append(
                    header::SET_COOKIE,
                    session_cookie_header(&session_token, SUITE_SESSION_HOURS * 3600, secure),
                );
                res.headers_mut()
                    .append(header::SET_COOKIE, clear_bind_cookie(secure));
                return res;
            }
            Ok(Err(reason)) => return failure_redirect(reason, secure),
            Err(_) => return failure_redirect("provider", secure),
        }
    }

    // Multiple companies or unlinked owned organisations -> mint a short-lived
    // choice ticket (in URL fragment so it never enters logs).
    if !enterable_orgs.is_empty() || !owned_unlinked.is_empty() {
        let ticket = match auth::random_token() {
            Ok(t) => t,
            Err(_) => return failure_redirect("provider", secure),
        };
        let now = (state.clock)();
        if state
            .store
            .insert_suite_choice_ticket(&db::NewSuiteChoiceTicket {
                token_hash: &hash_key(&ticket),
                issuer: &suite.issuer,
                sub: &claims.sub,
                email: &claims.email,
                name: claims.name.as_deref(),
                sid: claims.sid.as_deref(),
                return_to: &attempt.return_to,
                created_at: now,
                expires_at: now + Duration::minutes(CHOICE_MINUTES),
            })
            .await
            .is_err()
        {
            return failure_redirect("provider", secure);
        }
        let mut res = (
            StatusCode::FOUND,
            [
                (
                    header::LOCATION,
                    format!("/sign-in?suite_choice=1#suite_ticket={ticket}"),
                ),
                (header::CACHE_CONTROL, "no-store".to_owned()),
            ],
        )
            .into_response();
        res.headers_mut()
            .append(header::SET_COOKIE, clear_bind_cookie(secure));
        return res;
    }

    failure_redirect("account", secure)
}

/// Checks every linked company for `issuer` where `sub` was bound: if the
/// directory's current organisation list no longer contains that organisation,
/// re-checks membership (`check_and_enforce_membership`) which revokes sessions,
/// person API keys, and MCP agent connections in one transaction on `NotMember`.
async fn enforce_lost_memberships(
    state: &AppState,
    issuer: &str,
    sub: &str,
    current_dir_orgs: &[DirectoryOrganisation],
) {
    let Ok(all_routes) = state.store.list_suite_routes_for_issuer(issuer).await else {
        return;
    };
    for route in all_routes {
        let still_listed = current_dir_orgs
            .iter()
            .any(|o| o.organisation_id == route.directory_organisation_id);
        if still_listed {
            continue;
        }
        let is_bound = match state.store.begin(route.org_id).await {
            Ok(mut tx) => {
                let found = db::active_person_by_subject(&mut tx, route.org_id, issuer, sub)
                    .await
                    .ok()
                    .flatten()
                    .is_some();
                let _ = tx.rollback().await;
                found
            }
            Err(_) => false,
        };
        if is_bound {
            state.membership_cache.invalidate_person(route.org_id, sub);
            let _ = check_and_enforce_membership(
                state,
                route.org_id,
                route.directory_organisation_id,
                sub,
            )
            .await;
        }
    }
}

#[derive(Deserialize)]
struct TicketRequest {
    ticket: String,
}

async fn choice_info(State(state): State<AppState>, Json(body): Json<TicketRequest>) -> Response {
    let (Some(suite), Some(dir)) = (state.suite.clone(), state.directory.clone()) else {
        return json_error(
            StatusCode::NOT_FOUND,
            "not_configured",
            "Shared sign-in is not configured on this server.",
        );
    };
    let now = (state.clock)();
    let ticket = match state
        .store
        .peek_suite_choice_ticket(&hash_key(body.ticket.trim()), now)
        .await
    {
        Ok(Some(t)) if t.issuer == suite.issuer => t,
        Ok(_) => {
            return json_error(
                StatusCode::UNAUTHORIZED,
                "ticket_expired",
                "That sign-in ticket has expired or was already used. Sign in again.",
            );
        }
        Err(_) => {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal",
                "Something went wrong.",
            );
        }
    };

    let dir_orgs = match dir.list_organisations(&ticket.sub).await {
        Ok(orgs) => orgs,
        Err(_) => {
            return json_error(
                StatusCode::BAD_GATEWAY,
                "directory_unavailable",
                "Could not reach the organisation directory. Try again shortly.",
            );
        }
    };
    let enabled_orgs: Vec<DirectoryOrganisation> =
        dir_orgs.into_iter().filter(|o| o.app_enabled).collect();
    let enabled_ids: Vec<Uuid> = enabled_orgs.iter().map(|o| o.organisation_id).collect();
    let routes = match state
        .store
        .suite_routes_for_directory_orgs(&suite.issuer, &enabled_ids)
        .await
    {
        Ok(r) => r,
        Err(_) => {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal",
                "Something went wrong.",
            );
        }
    };

    let mut companies = Vec::new();
    let mut linked_dir_ids = std::collections::HashSet::new();
    for route in routes {
        linked_dir_ids.insert(route.directory_organisation_id);
        if let Ok(EntryCheck::Allowed) = preview_company_entry(
            &state,
            route.org_id,
            &suite.issuer,
            &ticket.sub,
            &ticket.email,
        )
        .await
            && let Ok(mut tx) = state.store.begin(route.org_id).await
        {
            if let Ok(Some(org)) = store::organization(&mut tx, route.org_id).await {
                companies.push(json!({ "id": org.id, "name": org.name }));
            }
            let _ = tx.rollback().await;
        }
    }

    let creatable_organisations: Vec<serde_json::Value> = enabled_orgs
        .iter()
        .filter(|o| o.role == DirectoryRole::Owner && !linked_dir_ids.contains(&o.organisation_id))
        .map(|o| {
            json!({
                "directory_organisation_id": o.organisation_id,
                "name": o.name,
            })
        })
        .collect();

    (
        StatusCode::OK,
        [(header::CACHE_CONTROL, "no-store")],
        Json(json!({
            "email": ticket.email,
            "companies": companies,
            "creatable_organisations": creatable_organisations,
            "return_to": ticket.return_to,
        })),
    )
        .into_response()
}

#[derive(Deserialize)]
struct SuiteChooseRequest {
    ticket: String,
    org_id: Uuid,
}

async fn choose(State(state): State<AppState>, Json(body): Json<SuiteChooseRequest>) -> Response {
    let (Some(suite), Some(auth_cfg)) = (state.suite.clone(), state.auth.clone()) else {
        return json_error(
            StatusCode::NOT_FOUND,
            "not_configured",
            "Shared sign-in is not configured on this server.",
        );
    };
    let now = (state.clock)();
    let ticket_hash = hash_key(body.ticket.trim());
    // Consume the single-use ticket atomically BEFORE any work so one ticket
    // can never mint two sessions under concurrent requests.
    let ticket = match state
        .store
        .take_suite_choice_ticket(&ticket_hash, &suite.issuer, now)
        .await
    {
        Ok(Some(t)) => t,
        Ok(None) => {
            return json_error(
                StatusCode::UNAUTHORIZED,
                "ticket_expired",
                "That sign-in ticket has expired or was already used. Sign in again.",
            );
        }
        Err(_) => {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal",
                "Something went wrong.",
            );
        }
    };

    let Some(route) = state
        .store
        .suite_route_for_org(body.org_id)
        .await
        .ok()
        .flatten()
        .filter(|r| r.issuer == suite.issuer)
    else {
        return json_error(
            StatusCode::FORBIDDEN,
            "not_member",
            "You cannot sign in to that company.",
        );
    };

    match check_and_enforce_membership_with_email(
        &state,
        body.org_id,
        route.directory_organisation_id,
        &ticket.sub,
        Some(&ticket.email),
    )
    .await
    {
        Ok(_) => {}
        Err(MembershipCheckError::NotMember) => {
            return json_error(
                StatusCode::FORBIDDEN,
                "not_member",
                "You are no longer a member of that organisation.",
            );
        }
        Err(MembershipCheckError::AppNotEnabled) => {
            return json_error(
                StatusCode::FORBIDDEN,
                "app_not_enabled",
                "Payvy isn't switched on for that organisation.",
            );
        }
        Err(MembershipCheckError::Unavailable) => {
            return json_error(
                StatusCode::BAD_GATEWAY,
                "directory_unavailable",
                "Could not verify organisation membership. Try again shortly.",
            );
        }
    }

    let session_token = match auth::random_token() {
        Ok(t) => t,
        Err(_) => {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal",
                "Something went wrong.",
            );
        }
    };

    match complete_company_sign_in(
        &state,
        body.org_id,
        &suite.issuer,
        &ticket.sub,
        ticket.sid.as_deref(),
        &ticket.email,
        ticket.name.as_deref(),
        &session_token,
        true,
    )
    .await
    {
        Ok(Ok(signed)) => {
            auth::suite_signed_in_response(
                &state,
                &auth_cfg,
                &session_token,
                &signed,
                SUITE_SESSION_HOURS * 3600,
            )
            .await
        }
        Ok(Err(_)) => json_error(
            StatusCode::FORBIDDEN,
            "not_member",
            "Your account couldn't be matched in that company.",
        ),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            "Something went wrong.",
        ),
    }
}

#[derive(Deserialize)]
struct SuiteCreateCompanyRequest {
    ticket: String,
    directory_organisation_id: Uuid,
    name: Option<String>,
    #[serde(default, deserialize_with = "payvy_domain::calendar::deserialize_zone")]
    time_zone: Tz,
}

async fn create_company_route(
    State(state): State<AppState>,
    Json(body): Json<SuiteCreateCompanyRequest>,
) -> Response {
    let (Some(suite), Some(auth_cfg)) = (state.suite.clone(), state.auth.clone()) else {
        return json_error(
            StatusCode::NOT_FOUND,
            "not_configured",
            "Shared sign-in is not configured on this server.",
        );
    };
    let now = (state.clock)();
    let ticket_hash = hash_key(body.ticket.trim());
    // Consume the single-use ticket atomically BEFORE creating a company or
    // session so one ticket can never create two companies or sessions.
    let ticket = match state
        .store
        .take_suite_choice_ticket(&ticket_hash, &suite.issuer, now)
        .await
    {
        Ok(Some(t)) => t,
        Ok(None) => {
            return json_error(
                StatusCode::UNAUTHORIZED,
                "ticket_expired",
                "That sign-in ticket has expired or was already used. Sign in again.",
            );
        }
        Err(_) => {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal",
                "Something went wrong.",
            );
        }
    };

    let actor =
        Actor::person(Uuid::nil(), derive_owner_actor(&ticket.email)).with_suite_sub(&ticket.sub);
    let mut cmd_input = json!({
        "directory_organisation_id": body.directory_organisation_id,
        "time_zone": body.time_zone.name(),
    });
    if let Some(name) = body.name {
        cmd_input["name"] = json!(name);
    }

    let created_org_id = match commands::run_suite_create_company(
        &state,
        &actor,
        &ticket.email,
        ticket.name.as_deref(),
        cmd_input,
    )
    .await
    {
        Ok(out) => {
            let Some(org_id) = out
                .pointer("/result/organization/id")
                .and_then(|v| v.as_str())
                .and_then(|s| Uuid::parse_str(s).ok())
            else {
                return json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "internal",
                    "Something went wrong.",
                );
            };
            org_id
        }
        Err(CommandError::NotConfigured(msg)) => {
            return json_error(StatusCode::NOT_FOUND, "not_configured", msg);
        }
        Err(CommandError::Forbidden(msg)) => {
            let code = if msg.contains("not enabled") {
                "app_not_enabled"
            } else {
                "forbidden"
            };
            return json_error(StatusCode::FORBIDDEN, code, &msg);
        }
        Err(CommandError::Conflict(msg)) => {
            return json_error(StatusCode::CONFLICT, "conflict", &msg);
        }
        Err(CommandError::Invalid(msg)) => {
            return json_error(StatusCode::UNPROCESSABLE_ENTITY, "invalid_input", &msg);
        }
        Err(CommandError::Directory(msg)) => {
            return json_error(StatusCode::BAD_GATEWAY, "directory_unavailable", &msg);
        }
        Err(CommandError::RateLimited(msg)) => {
            return json_error(StatusCode::TOO_MANY_REQUESTS, "rate_limited", &msg);
        }
        Err(_) => {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal",
                "Something went wrong.",
            );
        }
    };

    let session_token = match auth::random_token() {
        Ok(t) => t,
        Err(_) => {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal",
                "Something went wrong.",
            );
        }
    };
    match complete_company_sign_in(
        &state,
        created_org_id,
        &suite.issuer,
        &ticket.sub,
        ticket.sid.as_deref(),
        &ticket.email,
        ticket.name.as_deref(),
        &session_token,
        false,
    )
    .await
    {
        Ok(Ok(signed)) => {
            auth::suite_signed_in_response(
                &state,
                &auth_cfg,
                &session_token,
                &signed,
                SUITE_SESSION_HOURS * 3600,
            )
            .await
        }
        _ => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            "Company created, but starting a session failed. Sign in again.",
        ),
    }
}

// ── OIDC Back-Channel Logout 1.0 ────────────────────────────────────────────

async fn backchannel_logout(State(state): State<AppState>, body: Bytes) -> Response {
    let Some(suite) = state.suite.clone() else {
        return (
            StatusCode::NOT_FOUND,
            [(header::CACHE_CONTROL, "no-store")],
            Json(json!({ "error": "not_configured" })),
        )
            .into_response();
    };
    let Ok(body_str) = std::str::from_utf8(&body) else {
        return (
            StatusCode::BAD_REQUEST,
            [(header::CACHE_CONTROL, "no-store")],
            Json(json!({ "error": "invalid_request" })),
        )
            .into_response();
    };
    let token = reqwest::Url::parse(&format!("http://x/?{body_str}"))
        .ok()
        .and_then(|u| {
            u.query_pairs()
                .find(|(k, _)| k == "logout_token")
                .map(|(_, v)| v.trim().to_owned())
        })
        .unwrap_or_default();
    if token.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            [(header::CACHE_CONTROL, "no-store")],
            Json(json!({ "error": "invalid_request" })),
        )
            .into_response();
    }

    let doc = match oidc::fetch_discovery(&suite.issuer).await {
        Ok(d) => d,
        Err(_) => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                [(header::CACHE_CONTROL, "no-store")],
                Json(json!({ "error": "provider_unavailable" })),
            )
                .into_response();
        }
    };
    let claims = match oidc::verify_logout_token_with_cache(
        &token,
        &doc.jwks_uri,
        &state.jwks_cache,
        &suite.issuer,
        &suite.client_id,
        &state.clock,
    )
    .await
    {
        Ok(c) => c,
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                [(header::CACHE_CONTROL, "no-store")],
                Json(json!({ "error": "invalid_token" })),
            )
                .into_response();
        }
    };

    let now = (state.clock)();
    let jti_hash = issuer_jti_hash(&suite.issuer, &claims.jti);
    let min_exp = now + Duration::minutes(5);
    let token_exp = chrono::DateTime::from_timestamp(claims.exp + oidc::CLOCK_LEEWAY_SECS, 0)
        .unwrap_or(min_exp);
    let jti_expires_at = token_exp.max(min_exp);

    let sub_hash = claims
        .sub
        .as_deref()
        .map(|s| issuer_sub_hash(&suite.issuer, s));
    let sid_hash = claims
        .sid
        .as_deref()
        .map(|s| issuer_sid_hash(&suite.issuer, s));

    match state
        .store
        .apply_backchannel_logout(
            &jti_hash,
            jti_expires_at,
            sub_hash.as_deref(),
            sid_hash.as_deref(),
            now,
        )
        .await
    {
        Ok(Some(_ended)) => (StatusCode::OK, [(header::CACHE_CONTROL, "no-store")]).into_response(),
        Ok(None) => (
            StatusCode::BAD_REQUEST,
            [(header::CACHE_CONTROL, "no-store")],
            Json(json!({ "error": "replayed_jti" })),
        )
            .into_response(),
        Err(e) => {
            tracing::error!("backchannel logout store error: {e:#}");
            (
                StatusCode::SERVICE_UNAVAILABLE,
                [(header::CACHE_CONTROL, "no-store")],
                Json(json!({ "error": "unavailable" })),
            )
                .into_response()
        }
    }
}
