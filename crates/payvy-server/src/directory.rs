//! Organisation directory client trait, HTTP implementation, in-memory fake
//! for tests, and bounded membership-check cache.
//!
//! The directory is the upstream source of truth for organisation membership,
//! whether this application is enabled for an organisation, member lists, and
//! (in a follow-up) organisation invitations and seats.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use chrono::{DateTime, Utc};
use payvy_domain::directory::{
    DirectoryError, DirectoryMember, DirectoryMembersPage, DirectoryOrganisation, DirectoryRole,
    InviteOutcome, SeatOutcome, SeatRefusal,
};
use serde::Deserialize;
use uuid::Uuid;

use crate::oidc;

/// How long a positive membership check is cached (5 minutes).
pub const MEMBERSHIP_CACHE_TTL_SECS: i64 = 5 * 60;
const MEMBERSHIP_CACHE_MAX_ENTRIES: usize = 4096;
/// How long a per-company member list is cached for command previews (60 seconds).
pub const MEMBER_LIST_CACHE_TTL_SECS: i64 = 60;
const MEMBER_LIST_CACHE_MAX_ORGS: usize = 512;
pub const MEMBER_LIST_CACHE_MAX_MEMBERS_PER_ORG: usize = 2_000;
const MAX_DIRECTORY_RESPONSE_BYTES: usize = 2 * 1024 * 1024;

pub type DirFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, DirectoryError>> + Send + 'a>>;

/// Generic upstream organisation directory interface.
pub trait OrganisationDirectory: Send + Sync {
    /// Lists every organisation a subject belongs to (with role and `app_enabled`).
    fn list_organisations<'a>(&'a self, sub: &'a str) -> DirFuture<'a, Vec<DirectoryOrganisation>>;

    /// Confirms whether `sub` is currently a member of `organisation_id`, returning
    /// their role and whether this application is enabled for the organisation.
    fn check_membership<'a>(
        &'a self,
        sub: &'a str,
        organisation_id: Uuid,
    ) -> DirFuture<'a, DirectoryOrganisation>;

    /// Pages through the active, email-verified members of `organisation_id`.
    fn list_members<'a>(
        &'a self,
        organisation_id: Uuid,
        cursor: Option<&'a str>,
        limit: u32,
    ) -> DirFuture<'a, DirectoryMembersPage>;

    /// Seam for directory-backed invitations: invites `email` into `organisation_id`
    /// on behalf of `inviter_sub`.
    fn invite_member<'a>(
        &'a self,
        organisation_id: Uuid,
        inviter_sub: &'a str,
        email: &'a str,
        open_url: Option<&'a str>,
    ) -> DirFuture<'a, InviteOutcome>;

    /// Seam for directory-backed seats: adds a paid seat for `sub` in `organisation_id`
    /// when the organisation's seat count does not already cover its members.
    fn add_seat<'a>(&'a self, organisation_id: Uuid, sub: &'a str) -> DirFuture<'a, SeatOutcome>;
}

// ── HTTP implementation ─────────────────────────────────────────────────────

/// Default relative path templates for the HTTP organisation directory.
pub const DEFAULT_ORGANISATIONS_PATH: &str = "/organisations";
pub const DEFAULT_MEMBERS_PATH: &str = "/organisations/{organisation_id}/members";
pub const DEFAULT_INVITATIONS_PATH: &str = "/invitations";
pub const DEFAULT_SEATS_PATH: &str = "/seats";

/// Configurable relative path templates resolved against `PAYVY_DIRECTORY_URL`.
///
/// No vendor-specific routes are hard-coded; deployments override these via
/// environment variables when their directory uses different paths.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirectoryPaths {
    pub organisations: String,
    pub members: String,
    pub invitations: String,
    pub seats: String,
}

impl Default for DirectoryPaths {
    fn default() -> Self {
        Self {
            organisations: DEFAULT_ORGANISATIONS_PATH.to_owned(),
            members: DEFAULT_MEMBERS_PATH.to_owned(),
            invitations: DEFAULT_INVITATIONS_PATH.to_owned(),
            seats: DEFAULT_SEATS_PATH.to_owned(),
        }
    }
}

impl DirectoryPaths {
    pub fn validate(&self) -> anyhow::Result<()> {
        validate_relative_path("PAYVY_DIRECTORY_ORGANISATIONS_PATH", &self.organisations)?;
        validate_relative_path("PAYVY_DIRECTORY_MEMBERS_PATH", &self.members)?;
        anyhow::ensure!(
            self.members.contains("{organisation_id}"),
            "PAYVY_DIRECTORY_MEMBERS_PATH must contain the {{organisation_id}} placeholder"
        );
        validate_relative_path("PAYVY_DIRECTORY_INVITATIONS_PATH", &self.invitations)?;
        validate_relative_path("PAYVY_DIRECTORY_SEATS_PATH", &self.seats)?;
        Ok(())
    }
}

fn validate_relative_path(name: &str, raw: &str) -> anyhow::Result<()> {
    let trimmed = raw.trim();
    anyhow::ensure!(
        trimmed == raw
            && trimmed.starts_with('/')
            && !trimmed.starts_with("//")
            && !trimmed.chars().any(|c| c.is_control() || c.is_whitespace())
            && !trimmed.contains('?')
            && !trimmed.contains('#')
            && !trimmed.contains(".."),
        "{name} must be a clean relative path starting with '/'"
    );
    Ok(())
}

/// HTTP implementation of [`OrganisationDirectory`].
///
/// Authenticates every call with HTTP Basic using the configured client ID and
/// secret, enforces HTTPS (loopback HTTP allowed in debug builds), resolves and
/// checks target IPs before connecting, never follows redirects, and bounds
/// response sizes. Never logs credentials or upstream response bodies.
#[derive(Clone)]
pub struct HttpOrganisationDirectory {
    base_url: String,
    basic_auth: Arc<str>,
    paths: DirectoryPaths,
}

impl HttpOrganisationDirectory {
    pub fn new(base_url: &str, client_id: &str, client_secret: &str) -> anyhow::Result<Self> {
        Self::with_paths(
            base_url,
            client_id,
            client_secret,
            DirectoryPaths::default(),
        )
    }

    pub fn with_paths(
        base_url: &str,
        client_id: &str,
        client_secret: &str,
        paths: DirectoryPaths,
    ) -> anyhow::Result<Self> {
        let base_url = base_url.trim().trim_end_matches('/').to_owned();
        oidc::validate_endpoint_url(&base_url, cfg!(debug_assertions))
            .map_err(|e| anyhow::anyhow!("invalid directory URL: {e}"))?;
        paths.validate()?;
        let basic = STANDARD.encode(format!("{client_id}:{client_secret}"));
        Ok(Self {
            base_url,
            basic_auth: format!("Basic {basic}").into(),
            paths,
        })
    }

    async fn get_json(&self, url: &str) -> Result<(reqwest::StatusCode, Vec<u8>), DirectoryError> {
        let (shape, addr) = oidc::resolve_checked_url(url)
            .await
            .map_err(|_| DirectoryError::Unavailable)?;
        let client = oidc::pinned_client(&shape, addr).map_err(|_| DirectoryError::Unavailable)?;
        let resp = client
            .get(url)
            .header(reqwest::header::AUTHORIZATION, self.basic_auth.as_ref())
            .header(reqwest::header::ACCEPT, "application/json")
            .send()
            .await
            .map_err(|_| DirectoryError::Unavailable)?;
        read_directory_response(resp).await
    }

    async fn post_json<B: serde::Serialize + ?Sized>(
        &self,
        url: &str,
        body: &B,
    ) -> Result<(reqwest::StatusCode, Vec<u8>), DirectoryError> {
        let (shape, addr) = oidc::resolve_checked_url(url)
            .await
            .map_err(|_| DirectoryError::Unavailable)?;
        let client = oidc::pinned_client(&shape, addr).map_err(|_| DirectoryError::Unavailable)?;
        let resp = client
            .post(url)
            .header(reqwest::header::AUTHORIZATION, self.basic_auth.as_ref())
            .header(reqwest::header::ACCEPT, "application/json")
            .json(body)
            .send()
            .await
            .map_err(|_| DirectoryError::Unavailable)?;
        read_directory_response(resp).await
    }
}

async fn read_directory_response(
    mut resp: reqwest::Response,
) -> Result<(reqwest::StatusCode, Vec<u8>), DirectoryError> {
    let status = resp.status();
    if resp
        .content_length()
        .is_some_and(|len| len as usize > MAX_DIRECTORY_RESPONSE_BYTES)
    {
        return Err(DirectoryError::Unavailable);
    }
    let mut buf = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|_| DirectoryError::Unavailable)?
    {
        if buf.len() + chunk.len() > MAX_DIRECTORY_RESPONSE_BYTES {
            return Err(DirectoryError::Unavailable);
        }
        buf.extend_from_slice(&chunk);
    }
    Ok((status, buf))
}

#[derive(Deserialize)]
struct ErrorBody {
    #[serde(default)]
    error: Option<String>,
}

fn map_error(status: reqwest::StatusCode, body: &[u8]) -> DirectoryError {
    let code = serde_json::from_slice::<ErrorBody>(body)
        .ok()
        .and_then(|e| e.error)
        .unwrap_or_default();
    match status.as_u16() {
        401 => DirectoryError::Unauthorized,
        403 => match code.as_str() {
            "not_a_member" => DirectoryError::NotMember,
            "app_not_enabled" => DirectoryError::AppNotEnabled,
            "signin_required" => DirectoryError::SignInRequired,
            "seats_not_allowed" => DirectoryError::SeatRefused(SeatRefusal::SeatsNotAllowed),
            _ => DirectoryError::Forbidden,
        },
        409 => match code.as_str() {
            "seat_limit_reached" => DirectoryError::SeatRefused(SeatRefusal::SeatLimitReached),
            "no_payment_method" => DirectoryError::SeatRefused(SeatRefusal::NoPaymentMethod),
            "no_subscription" => DirectoryError::SeatRefused(SeatRefusal::NoSubscription),
            "subscription_past_due" => {
                DirectoryError::SeatRefused(SeatRefusal::SubscriptionPastDue)
            }
            _ => DirectoryError::Unavailable,
        },
        429 => DirectoryError::RateLimited,
        // Bare 404 or any other unexpected status is treated as unavailable so
        // a misconfigured route or proxy error never revokes anyone.
        _ => DirectoryError::Unavailable,
    }
}

#[derive(Deserialize)]
struct OrganisationsResponse {
    organisations: Vec<DirectoryOrganisation>,
}

#[derive(Deserialize)]
struct MembersResponse {
    organisation_id: Uuid,
    members: Vec<DirectoryMember>,
    #[serde(default)]
    next_cursor: Option<String>,
    #[serde(default)]
    has_more: Option<bool>,
    #[serde(default)]
    total: Option<usize>,
}

impl OrganisationDirectory for HttpOrganisationDirectory {
    fn list_organisations<'a>(&'a self, sub: &'a str) -> DirFuture<'a, Vec<DirectoryOrganisation>> {
        Box::pin(async move {
            let mut url =
                reqwest::Url::parse(&format!("{}{}", self.base_url, self.paths.organisations))
                    .map_err(|_| DirectoryError::Unavailable)?;
            url.query_pairs_mut().append_pair("sub", sub);
            let (status, body) = self.get_json(url.as_str()).await?;
            if !status.is_success() {
                return Err(map_error(status, &body));
            }
            let parsed: OrganisationsResponse =
                serde_json::from_slice(&body).map_err(|_| DirectoryError::Unavailable)?;
            Ok(parsed.organisations)
        })
    }

    fn check_membership<'a>(
        &'a self,
        sub: &'a str,
        organisation_id: Uuid,
    ) -> DirFuture<'a, DirectoryOrganisation> {
        Box::pin(async move {
            let mut url =
                reqwest::Url::parse(&format!("{}{}", self.base_url, self.paths.organisations))
                    .map_err(|_| DirectoryError::Unavailable)?;
            url.query_pairs_mut()
                .append_pair("sub", sub)
                .append_pair("organisation_id", &organisation_id.to_string());
            let (status, body) = self.get_json(url.as_str()).await?;
            if !status.is_success() {
                return Err(map_error(status, &body));
            }
            let parsed: OrganisationsResponse =
                serde_json::from_slice(&body).map_err(|_| DirectoryError::Unavailable)?;
            // Only an explicit `403 {"error":"not_a_member"}` removes a person;
            // an unexpected 200 omitting the requested organisation is treated
            // as unavailable.
            parsed
                .organisations
                .into_iter()
                .find(|o| o.organisation_id == organisation_id)
                .ok_or(DirectoryError::Unavailable)
        })
    }

    fn list_members<'a>(
        &'a self,
        organisation_id: Uuid,
        cursor: Option<&'a str>,
        limit: u32,
    ) -> DirFuture<'a, DirectoryMembersPage> {
        Box::pin(async move {
            let path = self
                .paths
                .members
                .replace("{organisation_id}", &organisation_id.to_string());
            let mut url = reqwest::Url::parse(&format!("{}{path}", self.base_url))
                .map_err(|_| DirectoryError::Unavailable)?;
            {
                let mut q = url.query_pairs_mut();
                q.append_pair("limit", &limit.clamp(1, 500).to_string());
                if let Some(c) = cursor {
                    q.append_pair("cursor", c);
                }
            }
            let (status, body) = self.get_json(url.as_str()).await?;
            if !status.is_success() {
                return Err(map_error(status, &body));
            }
            let parsed: MembersResponse =
                serde_json::from_slice(&body).map_err(|_| DirectoryError::Unavailable)?;
            if parsed.organisation_id != organisation_id {
                return Err(DirectoryError::Unavailable);
            }
            Ok(DirectoryMembersPage {
                organisation_id: parsed.organisation_id,
                members: parsed.members,
                next_cursor: parsed.next_cursor,
                has_more: parsed.has_more,
                total: parsed.total,
            })
        })
    }

    fn invite_member<'a>(
        &'a self,
        organisation_id: Uuid,
        inviter_sub: &'a str,
        email: &'a str,
        open_url: Option<&'a str>,
    ) -> DirFuture<'a, InviteOutcome> {
        Box::pin(async move {
            let url = format!("{}{}", self.base_url, self.paths.invitations);
            let payload = serde_json::json!({
                "organisation_id": organisation_id,
                "inviter_sub": inviter_sub,
                "email": email,
                "role": "member",
                "open_url": open_url,
            });
            let (status, body) = self.post_json(&url, &payload).await?;
            if !status.is_success() {
                return Err(map_error(status, &body));
            }
            serde_json::from_slice(&body).map_err(|_| DirectoryError::Unavailable)
        })
    }

    fn add_seat<'a>(&'a self, organisation_id: Uuid, sub: &'a str) -> DirFuture<'a, SeatOutcome> {
        Box::pin(async move {
            let url = format!("{}{}", self.base_url, self.paths.seats);
            let payload = serde_json::json!({
                "organisation_id": organisation_id,
                "sub": sub,
            });
            let (status, body) = self.post_json(&url, &payload).await?;
            if !status.is_success() {
                return Err(map_error(status, &body));
            }
            serde_json::from_slice(&body).map_err(|_| DirectoryError::Unavailable)
        })
    }
}

// ── Complete member-list paging helper ──────────────────────────────────────

pub const MEMBERS_PAGE_LIMIT: u32 = 200;
const MAX_MEMBER_PAGES: usize = 1000;

/// Result of paging through every member of a directory organisation.
#[derive(Debug)]
pub enum FetchMembersOutcome {
    Members(Vec<DirectoryMember>),
    AppNotEnabled,
    PagingError(&'static str),
    DirectoryError(DirectoryError),
}

/// Pages through every active member of `directory_org_id`, aborting on any
/// page error, mismatched `organisation_id`, missing `next_cursor` when
/// `has_more` is true, empty cursor, empty intermediate page, cursor loop,
/// truncated `total`, or exceeding the page cap.
pub async fn fetch_all_members(
    dir: &dyn OrganisationDirectory,
    directory_org_id: Uuid,
) -> FetchMembersOutcome {
    let mut members = Vec::new();
    let mut seen_subs = HashSet::new();
    let mut seen_cursors = HashSet::new();
    let mut cursor: Option<String> = None;
    let mut expected_total: Option<usize> = None;
    let mut pages = 0usize;

    loop {
        pages += 1;
        if pages > MAX_MEMBER_PAGES {
            return FetchMembersOutcome::PagingError("max_pages_exceeded");
        }
        match dir
            .list_members(directory_org_id, cursor.as_deref(), MEMBERS_PAGE_LIMIT)
            .await
        {
            Ok(page) => {
                if page.organisation_id != directory_org_id {
                    return FetchMembersOutcome::PagingError("mismatched_organisation_id");
                }
                if let Some(total) = page.total {
                    expected_total = Some(expected_total.map_or(total, |prev| prev.max(total)));
                }
                if page.has_more == Some(true)
                    && page
                        .next_cursor
                        .as_deref()
                        .is_none_or(|c| c.trim().is_empty())
                {
                    return FetchMembersOutcome::PagingError("missing_next_cursor");
                }
                if let Some(ref raw_next) = page.next_cursor {
                    if raw_next.trim().is_empty() {
                        return FetchMembersOutcome::PagingError("empty_cursor");
                    }
                    if page.members.is_empty() {
                        return FetchMembersOutcome::PagingError("empty_intermediate_page");
                    }
                    if !seen_cursors.insert(raw_next.clone()) {
                        return FetchMembersOutcome::PagingError("cursor_loop");
                    }
                }
                for m in page.members {
                    if seen_subs.insert(m.sub.clone()) {
                        members.push(m);
                    }
                }
                match page.next_cursor {
                    Some(next) => cursor = Some(next),
                    None => break,
                }
            }
            Err(DirectoryError::AppNotEnabled) => return FetchMembersOutcome::AppNotEnabled,
            Err(e) => return FetchMembersOutcome::DirectoryError(e),
        }
    }

    if let Some(total) = expected_total
        && seen_subs.len() < total
    {
        return FetchMembersOutcome::PagingError("truncated_total");
    }

    FetchMembersOutcome::Members(members)
}

/// Fetches a company's full directory member list using the 60-second
/// per-company preview cache. Only preview paths should use this helper;
/// commit and reconciliation paths must always call [`fetch_all_members`] live.
pub async fn fetch_all_members_cached(
    dir: &dyn OrganisationDirectory,
    cache: &MembershipCache,
    org_id: Uuid,
    directory_org_id: Uuid,
    now: DateTime<Utc>,
) -> FetchMembersOutcome {
    if let Some(members) = cache.get_members(org_id, directory_org_id, now) {
        return FetchMembersOutcome::Members(members);
    }
    let outcome = fetch_all_members(dir, directory_org_id).await;
    if let FetchMembersOutcome::Members(ref members) = outcome {
        cache.put_members(org_id, directory_org_id, members.clone(), now);
    }
    outcome
}

// ── Membership re-check cache (5-minute TTL) + preview member-list cache (60s) ─

#[derive(Clone)]
struct CachedMembership {
    org: DirectoryOrganisation,
    checked_at: DateTime<Utc>,
}

#[derive(Clone)]
struct CachedMemberList {
    directory_organisation_id: Uuid,
    members: Vec<DirectoryMember>,
    fetched_at: DateTime<Utc>,
}

/// Bounded in-memory cache of positive `(payvy_org_id, sub)` directory
/// membership checks (5-minute TTL) and per-company member lists used by
/// command previews (60-second TTL). Entries expire against the injected clock
/// and are invalidated immediately on membership webhooks or revocations.
#[derive(Clone, Default)]
pub struct MembershipCache {
    inner: Arc<Mutex<HashMap<(Uuid, String), CachedMembership>>>,
    member_lists: Arc<Mutex<HashMap<Uuid, CachedMemberList>>>,
}

impl MembershipCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn get(
        &self,
        org_id: Uuid,
        sub: &str,
        now: DateTime<Utc>,
    ) -> Option<DirectoryOrganisation> {
        let guard = self.inner.lock().unwrap();
        let entry = guard.get(&(org_id, sub.to_owned()))?;
        if (now - entry.checked_at).num_seconds() < MEMBERSHIP_CACHE_TTL_SECS {
            Some(entry.org.clone())
        } else {
            None
        }
    }

    pub fn put(&self, org_id: Uuid, sub: &str, org: DirectoryOrganisation, now: DateTime<Utc>) {
        let mut guard = self.inner.lock().unwrap();
        if guard.len() >= MEMBERSHIP_CACHE_MAX_ENTRIES
            && !guard.contains_key(&(org_id, sub.to_owned()))
        {
            guard.clear();
        }
        guard.insert(
            (org_id, sub.to_owned()),
            CachedMembership {
                org,
                checked_at: now,
            },
        );
    }

    pub fn get_members(
        &self,
        org_id: Uuid,
        directory_organisation_id: Uuid,
        now: DateTime<Utc>,
    ) -> Option<Vec<DirectoryMember>> {
        let guard = self.member_lists.lock().unwrap();
        let entry = guard.get(&org_id)?;
        if entry.directory_organisation_id == directory_organisation_id
            && (now - entry.fetched_at).num_seconds() < MEMBER_LIST_CACHE_TTL_SECS
        {
            Some(entry.members.clone())
        } else {
            None
        }
    }

    pub fn put_members(
        &self,
        org_id: Uuid,
        directory_organisation_id: Uuid,
        members: Vec<DirectoryMember>,
        now: DateTime<Utc>,
    ) {
        if members.len() > MEMBER_LIST_CACHE_MAX_MEMBERS_PER_ORG {
            return;
        }
        let mut guard = self.member_lists.lock().unwrap();
        if guard.len() >= MEMBER_LIST_CACHE_MAX_ORGS && !guard.contains_key(&org_id) {
            guard.clear();
        }
        guard.insert(
            org_id,
            CachedMemberList {
                directory_organisation_id,
                members,
                fetched_at: now,
            },
        );
    }

    pub fn invalidate_members(&self, org_id: Uuid) {
        self.member_lists.lock().unwrap().remove(&org_id);
    }

    pub fn invalidate_person(&self, org_id: Uuid, sub: &str) {
        self.inner.lock().unwrap().remove(&(org_id, sub.to_owned()));
        self.member_lists.lock().unwrap().remove(&org_id);
    }

    pub fn invalidate_org(&self, org_id: Uuid) {
        self.inner
            .lock()
            .unwrap()
            .retain(|(oid, _), _| *oid != org_id);
        self.member_lists.lock().unwrap().remove(&org_id);
    }
}

// ── In-memory fake directory for tests ──────────────────────────────────────

/// Recorded call to [`OrganisationDirectory::invite_member`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordedInviteCall {
    pub organisation_id: Uuid,
    pub inviter_sub: String,
    pub email: String,
    pub open_url: Option<String>,
}

/// Recorded call to [`OrganisationDirectory::add_seat`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordedSeatCall {
    pub organisation_id: Uuid,
    pub sub: String,
}

type BeforeHttpHook =
    Arc<dyn Fn(&'static str) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync>;

#[derive(Clone)]
struct FakeOrg {
    name: String,
    app_enabled: bool,
    members: Vec<DirectoryMember>,
    pending_invitations: HashMap<String, (Uuid, DateTime<Utc>)>,
    seat_count: i64,
    max_seats: Option<i64>,
}

#[derive(Default)]
struct FakeDirectoryState {
    orgs: HashMap<Uuid, FakeOrg>,
    per_sub_app_enabled: HashMap<(Uuid, String), bool>,
    outage: bool,
    page_size: Option<usize>,
    /// Optional fault injection: omit `next_cursor` (while optionally setting
    /// `has_more`) after returning `n` pages.
    truncate_after_pages: Option<(usize, bool)>,
    /// Optional fault injection: fail with `Unavailable` on page `n + 1`.
    fail_after_pages: Option<usize>,
    /// Optional fault injection for `invite_member`.
    invite_error: Option<DirectoryError>,
    /// Optional fault injection for `add_seat`.
    seat_error: Option<DirectoryError>,
    /// When true, `add_seat` answers `added: false` (seat count already covers members).
    seat_already_covered: bool,
    /// Optional hook invoked right before executing a fake HTTP call (e.g. to
    /// assert no Postgres advisory lock is held across outbound HTTP).
    before_http_hook: Option<BeforeHttpHook>,
    check_calls: usize,
    list_members_calls: usize,
    invite_calls: Vec<RecordedInviteCall>,
    seat_calls: Vec<RecordedSeatCall>,
    call_log: Vec<&'static str>,
}

/// In-memory fake [`OrganisationDirectory`] for unit and integration tests.
/// Never talks to a real identity provider or directory.
#[derive(Clone, Default)]
pub struct FakeOrganisationDirectory {
    state: Arc<Mutex<FakeDirectoryState>>,
}

impl FakeOrganisationDirectory {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add_org(&self, org_id: Uuid, name: &str, app_enabled: bool) {
        self.state.lock().unwrap().orgs.insert(
            org_id,
            FakeOrg {
                name: name.to_owned(),
                app_enabled,
                members: Vec::new(),
                pending_invitations: HashMap::new(),
                seat_count: 1,
                max_seats: None,
            },
        );
    }

    pub fn set_app_enabled(&self, org_id: Uuid, enabled: bool) {
        if let Some(o) = self.state.lock().unwrap().orgs.get_mut(&org_id) {
            o.app_enabled = enabled;
        }
    }

    /// Overrides `app_enabled` for a single subject's check in `org_id`
    /// without disabling the organisation globally (used in tests).
    pub fn set_member_app_enabled(&self, org_id: Uuid, sub: &str, enabled: bool) {
        self.state
            .lock()
            .unwrap()
            .per_sub_app_enabled
            .insert((org_id, sub.to_owned()), enabled);
    }

    pub fn add_member(
        &self,
        org_id: Uuid,
        sub: &str,
        name: &str,
        email: &str,
        role: DirectoryRole,
        joined_at: DateTime<Utc>,
    ) {
        let mut guard = self.state.lock().unwrap();
        let org = guard
            .orgs
            .get_mut(&org_id)
            .expect("add_org before add_member");
        let normalized_email = email.trim().to_ascii_lowercase();
        org.pending_invitations.remove(&normalized_email);
        org.members.retain(|m| m.sub != sub);
        org.members.push(DirectoryMember {
            sub: sub.to_owned(),
            name: name.to_owned(),
            email: normalized_email,
            role,
            joined_at,
        });
    }

    pub fn remove_member(&self, org_id: Uuid, sub: &str) {
        if let Some(o) = self.state.lock().unwrap().orgs.get_mut(&org_id) {
            o.members.retain(|m| m.sub != sub);
        }
    }

    pub fn set_outage(&self, outage: bool) {
        self.state.lock().unwrap().outage = outage;
    }

    pub fn set_page_size(&self, size: Option<usize>) {
        self.state.lock().unwrap().page_size = size;
    }

    /// Fault injection for tests: stop emitting `next_cursor` after `pages`
    /// pages (optionally still advertising `has_more: true`).
    pub fn set_truncate_after_pages(&self, spec: Option<(usize, bool)>) {
        self.state.lock().unwrap().truncate_after_pages = spec;
    }

    /// Fault injection for tests: return `Unavailable` once `pages` pages have
    /// already been served (e.g. `Some(1)` fails on page 2).
    pub fn set_fail_after_pages(&self, pages: Option<usize>) {
        self.state.lock().unwrap().fail_after_pages = pages;
    }

    /// Fault injection for tests: return `err` on subsequent `invite_member` calls.
    pub fn set_invite_error(&self, err: Option<DirectoryError>) {
        self.state.lock().unwrap().invite_error = err;
    }

    /// Fault injection for tests: return `err` on subsequent `add_seat` calls.
    pub fn set_seat_error(&self, err: Option<DirectoryError>) {
        self.state.lock().unwrap().seat_error = err;
    }

    /// Configures whether `add_seat` reports `added: false` (seat count already
    /// covers every member) or `added: true`.
    pub fn set_seat_already_covered(&self, covered: bool) {
        self.state.lock().unwrap().seat_already_covered = covered;
    }

    pub fn set_max_seats(&self, org_id: Uuid, max_seats: Option<i64>) {
        if let Some(o) = self.state.lock().unwrap().orgs.get_mut(&org_id) {
            o.max_seats = max_seats;
        }
    }

    pub fn set_before_http_hook(&self, hook: Option<BeforeHttpHook>) {
        self.state.lock().unwrap().before_http_hook = hook;
    }

    pub fn check_calls(&self) -> usize {
        self.state.lock().unwrap().check_calls
    }

    pub fn list_members_calls(&self) -> usize {
        self.state.lock().unwrap().list_members_calls
    }

    pub fn invite_calls(&self) -> Vec<RecordedInviteCall> {
        self.state.lock().unwrap().invite_calls.clone()
    }

    pub fn seat_calls(&self) -> Vec<RecordedSeatCall> {
        self.state.lock().unwrap().seat_calls.clone()
    }

    pub fn call_log(&self) -> Vec<&'static str> {
        self.state.lock().unwrap().call_log.clone()
    }
}

impl OrganisationDirectory for FakeOrganisationDirectory {
    fn list_organisations<'a>(&'a self, sub: &'a str) -> DirFuture<'a, Vec<DirectoryOrganisation>> {
        let state = self.state.clone();
        let sub = sub.to_owned();
        Box::pin(async move {
            let hook = state.lock().unwrap().before_http_hook.clone();
            if let Some(h) = hook {
                h("list_organisations").await;
            }
            let mut guard = state.lock().unwrap();
            guard.call_log.push("list_organisations");
            if guard.outage {
                return Err(DirectoryError::Unavailable);
            }
            let mut out = Vec::new();
            for (&org_id, org) in &guard.orgs {
                if let Some(m) = org.members.iter().find(|m| m.sub == sub) {
                    let app_enabled = guard
                        .per_sub_app_enabled
                        .get(&(org_id, sub.clone()))
                        .copied()
                        .unwrap_or(org.app_enabled);
                    out.push(DirectoryOrganisation {
                        organisation_id: org_id,
                        name: org.name.clone(),
                        role: m.role,
                        app_enabled,
                    });
                }
            }
            out.sort_by_key(|a| a.name.to_lowercase());
            Ok(out)
        })
    }

    fn check_membership<'a>(
        &'a self,
        sub: &'a str,
        organisation_id: Uuid,
    ) -> DirFuture<'a, DirectoryOrganisation> {
        let state = self.state.clone();
        let sub = sub.to_owned();
        Box::pin(async move {
            let hook = state.lock().unwrap().before_http_hook.clone();
            if let Some(h) = hook {
                h("check_membership").await;
            }
            let mut guard = state.lock().unwrap();
            guard.call_log.push("check_membership");
            guard.check_calls += 1;
            if guard.outage {
                return Err(DirectoryError::Unavailable);
            }
            let Some(org) = guard.orgs.get(&organisation_id) else {
                return Err(DirectoryError::NotMember);
            };
            let Some(m) = org.members.iter().find(|m| m.sub == sub) else {
                return Err(DirectoryError::NotMember);
            };
            let app_enabled = guard
                .per_sub_app_enabled
                .get(&(organisation_id, sub.clone()))
                .copied()
                .unwrap_or(org.app_enabled);
            Ok(DirectoryOrganisation {
                organisation_id,
                name: org.name.clone(),
                role: m.role,
                app_enabled,
            })
        })
    }

    fn list_members<'a>(
        &'a self,
        organisation_id: Uuid,
        cursor: Option<&'a str>,
        limit: u32,
    ) -> DirFuture<'a, DirectoryMembersPage> {
        let state = self.state.clone();
        let cursor = cursor.map(str::to_owned);
        Box::pin(async move {
            let hook = state.lock().unwrap().before_http_hook.clone();
            if let Some(h) = hook {
                h("list_members").await;
            }
            let mut guard = state.lock().unwrap();
            guard.call_log.push("list_members");
            guard.list_members_calls += 1;
            if guard.outage {
                return Err(DirectoryError::Unavailable);
            }
            let Some(org) = guard.orgs.get(&organisation_id) else {
                return Err(DirectoryError::Unavailable);
            };
            if !org.app_enabled {
                return Err(DirectoryError::AppNotEnabled);
            }
            let start = cursor
                .as_deref()
                .and_then(|c| c.parse::<usize>().ok())
                .unwrap_or(0);
            let page_cap = guard
                .page_size
                .unwrap_or(limit as usize)
                .min(limit.max(1) as usize);
            let page_index = start.checked_div(page_cap).unwrap_or(0);
            if let Some(fail_after) = guard.fail_after_pages
                && page_index >= fail_after
            {
                return Err(DirectoryError::Unavailable);
            }
            let total = org.members.len();
            let end = (start + page_cap).min(total);
            let members = if start < total {
                org.members[start..end].to_vec()
            } else {
                Vec::new()
            };
            let more_exist = end < total;
            let (next_cursor, has_more) = if let Some((trunc_pages, report_has_more)) =
                guard.truncate_after_pages
                && more_exist
                && page_index + 1 >= trunc_pages
            {
                (None, report_has_more.then_some(true))
            } else {
                (more_exist.then(|| end.to_string()), None)
            };
            Ok(DirectoryMembersPage {
                organisation_id,
                members,
                next_cursor,
                has_more,
                total: None,
            })
        })
    }

    fn invite_member<'a>(
        &'a self,
        organisation_id: Uuid,
        inviter_sub: &'a str,
        email: &'a str,
        open_url: Option<&'a str>,
    ) -> DirFuture<'a, InviteOutcome> {
        let state = self.state.clone();
        let inviter_sub = inviter_sub.to_owned();
        let email = email.trim().to_ascii_lowercase();
        let open_url = open_url.map(str::to_owned);
        Box::pin(async move {
            let hook = state.lock().unwrap().before_http_hook.clone();
            if let Some(h) = hook {
                h("invite_member").await;
            }
            let mut guard = state.lock().unwrap();
            guard.call_log.push("invite_member");
            guard.invite_calls.push(RecordedInviteCall {
                organisation_id,
                inviter_sub: inviter_sub.clone(),
                email: email.clone(),
                open_url,
            });
            if guard.outage {
                return Err(DirectoryError::Unavailable);
            }
            if let Some(ref err) = guard.invite_error {
                return Err(err.clone());
            }
            let Some(org) = guard.orgs.get_mut(&organisation_id) else {
                return Err(DirectoryError::Unavailable);
            };
            if !org.app_enabled {
                return Err(DirectoryError::AppNotEnabled);
            }
            match org.members.iter().find(|m| m.sub == inviter_sub) {
                Some(inviter) if inviter.role.can_invite() => {}
                Some(_) => return Err(DirectoryError::Forbidden),
                None => return Err(DirectoryError::SignInRequired),
            }
            if let Some(m) = org.members.iter().find(|m| m.email == email) {
                return Ok(InviteOutcome::AlreadyMember { sub: m.sub.clone() });
            }
            if let Some(&(invitation_id, expires_at)) = org.pending_invitations.get(&email) {
                return Ok(InviteOutcome::Invited {
                    invitation_id,
                    expires_at,
                    email_sent: false,
                });
            }
            let invitation_id = Uuid::new_v4();
            let expires_at = Utc::now() + chrono::Duration::days(7);
            org.pending_invitations
                .insert(email, (invitation_id, expires_at));
            Ok(InviteOutcome::Invited {
                invitation_id,
                expires_at,
                email_sent: true,
            })
        })
    }

    fn add_seat<'a>(&'a self, organisation_id: Uuid, sub: &'a str) -> DirFuture<'a, SeatOutcome> {
        let state = self.state.clone();
        let sub = sub.to_owned();
        Box::pin(async move {
            let hook = state.lock().unwrap().before_http_hook.clone();
            if let Some(h) = hook {
                h("add_seat").await;
            }
            let mut guard = state.lock().unwrap();
            guard.call_log.push("add_seat");
            guard.seat_calls.push(RecordedSeatCall {
                organisation_id,
                sub: sub.clone(),
            });
            if guard.outage {
                return Err(DirectoryError::Unavailable);
            }
            if let Some(ref err) = guard.seat_error {
                return Err(err.clone());
            }
            let already_covered = guard.seat_already_covered;
            let Some(org) = guard.orgs.get_mut(&organisation_id) else {
                return Err(DirectoryError::NotMember);
            };
            if !org.members.iter().any(|m| m.sub == sub) {
                return Err(DirectoryError::NotMember);
            }
            let used = org.members.len() as i64;
            if already_covered {
                let seat_count = org.seat_count.max(used);
                org.seat_count = seat_count;
                return Ok(SeatOutcome {
                    added: false,
                    seat_count,
                    seats_used: used,
                    max_seats: org.max_seats,
                });
            }
            let added = used > org.seat_count || org.seat_count == 0;
            if added {
                org.seat_count = used;
            }
            Ok(SeatOutcome {
                added,
                seat_count: org.seat_count.max(used),
                seats_used: used,
                max_seats: org.max_seats,
            })
        })
    }
}

#[cfg(test)]
mod cache_cap_tests {
    use super::*;
    use payvy_domain::directory::DirectoryRole;

    fn sample_members(count: usize, now: DateTime<Utc>) -> Vec<DirectoryMember> {
        (0..count)
            .map(|i| DirectoryMember {
                sub: format!("sub-{i}"),
                name: format!("Member {i}"),
                email: format!("member-{i}@example.test"),
                role: DirectoryRole::Member,
                joined_at: now,
            })
            .collect()
    }

    #[test]
    fn membership_cache_skips_lists_over_max_members_per_org() {
        let cache = MembershipCache::default();
        let org_ok = Uuid::new_v4();
        let dir_ok = Uuid::new_v4();
        let org_big = Uuid::new_v4();
        let dir_big = Uuid::new_v4();
        let now = Utc::now();

        let at_limit = sample_members(MEMBER_LIST_CACHE_MAX_MEMBERS_PER_ORG, now);
        cache.put_members(org_ok, dir_ok, at_limit, now);
        assert_eq!(
            cache.get_members(org_ok, dir_ok, now).map(|m| m.len()),
            Some(MEMBER_LIST_CACHE_MAX_MEMBERS_PER_ORG)
        );

        let over_limit = sample_members(MEMBER_LIST_CACHE_MAX_MEMBERS_PER_ORG + 1, now);
        cache.put_members(org_big, dir_big, over_limit, now);
        assert!(
            cache.get_members(org_big, dir_big, now).is_none(),
            "member lists larger than MEMBER_LIST_CACHE_MAX_MEMBERS_PER_ORG must not be cached"
        );
    }
}
