//! The vendor portal's front door: asking for a sign-in link, opening one,
//! and the portal session that runs `portal.*` commands.
//!
//! - A vendor contact signs in with a link emailed to an address a person
//!   at the company added (`vendor.contact_add`). Asking answers the same
//!   whatever the address, and the mail goes out in the background.
//! - Links open once: an invitation lasts 7 days, a link asked for on the
//!   front page 30 minutes. Like the company app's, the token travels after
//!   `#` and is posted by the page, so mail scanners can't use it up. Only
//!   SHA-256 hashes are stored.
//! - Asking is rate-limited per address and per client address.
//! - A portal session has its own cookie (`payvy_portal_session`, path
//!   `/portal`), lasts at most 12 hours, ends after an hour idle, and carries
//!   `(org_id, vendor_id, contact_id)` and nothing else. It authenticates
//!   only `/portal/api/commands/*`, never `/api` or `/mcp`; a person's
//!   cookie or an API key never authenticates the portal.
//! - Every check is repeated on each request: the contact still live and
//!   allowed in, the company's portal on (`payvy_store::portal::scope`).

use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::{Json, Router, routing::post};
use chrono::Duration;
use payvy_store::portal::{self as store_portal, LinkKind, NotOpened, OpenPortalLink};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::auth::{CLIENT_HEADER, random_token};
use crate::commands::{self, Mode};
use crate::oauth::{RateLimiter, client_addr};
use crate::{Actor, AppState, hash_key};

pub const COOKIE: &str = "payvy_portal_session";
/// Every portal page and API path is under this, on `PAYVY_PORTAL_URL`.
pub const PATH: &str = "/portal";
pub const SIGN_IN_MINUTES: i64 = 30;
pub const INVITE_DAYS: i64 = 7;
pub const SESSION_HOURS: i64 = 12;
pub const IDLE_MINUTES: i64 = 60;
/// Sign-in links asked for per address, and requests per client address,
/// in the limiter's 15-minute window.
const PER_ADDRESS: usize = 5;
const PER_CLIENT: usize = 30;
/// At most this many companies' links for one address per request.
const MAX_LINKS: usize = 10;

const SENT: &str = "If that address can sign in to a vendor portal, a link is on its way. It works once, for 30 minutes.";

/// The vendor portal on this server.
pub struct Portal {
    /// Where vendors open the portal (`PAYVY_PORTAL_URL`, else
    /// `PAYVY_PUBLIC_URL`): scheme and host only. Pages are under `/portal`.
    pub url: String,
    limiter: RateLimiter,
}

impl Portal {
    /// `url` is an origin: `https://vendors.example.com`, no path.
    pub fn new(url: &str) -> anyhow::Result<Self> {
        let url = url.trim().trim_end_matches('/');
        let parsed = reqwest::Url::parse(url)
            .map_err(|e| anyhow::anyhow!("PAYVY_PORTAL_URL: {url:?} is not a URL: {e}"))?;
        anyhow::ensure!(
            matches!(parsed.scheme(), "https" | "http")
                && parsed.host_str().is_some()
                && parsed.path() == "/"
                && parsed.query().is_none()
                && parsed.fragment().is_none()
                && parsed.username().is_empty()
                && parsed.password().is_none(),
            "PAYVY_PORTAL_URL: {url:?} must be a scheme and host only, like https://vendors.example.com (the portal is served under /portal)"
        );
        Ok(Self {
            url: url.to_owned(),
            limiter: RateLimiter::default(),
        })
    }

    pub fn sign_in_page(&self) -> String {
        format!("{}{PATH}/sign-in", self.url)
    }

    pub(crate) fn link(&self, token: &str) -> String {
        format!("{}#token={token}", self.sign_in_page())
    }

    fn secure(&self) -> bool {
        self.url.starts_with("https://")
    }
}

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/portal/auth/link", post(send_link))
        .route(
            "/portal/auth/session",
            post(start_session).get(current).delete(end_session),
        )
        // `run_command` reads the body itself, after the session check, with
        // its own limit.
        .route("/portal/api/commands/{name}", post(run_command))
}

fn error(status: StatusCode, code: &str, message: &str) -> Response {
    let mut res = (
        status,
        Json(json!({ "error": { "code": code, "message": message } })),
    )
        .into_response();
    no_store(&mut res);
    res
}

fn no_store(res: &mut Response) {
    res.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
}

fn not_configured() -> Response {
    error(
        StatusCode::NOT_FOUND,
        "not_configured",
        "The vendor portal isn't available on this server.",
    )
}

fn internal(e: anyhow::Error) -> Response {
    tracing::error!("portal: {e:#}");
    error(
        StatusCode::INTERNAL_SERVER_ERROR,
        "internal",
        "Something went wrong.",
    )
}

fn signed_out() -> Response {
    error(StatusCode::UNAUTHORIZED, "signed_out", "Not signed in.")
}

/// The portal, and the sender its mail goes through.
fn configured(
    state: &AppState,
) -> Option<(std::sync::Arc<Portal>, std::sync::Arc<crate::auth::Auth>)> {
    Some((state.portal.clone()?, state.auth.clone()?))
}

/// One email address: trimmed, lowercase, plausibly deliverable.
pub(crate) fn normalize_email(raw: &str) -> Option<String> {
    let email = raw.trim().to_lowercase();
    if email.len() > 320 || email.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return None;
    }
    let (local, domain) = email.split_once('@')?;
    if local.is_empty() || domain.contains('@') || !domain.contains('.') {
        return None;
    }
    Some(email)
}

#[derive(Deserialize)]
struct LinkRequest {
    email: String,
}

async fn send_link(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<LinkRequest>,
) -> Response {
    let Some((portal, auth)) = configured(&state) else {
        return not_configured();
    };
    let Some(email) = normalize_email(&body.email) else {
        return error(
            StatusCode::BAD_REQUEST,
            "invalid",
            "That doesn't look like an email address.",
        );
    };
    let now = (state.clock)();
    if !portal.limiter.check(
        &format!("client:{}", client_addr(&headers)),
        now,
        PER_CLIENT,
    ) {
        return error(
            StatusCode::TOO_MANY_REQUESTS,
            "rate_limited",
            "Too many requests. Wait a few minutes and try again.",
        );
    }
    let email_hash = hash_key(&email);
    // Counted for every address, known or not, so the limit says nothing
    // about which addresses are contacts.
    if portal
        .limiter
        .check(&format!("address:{email_hash}"), now, PER_ADDRESS)
        && let Err(e) = email_links(&state, &portal, &auth, &email, &email_hash).await
    {
        return internal(e);
    }
    let mut res = (StatusCode::ACCEPTED, Json(json!({ "message": SENT }))).into_response();
    no_store(&mut res);
    res
}

/// One sign-in link per company and vendor where the address is a live
/// contact with portal access and the company's portal is on. Mail goes out
/// in the background, so the answer takes about as long either way.
async fn email_links(
    state: &AppState,
    portal: &Portal,
    auth: &std::sync::Arc<crate::auth::Auth>,
    email: &str,
    email_hash: &str,
) -> anyhow::Result<()> {
    let now = (state.clock)();
    let routes = state.store.portal_routes(email_hash).await?;
    for (org, contact_id) in routes.into_iter().take(MAX_LINKS) {
        let mut tx = state.store.begin(org).await?;
        let Some(contact) = store_portal::lock_contact(&mut tx, contact_id, now).await? else {
            continue;
        };
        if contact.email != email
            || store_portal::scope(&mut tx, org, contact.vendor_id, contact.id)
                .await?
                .is_none()
        {
            continue;
        }
        let (company, vendor, from_name, reply_to) =
            sender_details(&mut tx, org, contact.vendor_id).await?;
        let token = random_token()?;
        store_portal::insert_link(
            &mut tx,
            &store_portal::NewLink {
                token_hash: &hash_key(&token),
                kind: LinkKind::SignIn,
                org_id: org,
                vendor_id: contact.vendor_id,
                contact_id: contact.id,
                at: now,
                expires_at: now + Duration::minutes(SIGN_IN_MINUTES),
            },
        )
        .await?;
        tx.commit().await?;
        let link = portal.link(&token);
        let sign_in_page = portal.sign_in_page();
        let mail = crate::emails::portal_sign_in(&crate::emails::PortalLink {
            to: email,
            name: &contact.name,
            company: &company,
            vendor: &vendor,
            link: &link,
            sign_in_page: &sign_in_page,
            from_name: &from_name,
            reply_to: reply_to.as_deref(),
            lasts: "30 minutes",
        });
        let auth = auth.clone();
        tokio::spawn(async move {
            if let Err(e) = auth.mailer.send(mail).await {
                tracing::error!("portal sign-in mail not sent: {e:#}");
            }
        });
    }
    Ok(())
}

/// (company name, vendor name, sender name, reply-to) for a portal mail.
pub(crate) async fn sender_details(
    tx: &mut payvy_store::Tx,
    org: uuid::Uuid,
    vendor: uuid::Uuid,
) -> anyhow::Result<(String, String, String, Option<String>)> {
    let company = payvy_store::organization(tx, org)
        .await?
        .ok_or_else(|| anyhow::anyhow!("organization missing"))?
        .name;
    let vendor = payvy_store::get_vendor(tx, vendor)
        .await?
        .ok_or_else(|| anyhow::anyhow!("vendor missing"))?
        .name;
    let settings = store_portal::settings(tx, org).await?;
    let reply_to = payvy_store::remittance_settings(tx, org).await?.reply_to;
    let from_name = settings.sender_name.unwrap_or_else(|| company.clone());
    Ok((company, vendor, from_name, reply_to))
}

#[derive(Deserialize)]
struct SessionRequest {
    token: String,
}

/// Opens an emailed link (an invitation or a sign-in link): a session
/// cookie and who is signed in, or `link_expired` for any link that can't
/// sign in, whatever the reason.
async fn start_session(
    State(state): State<AppState>,
    Json(body): Json<SessionRequest>,
) -> Response {
    let Some((portal, _)) = configured(&state) else {
        return not_configured();
    };
    let now = (state.clock)();
    let session = match random_token() {
        Ok(s) => s,
        Err(e) => return internal(e),
    };
    let opened = state
        .store
        .open_portal_link(&OpenPortalLink {
            link_hash: &hash_key(body.token.trim()),
            session_hash: &hash_key(&session),
            at: now,
            session_expires_at: now + Duration::hours(SESSION_HOURS),
        })
        .await;
    let s = match opened {
        Ok(Ok((s, _))) => s,
        Ok(Err(NotOpened::Invalid | NotOpened::Refused)) => {
            return error(
                StatusCode::UNAUTHORIZED,
                "link_expired",
                "This link has expired or was already used. Ask for a new one.",
            );
        }
        Err(e) => return internal(e),
    };
    let actor = Actor::vendor_contact(s.org_id, s.vendor_id, s.contact_id);
    let mut res = match whoami(&state, &actor).await {
        Ok(body) => Json(body).into_response(),
        Err(e) => return e.into_response(),
    };
    let cookie = format!(
        "{COOKIE}={session}; Path={PATH}; HttpOnly; SameSite=Lax; Max-Age={}{}",
        Duration::hours(SESSION_HOURS).num_seconds(),
        if portal.secure() { "; Secure" } else { "" }
    );
    res.headers_mut().insert(
        header::SET_COOKIE,
        HeaderValue::from_str(&cookie).expect("cookie is ASCII"),
    );
    no_store(&mut res);
    res
}

async fn whoami(state: &AppState, actor: &Actor) -> Result<Value, commands::CommandError> {
    commands::run(
        state,
        actor,
        "portal.whoami",
        json!({}),
        Mode::Commit {
            confirm_token: None,
        },
    )
    .await
    .map(|out| out["result"].clone())
}

fn session_cookie(headers: &HeaderMap) -> Option<String> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|c| c.trim().split_once('='))
        .find(|(k, _)| *k == COOKIE)
        .map(|(_, v)| v.to_owned())
}

/// The vendor contact this request's portal cookie signs in, if any.
async fn signed_in(state: &AppState, headers: &HeaderMap) -> anyhow::Result<Option<Actor>> {
    let Some(token) = session_cookie(headers) else {
        return Ok(None);
    };
    let s = state
        .store
        .portal_session(
            &hash_key(&token),
            (state.clock)(),
            Duration::minutes(IDLE_MINUTES),
        )
        .await?;
    Ok(s.map(|s| Actor::vendor_contact(s.org_id, s.vendor_id, s.contact_id)))
}

async fn current(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if state.portal.is_none() {
        return not_configured();
    }
    match signed_in(&state, &headers).await {
        Ok(Some(actor)) => match whoami(&state, &actor).await {
            Ok(body) => {
                let mut res = Json(body).into_response();
                no_store(&mut res);
                res
            }
            Err(e) => e.into_response(),
        },
        Ok(None) => signed_out(),
        Err(e) => internal(e),
    }
}

async fn end_session(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Some(token) = session_cookie(&headers)
        && let Err(e) = state
            .store
            .end_portal_session(&hash_key(&token), (state.clock)())
            .await
    {
        return internal(e);
    }
    let mut res = StatusCode::NO_CONTENT.into_response();
    res.headers_mut().insert(
        header::SET_COOKIE,
        HeaderValue::from_static(
            "payvy_portal_session=; Path=/portal; HttpOnly; SameSite=Lax; Max-Age=0",
        ),
    );
    res
}

/// A 25 MB document arrives as about 34 MB of base64 in JSON, like
/// `/api/commands`.
const MAX_BODY: usize = 36 * 1024 * 1024;

async fn read_body(body: axum::body::Body) -> Result<RunBody, Box<Response>> {
    let bytes = axum::body::to_bytes(body, MAX_BODY).await.map_err(|_| {
        Box::new(error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "too_large",
            "That request is too large.",
        ))
    })?;
    serde_json::from_slice(&bytes).map_err(|e| {
        Box::new(error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_input",
            &format!("the request isn't valid JSON: {e}"),
        ))
    })
}

#[derive(Deserialize)]
struct RunBody {
    #[serde(default = "empty_object")]
    input: Value,
}

fn empty_object() -> Value {
    json!({})
}

/// Runs a `portal.*` command as the signed-in vendor contact, or with a
/// vendor API key (`Authorization: Bearer pvk_...`). The cookie path needs
/// the `x-payvy-client` header, which a cross-site form can't add; a bearer
/// key is not a cookie, so it does not.
async fn run_command(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(name): Path<String>,
    body: axum::body::Body,
) -> Response {
    if state.portal.is_none() {
        return not_configured();
    }
    let bearer = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "));
    let actor = if let Some(token) = bearer {
        if crate::vendor_key_org(token).is_none() {
            return signed_out();
        }
        match crate::actor_for_vendor_key(&state, token).await {
            crate::VendorKeyLookup::Actor(actor) => *actor,
            crate::VendorKeyLookup::RateLimited => {
                return error(
                    StatusCode::TOO_MANY_REQUESTS,
                    "rate_limited",
                    "Too many requests with this vendor API key. Wait a few minutes and try again.",
                );
            }
            crate::VendorKeyLookup::Refused => return signed_out(),
        }
    } else {
        if !headers.contains_key(CLIENT_HEADER) {
            return error(
                StatusCode::FORBIDDEN,
                "client_header",
                "Portal calls need the x-payvy-client header.",
            );
        }
        match signed_in(&state, &headers).await {
            Ok(Some(actor)) => actor,
            Ok(None) => return signed_out(),
            Err(e) => return internal(e),
        }
    };
    // Read only once signed in: an invoice upload is a large body, so the
    // limit is the company app's, and nobody signed out gets to send one.
    let body = match read_body(body).await {
        Ok(body) => body,
        Err(res) => return *res,
    };
    match commands::run(
        &state,
        &actor,
        &name,
        body.input,
        Mode::Commit {
            confirm_token: None,
        },
    )
    .await
    {
        Ok(out) => {
            let mut res = Json(out).into_response();
            no_store(&mut res);
            res
        }
        Err(e) => e.into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::{Portal, normalize_email};

    #[test]
    fn the_portal_url_is_an_origin() {
        assert_eq!(
            Portal::new("https://vendors.example.com/").unwrap().url,
            "https://vendors.example.com"
        );
        assert_eq!(
            Portal::new("https://app.example.com")
                .unwrap()
                .sign_in_page(),
            "https://app.example.com/portal/sign-in"
        );
        for bad in [
            "vendors.example.com",
            "https://app.example.com/portal",
            "https://app.example.com/?x=1",
            "ftp://app.example.com",
            "https://user:pw@app.example.com",
        ] {
            assert!(Portal::new(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn addresses_are_lowercased_and_checked() {
        assert_eq!(
            normalize_email(" Pat@Vendor.Example ").as_deref(),
            Some("pat@vendor.example")
        );
        for bad in [
            "",
            "pat",
            "@vendor.example",
            "pat@vendor",
            "a b@c.d",
            "a@b@c.d",
        ] {
            assert!(normalize_email(bad).is_none(), "{bad}");
        }
    }
}
