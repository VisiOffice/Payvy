//! OpenID Connect browser sign-in flow:
//! - `GET /auth/sso/start?connection=<uuid>[&login_hint=...&return_to=...]`
//! - `GET /auth/sso/callback?state=...&code=...`
//!
//! Never reveals whether an email belongs to a company or why an account check
//! failed: not-a-person, wrong-company person, and changed subject all land on
//! the exact same browser failure response (`/sign-in?sso_error=account`), and
//! differ only in the Admin's `sso.history`.

use axum::extract::{Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::{Router, routing::get};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::Duration;
use payvy_domain::permissions::Permission;
use payvy_store::{self as store, sso as db};
use serde::Deserialize;
use serde_json::json;
use uuid::Uuid;

use crate::{Actor, AppState, auth, hash_key, oidc, permissions, secret_eq};

pub const BIND_COOKIE: &str = "payvy_sso_bind";
const ATTEMPT_MINUTES: i64 = 10;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/auth/sso/start", get(start))
        .route("/auth/sso/callback", get(callback))
}

pub fn redirect_uri(public_url: &str) -> String {
    format!("{}/auth/sso/callback", public_url.trim_end_matches('/'))
}

pub fn secret_purpose(connection_id: Uuid) -> String {
    format!("sso:{connection_id}")
}

fn attempt_purpose(attempt_id: Uuid) -> String {
    format!("sso-attempt:{attempt_id}")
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
        "{BIND_COOKIE}=; Path=/auth/sso/callback; HttpOnly; SameSite=Lax; Max-Age=0{}",
        if secure { "; Secure" } else { "" }
    );
    HeaderValue::from_str(&s).expect("cookie is ASCII")
}

/// Redirects the browser to the single plain SSO failure page.
///
/// Only three coarse, non-enumerating reasons ever reach the browser:
/// - `account`: not a person in this company OR wrong subject (100% identical)
/// - `expired`: expired/reused/unknown state or missing browser-binding cookie
/// - `provider`: provider error, invalid token, or unavailable connection
fn failure_redirect(reason: &str, secure: bool) -> Response {
    let mut res = (
        StatusCode::FOUND,
        [
            (header::LOCATION, format!("/sign-in?sso_error={reason}")),
            (header::CACHE_CONTROL, "no-store".to_owned()),
        ],
    )
        .into_response();
    res.headers_mut()
        .append(header::SET_COOKIE, clear_bind_cookie(secure));
    res
}

#[derive(Deserialize)]
struct StartQuery {
    connection: Uuid,
    login_hint: Option<String>,
    return_to: Option<String>,
}

async fn start(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<StartQuery>,
) -> Response {
    let Some(auth_cfg) = state.auth.clone() else {
        return failure_redirect("provider", false);
    };
    let secure = auth_cfg.secure();
    let Some(bank) = state.bank.as_deref() else {
        return failure_redirect("provider", secure);
    };

    let route = match state.store.sso_route_for_connection(q.connection).await {
        Ok(Some(r)) => r,
        _ => return failure_redirect("provider", secure),
    };

    // Active connections allow anyone to start sign-in; draft or disabled
    // connections allow only a signed-in Admin of that company to test setup.
    let (is_test, test_actor) = match route.status.as_str() {
        "active" => (false, None),
        "draft" | "disabled" => {
            let signed = match auth::signed_in(&state, &headers).await {
                Ok(Some(s)) if s.person.org_id == route.org_id => s,
                _ => return failure_redirect("provider", secure),
            };
            let actor = Actor::person(signed.person.org_id, &signed.person.actor);
            let is_admin = match state.store.begin(route.org_id).await {
                Ok(mut tx) => {
                    let ok = permissions::roles(&mut tx, &actor)
                        .await
                        .is_ok_and(|roles| Permission::Admin.allows(&roles));
                    let _ = tx.rollback().await;
                    ok
                }
                Err(_) => false,
            };
            if !is_admin {
                return failure_redirect("provider", secure);
            }
            (true, Some(signed.person.actor))
        }
        _ => return failure_redirect("provider", secure),
    };

    let conn = match state.store.begin(route.org_id).await {
        Ok(mut tx) => {
            let c = db::get_connection(&mut tx).await;
            let _ = tx.rollback().await;
            match c {
                Ok(Some(c)) if c.id == q.connection => c,
                _ => return failure_redirect("provider", secure),
            }
        }
        Err(_) => return failure_redirect("provider", secure),
    };

    // Fetch discovery with no DB lock held.
    let doc = match oidc::fetch_discovery(&conn.issuer).await {
        Ok(d) => d,
        Err(e) => {
            record_start_failure(&state, route.org_id, conn.id, e.as_history_word()).await;
            return failure_redirect("provider", secure);
        }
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

    let attempt_id = Uuid::new_v4();
    let pkce_sealed = match bank
        .sealer
        .seal(route.org_id, &attempt_purpose(attempt_id), &verifier)
    {
        Ok(s) => s,
        Err(_) => return failure_redirect("provider", secure),
    };
    let return_to = oidc::sanitize_return_to(q.return_to.as_deref());
    let login_hint = q
        .login_hint
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| s.contains('@') && s.len() <= 320 && !s.chars().any(char::is_control));

    let now = (state.clock)();
    let state_hash = hash_key(&state_tok);
    let browser_hash = hash_key(&browser_tok);

    if let Ok(mut tx) = state.store.begin(route.org_id).await {
        let ins = db::insert_attempt(
            &mut tx,
            &db::NewSsoAttempt {
                id: attempt_id,
                org_id: route.org_id,
                connection_id: conn.id,
                state_hash: &state_hash,
                nonce: &nonce,
                pkce_verifier_sealed: &pkce_sealed,
                browser_hash: &browser_hash,
                return_to: &return_to,
                is_test,
                test_actor: test_actor.as_deref(),
                email: login_hint.as_deref(),
                created_at: now,
                expires_at: now + Duration::minutes(ATTEMPT_MINUTES),
            },
        )
        .await;
        if ins.is_err() || tx.commit().await.is_err() {
            return failure_redirect("provider", secure);
        }
    } else {
        return failure_redirect("provider", secure);
    }

    let challenge = oidc::pkce_challenge(&verifier);
    let cb_uri = redirect_uri(&auth_cfg.public_url);
    let auth_url = match oidc::build_authorize_url(
        &doc.authorization_endpoint,
        &conn.client_id,
        &cb_uri,
        &state_tok,
        &nonce,
        &challenge,
        login_hint.as_deref(),
    ) {
        Ok(u) => u,
        Err(_) => return failure_redirect("provider", secure),
    };

    let bind_cookie = format!(
        "{BIND_COOKIE}={browser_tok}; Path=/auth/sso/callback; HttpOnly; SameSite=Lax; Max-Age={}{}",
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

async fn record_start_failure(state: &AppState, org_id: Uuid, conn_id: Uuid, word: &str) {
    if let Ok(mut tx) = state.store.begin(org_id).await {
        let _ = db::record_failure(&mut tx, conn_id, word, (state.clock)()).await;
        let _ = tx.commit().await;
    }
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
    let Some(auth_cfg) = state.auth.clone() else {
        return failure_redirect("provider", false);
    };
    let secure = auth_cfg.secure();
    let Some(bank) = state.bank.as_deref() else {
        return failure_redirect("provider", secure);
    };

    let Some(raw_state) = q.state.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
        return failure_redirect("expired", secure);
    };
    let state_hash = hash_key(raw_state);
    let org_id = match state.store.sso_org_for_attempt_state(&state_hash).await {
        Ok(Some(id)) => id,
        _ => return failure_redirect("expired", secure),
    };

    let now = (state.clock)();
    // Transaction 1: validate browser binding, check expiry, consume attempt,
    // and read connection config. Released before any outbound HTTP.
    let (attempt, conn) = {
        let Ok(mut tx) = state.store.begin(org_id).await else {
            return failure_redirect("provider", secure);
        };
        let attempt = match db::get_attempt_by_state_for_update(&mut tx, &state_hash).await {
            Ok(Some(a)) => a,
            _ => return failure_redirect("expired", secure),
        };
        if attempt.used_at.is_some() {
            return failure_redirect("expired", secure);
        }
        if attempt.expires_at <= now {
            let _ = db::consume_attempt(&mut tx, attempt.id, &state_hash, now).await;
            let _ = db::finish_attempt(&mut tx, attempt.id, "expired", None).await;
            let _ = db::record_failure(&mut tx, attempt.connection_id, "expired", now).await;
            let _ = tx.commit().await;
            return failure_redirect("expired", secure);
        }

        // Browser-binding cookie must match the one issued at `/auth/sso/start`.
        let Some(cookie_val) = bind_cookie_value(&headers) else {
            return failure_redirect("expired", secure);
        };
        if !secret_eq(&hash_key(&cookie_val), &attempt.browser_hash) {
            return failure_redirect("expired", secure);
        }

        if db::consume_attempt(&mut tx, attempt.id, &state_hash, now)
            .await
            .is_err()
        {
            return failure_redirect("provider", secure);
        }

        // If the provider returned an error or omitted `code`, record fixed word
        // without ever storing/logging provider error text.
        if q.error.is_some() || q.code.as_deref().is_none_or(|c| c.trim().is_empty()) {
            let _ = db::finish_attempt(&mut tx, attempt.id, "provider_error", None).await;
            let _ = db::record_failure(&mut tx, attempt.connection_id, "provider_error", now).await;
            let _ = tx.commit().await;
            return failure_redirect("provider", secure);
        }

        let conn = match db::get_connection(&mut tx).await {
            Ok(Some(c)) if c.id == attempt.connection_id => c,
            _ => {
                let _ = db::finish_attempt(&mut tx, attempt.id, "provider_error", None).await;
                let _ = tx.commit().await;
                return failure_redirect("provider", secure);
            }
        };
        let status_ok = conn.status == "active"
            || ((conn.status == "draft" || conn.status == "disabled") && attempt.is_test);
        if !status_ok {
            let _ = db::finish_attempt(&mut tx, attempt.id, "provider_error", None).await;
            let _ = tx.commit().await;
            return failure_redirect("provider", secure);
        }
        if tx.commit().await.is_err() {
            return failure_redirect("provider", secure);
        }
        (attempt, conn)
    };

    let code = q.code.as_deref().unwrap().trim();
    let (client_secret, pkce_verifier) = match (
        bank.sealer
            .open(org_id, &secret_purpose(conn.id), &conn.client_secret_sealed),
        bank.sealer.open(
            org_id,
            &attempt_purpose(attempt.id),
            &attempt.pkce_verifier_sealed,
        ),
    ) {
        (Ok(s), Ok(v)) => (s, v),
        _ => {
            record_attempt_outcome(&state, org_id, conn.id, attempt.id, "provider_error", None)
                .await;
            return failure_redirect("provider", secure);
        }
    };

    // Outbound HTTP with zero DB locks held: discovery -> token exchange -> ID token verification.
    let cb_uri = redirect_uri(&auth_cfg.public_url);
    let doc = match oidc::fetch_discovery(&conn.issuer).await {
        Ok(d) => d,
        Err(e) => {
            record_attempt_outcome(
                &state,
                org_id,
                conn.id,
                attempt.id,
                e.as_history_word(),
                None,
            )
            .await;
            return failure_redirect("provider", secure);
        }
    };
    let id_token = match oidc::exchange_code(
        &doc.token_endpoint,
        doc.client_auth_method(),
        &conn.client_id,
        &client_secret,
        code,
        &cb_uri,
        &pkce_verifier,
    )
    .await
    {
        Ok(t) => t,
        Err(e) => {
            record_attempt_outcome(
                &state,
                org_id,
                conn.id,
                attempt.id,
                e.as_history_word(),
                None,
            )
            .await;
            return failure_redirect("provider", secure);
        }
    };
    let claims = match oidc::verify_id_token_with_cache(
        &id_token,
        &doc.jwks_uri,
        &state.jwks_cache,
        &conn.issuer,
        &conn.client_id,
        &attempt.nonce,
        &state.clock,
    )
    .await
    {
        Ok(c) => c,
        Err(e) => {
            record_attempt_outcome(
                &state,
                org_id,
                conn.id,
                attempt.id,
                e.as_history_word(),
                None,
            )
            .await;
            return failure_redirect("provider", secure);
        }
    };

    // Transaction 2: match existing person in THIS company only, verify/bind
    // subject, create SSO session, and record outcome.
    let session_token = match auth::random_token() {
        Ok(t) => t,
        Err(_) => return failure_redirect("provider", secure),
    };
    let Ok(mut tx) = state.store.begin(org_id).await else {
        return failure_redirect("provider", secure);
    };
    let now = (state.clock)();
    let live_conn = match db::get_connection_for_update(&mut tx).await {
        Ok(Some(c)) if c.id == conn.id => c,
        _ => return failure_redirect("provider", secure),
    };
    // The same statuses the first transaction accepted: a test sign-in also
    // runs against a disabled connection, so it can be activated again.
    let status_ok = live_conn.status == "active"
        || ((live_conn.status == "draft" || live_conn.status == "disabled") && attempt.is_test);
    if !status_ok {
        let _ =
            db::finish_attempt(&mut tx, attempt.id, "provider_error", Some(&claims.email)).await;
        let _ = tx.commit().await;
        return failure_redirect("provider", secure);
    }

    let person = match store::person_by_email_in_org(&mut tx, org_id, &claims.email).await {
        Ok(Some(p)) => p,
        Ok(None) => {
            let _ =
                db::finish_attempt(&mut tx, attempt.id, "not_a_person", Some(&claims.email)).await;
            let _ = db::record_failure(&mut tx, live_conn.id, "not_a_person", now).await;
            let _ = tx.commit().await;
            return failure_redirect("account", secure);
        }
        Err(_) => return failure_redirect("provider", secure),
    };

    match store::suite::is_person_suspended(&mut tx, org_id, person.id).await {
        Ok(false) => {}
        Ok(true) => {
            let _ =
                db::finish_attempt(&mut tx, attempt.id, "not_a_person", Some(&claims.email)).await;
            let _ = db::record_failure(&mut tx, live_conn.id, "not_a_person", now).await;
            let _ = tx.commit().await;
            return failure_redirect("account", secure);
        }
        Err(_) => return failure_redirect("provider", secure),
    }

    // Draft test sign-ins must be completed by an Admin of this company.
    if attempt.is_test {
        let actor = Actor::person(org_id, &person.actor);
        let is_admin = permissions::roles(&mut tx, &actor)
            .await
            .is_ok_and(|roles| Permission::Admin.allows(&roles));
        if !is_admin {
            let _ =
                db::finish_attempt(&mut tx, attempt.id, "not_a_person", Some(&claims.email)).await;
            let _ = db::record_failure(&mut tx, live_conn.id, "not_a_person", now).await;
            let _ = tx.commit().await;
            return failure_redirect("account", secure);
        }
    }

    match db::check_or_bind_subject(&mut tx, org_id, live_conn.id, person.id, &claims.sub, now)
        .await
    {
        Ok(db::SubjectCheck::Matched | db::SubjectCheck::Bound) => {}
        Ok(db::SubjectCheck::Conflict) => {
            let _ = db::finish_attempt(&mut tx, attempt.id, "subject_changed", Some(&claims.email))
                .await;
            let _ = db::record_failure(&mut tx, live_conn.id, "subject_changed", now).await;
            let _ = tx.commit().await;
            return failure_redirect("account", secure);
        }
        Err(_) => return failure_redirect("provider", secure),
    }

    let session_seconds = i64::from(live_conn.session_hours) * 3600;
    if !attempt.is_test {
        let expires_at = now + Duration::seconds(session_seconds);
        if db::insert_sso_session_tx(
            &mut tx,
            &hash_key(&session_token),
            person.id,
            live_conn.id,
            now,
            expires_at,
        )
        .await
        .is_err()
        {
            return failure_redirect("provider", secure);
        }
    }
    let _ = db::finish_attempt(&mut tx, attempt.id, "ok", Some(&claims.email)).await;
    let _ = db::record_success(
        &mut tx,
        live_conn.id,
        attempt.is_test,
        Some(&person.actor),
        now,
    )
    .await;
    let _ = store::append_event(
        &mut tx,
        org_id,
        "sso.signed_in",
        Some(live_conn.id),
        &person.actor,
        &json!({
            "connection_id": live_conn.id,
            "actor": person.actor,
            "is_test": attempt.is_test,
        }),
        now,
    )
    .await;
    if tx.commit().await.is_err() {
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
    if !attempt.is_test {
        let session_cookie = format!(
            "{}={session_token}; Path=/; HttpOnly; SameSite=Lax; Max-Age={session_seconds}{}",
            auth::COOKIE,
            if secure { "; Secure" } else { "" }
        );
        res.headers_mut().append(
            header::SET_COOKIE,
            HeaderValue::from_str(&session_cookie).expect("cookie is ASCII"),
        );
    }
    res.headers_mut()
        .append(header::SET_COOKIE, clear_bind_cookie(secure));
    res
}

async fn record_attempt_outcome(
    state: &AppState,
    org_id: Uuid,
    conn_id: Uuid,
    attempt_id: Uuid,
    outcome: &str,
    email: Option<&str>,
) {
    if let Ok(mut tx) = state.store.begin(org_id).await {
        let now = (state.clock)();
        let _ = db::finish_attempt(&mut tx, attempt_id, outcome, email).await;
        let _ = db::record_failure(&mut tx, conn_id, outcome, now).await;
        let _ = tx.commit().await;
    }
}
