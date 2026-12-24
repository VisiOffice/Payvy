//! Pure rules and shared types for shared sign-in and an organisation directory.
//!
//! No I/O, no clock: callers pass timestamps and directory answers in.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::permissions::Role;

/// A person's role in an upstream directory organisation.
///
/// Directory roles govern organisation membership and company linking (only an
/// `Owner` can link an existing Payvy company or create a new one from an
/// organisation). Payvy company roles (`Admin`, `AP clerk`, `Approver`,
/// `Payment releaser`, `Vendor owner`) are never derived from directory roles.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DirectoryRole {
    Owner,
    Admin,
    Member,
}

impl DirectoryRole {
    pub fn is_owner(self) -> bool {
        matches!(self, Self::Owner)
    }

    pub fn can_invite(self) -> bool {
        matches!(self, Self::Owner | Self::Admin)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Owner => "owner",
            Self::Admin => "admin",
            Self::Member => "member",
        }
    }
}

/// An organisation returned by the directory for a subject.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirectoryOrganisation {
    pub organisation_id: Uuid,
    pub name: String,
    pub role: DirectoryRole,
    pub app_enabled: bool,
}

/// A live, email-verified member returned by the directory's member list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirectoryMember {
    pub sub: String,
    pub name: String,
    pub email: String,
    pub role: DirectoryRole,
    pub joined_at: DateTime<Utc>,
}

/// One page of an organisation's members from the directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirectoryMembersPage {
    pub organisation_id: Uuid,
    pub members: Vec<DirectoryMember>,
    pub next_cursor: Option<String>,
    pub has_more: Option<bool>,
    pub total: Option<usize>,
}

/// Vendor owner-only people are outside parties (see #289) and are never
/// removed or suspended by the organisation directory.
pub fn is_vendor_owner_only(roles: &[Role]) -> bool {
    !roles.is_empty() && roles.iter().all(|r| *r == Role::VendorOwner)
}

/// Returns `true` when `roles` contains at least one company role
/// (Admin, AP clerk, Approver, or Payment releaser) as opposed to empty or
/// Vendor owner-only.
pub fn has_company_role(roles: &[Role]) -> bool {
    !roles.is_empty() && !is_vendor_owner_only(roles)
}

/// A pending directory role grant expires 14 days after it is created,
/// regardless of the directory invitation's own expiry.
pub const GRANT_LIFETIME_DAYS: i64 = 14;

/// Expired pending grants stay visible (greyed) for 7 days after expiry,
/// then are hidden.
pub const EXPIRED_GRANT_VISIBLE_DAYS: i64 = 7;

/// Derived state of a pending directory role grant (never stored).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GrantState {
    Pending,
    Expired,
    Cancelled,
    Applied,
}

/// Returns the instant a pending grant expires (14 days after `granted_at`).
pub fn grant_expires_at(granted_at: DateTime<Utc>) -> DateTime<Utc> {
    granted_at + chrono::Duration::days(GRANT_LIFETIME_DAYS)
}

/// Derives a pending grant's state from its timestamps and `now`.
pub fn derive_grant_state(
    granted_at: DateTime<Utc>,
    cancelled_at: Option<DateTime<Utc>>,
    applied_at: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> GrantState {
    if applied_at.is_some() {
        GrantState::Applied
    } else if cancelled_at.is_some() {
        GrantState::Cancelled
    } else if now >= grant_expires_at(granted_at) {
        GrantState::Expired
    } else {
        GrantState::Pending
    }
}

/// Returns `true` when an uncancelled, unapplied expired grant is still within
/// the 7-day post-expiry visibility window in Settings → People.
pub fn is_expired_grant_visible(granted_at: DateTime<Utc>, now: DateTime<Utc>) -> bool {
    let expires_at = grant_expires_at(granted_at);
    now >= expires_at && now < expires_at + chrono::Duration::days(EXPIRED_GRANT_VISIBLE_DAYS)
}

/// Minimum time between seat retry attempts for a single person (1 hour).
pub const SEAT_RETRY_MIN_INTERVAL_SECS: i64 = 60 * 60;

/// Backoff interval once the same seat refusal reason persists across a retry (24 hours).
pub const SEAT_RETRY_PERSISTENT_INTERVAL_SECS: i64 = 24 * 60 * 60;

/// Returns `true` when hourly reconciliation may retry adding a refused seat.
/// Bounded to at most once per person per hour, and skipped while the same
/// refusal reason persists for less than 24 hours.
pub fn should_retry_seat(
    last_attempt_at: DateTime<Utc>,
    same_reason_persisted: bool,
    now: DateTime<Utc>,
) -> bool {
    let elapsed = (now - last_attempt_at).num_seconds();
    let required = if same_reason_persisted {
        SEAT_RETRY_PERSISTENT_INTERVAL_SECS
    } else {
        SEAT_RETRY_MIN_INTERVAL_SECS
    };
    elapsed >= required
}

pub const SEAT_PREVIEW_ADDS_NOW: &str = "Adds 1 paid seat";
pub const SEAT_PREVIEW_ADDS_ON_JOIN: &str = "Adds 1 paid seat when they join";
pub const SEAT_PREVIEW_NOT_REMOVED: &str =
    "Their organisation seat isn't removed; an organisation owner manages seats.";

/// Maximum number of people reconciliation may remove or newly suspend in one
/// company in one pass before the proportional safety guard aborts the pass:
/// `max(2, 20% of covered_people)`.
pub fn removal_threshold(covered_people: usize) -> usize {
    2usize.max(covered_people / 5)
}

/// Returns `true` when removing/suspending `would_affect` people in a company
/// with `covered_people` covered people exceeds `max(2, 20% of covered_people)`.
pub fn exceeds_removal_threshold(would_affect: usize, covered_people: usize) -> bool {
    would_affect > removal_threshold(covered_people)
}

/// Outcome of inviting an email address into an organisation through the
/// directory (used when directory-backed invitations are wired up).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum InviteOutcome {
    AlreadyMember {
        sub: String,
    },
    Invited {
        invitation_id: Uuid,
        expires_at: DateTime<Utc>,
        email_sent: bool,
    },
}

/// Outcome of adding a paid seat in the directory organisation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeatOutcome {
    pub added: bool,
    pub seat_count: i64,
    pub seats_used: i64,
    pub max_seats: Option<i64>,
}

/// Fixed reasons the organisation directory can refuse adding a seat.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SeatRefusal {
    SeatsNotAllowed,
    SeatLimitReached,
    NoPaymentMethod,
    NoSubscription,
    SubscriptionPastDue,
}

impl SeatRefusal {
    /// Fixed variant name recorded in events and notices (never an upstream body).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::SeatsNotAllowed => "seats_not_allowed",
            Self::SeatLimitReached => "seat_limit_reached",
            Self::NoPaymentMethod => "no_payment_method",
            Self::NoSubscription => "no_subscription",
            Self::SubscriptionPastDue => "subscription_past_due",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "seats_not_allowed" => Some(Self::SeatsNotAllowed),
            "seat_limit_reached" => Some(Self::SeatLimitReached),
            "no_payment_method" => Some(Self::NoPaymentMethod),
            "no_subscription" => Some(Self::NoSubscription),
            "subscription_past_due" => Some(Self::SubscriptionPastDue),
            _ => None,
        }
    }
}

/// Waiting-on-you notice wording for a refused seat.
pub fn seat_refused_notice_message(name: &str, refusal: SeatRefusal) -> String {
    format!(
        "{name} has a role but no paid seat: {refusal}. An organisation owner can add a seat in the organisation's billing."
    )
}

/// Waiting-on-you notice wording when a pending paid seat has been failing
/// transiently for 24 hours.
pub fn seat_pending_notice_message(name: &str) -> String {
    format!("Couldn't add a paid seat for {name} yet — retrying")
}

impl std::fmt::Display for SeatRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::SeatsNotAllowed => "seats are not allowed for this organisation",
            Self::SeatLimitReached => "the organisation has reached its seat limit",
            Self::NoPaymentMethod => "the organisation has no payment method on file",
            Self::NoSubscription => "the organisation has no active subscription",
            Self::SubscriptionPastDue => "the organisation's subscription is past due",
        })
    }
}

/// Coarse failure categories from the organisation directory. Never carries raw
/// upstream response bodies or arbitrary upstream error codes.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DirectoryError {
    #[error("not a member of this organisation")]
    NotMember,
    #[error("this application is not enabled for the organisation")]
    AppNotEnabled,
    #[error("directory client credentials were rejected")]
    Unauthorized,
    #[error("a fresh sign-in is required before calling the directory")]
    SignInRequired,
    #[error("the directory refused this operation")]
    Forbidden,
    #[error("the directory could not add a seat ({0})")]
    SeatRefused(SeatRefusal),
    #[error("the directory rate-limited this request")]
    RateLimited,
    #[error("the organisation directory is currently unavailable")]
    Unavailable,
}

/// Outcome of matching a verified email address to active people in one company.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EmailMatch<T> {
    Matched(T),
    NotFound,
    Ambiguous,
}

/// Matches a verified email address against a company's active people.
///
/// Succeeds only when **exact one** person in the company has that address
/// (trimmed, ASCII case-insensitive). Zero matches and two or more matches are
/// both refused.
pub fn match_single_email<T, F>(people: Vec<T>, target_email: &str, email_of: F) -> EmailMatch<T>
where
    F: Fn(&T) -> &str,
{
    let needle = target_email.trim().to_ascii_lowercase();
    if needle.is_empty() {
        return EmailMatch::NotFound;
    }
    let mut matched = people
        .into_iter()
        .filter(|p| email_of(p).trim().to_ascii_lowercase() == needle);
    let Some(first) = matched.next() else {
        return EmailMatch::NotFound;
    };
    if matched.next().is_some() {
        return EmailMatch::Ambiguous;
    }
    EmailMatch::Matched(first)
}

/// Checks whether the ID token's enabled-apps claim allows `app_key`.
///
/// When the claim is absent (`None`), the issuer has no app catalogue enabled
/// and app access is decided solely by per-organisation `app_enabled`. When
/// present (`Some(list)`), `app_key` must appear in `list`.
pub fn app_enabled_in_claim(apps_claim: Option<&[String]>, app_key: &str) -> bool {
    match apps_claim {
        None => true,
        Some(list) => list.iter().any(|k| k == app_key),
    }
}

/// Default replay tolerance for signed membership webhooks (5 minutes).
pub const WEBHOOK_TOLERANCE_SECS: i64 = 5 * 60;

/// Parses a Unix-seconds webhook timestamp header and checks it is within
/// `tolerance_secs` of `now_unix` in either direction.
pub fn check_webhook_timestamp(
    raw_timestamp: &str,
    now_unix: i64,
    tolerance_secs: i64,
) -> Option<i64> {
    let ts: i64 = raw_timestamp.trim().parse().ok()?;
    let delta = now_unix.checked_sub(ts)?.checked_abs()?;
    (delta <= tolerance_secs).then_some(ts)
}

/// A parsed directory membership webhook payload.
#[derive(Debug, Clone, Deserialize)]
pub struct MembershipWebhookPayload {
    pub id: String,
    #[serde(rename = "type")]
    pub event_type: String,
    pub occurred_at: Option<DateTime<Utc>>,
    pub organisation_id: Uuid,
    #[serde(default)]
    pub sub: Option<String>,
    #[serde(default)]
    pub email: Option<String>,
    #[serde(default)]
    pub email_verified: Option<bool>,
    #[serde(default)]
    pub role: Option<DirectoryRole>,
    #[serde(default)]
    pub old_role: Option<DirectoryRole>,
}

/// Normalized event kinds delivered by the membership webhook.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MembershipEventKind {
    MemberJoined,
    MemberLeft,
    MemberRoleChanged,
    AppEnabled,
    AppDisabled,
    Other,
}

impl MembershipWebhookPayload {
    pub fn kind(&self) -> MembershipEventKind {
        match self.event_type.as_str() {
            "member.joined" => MembershipEventKind::MemberJoined,
            "member.left" => MembershipEventKind::MemberLeft,
            "member.role_changed" => MembershipEventKind::MemberRoleChanged,
            "app.enabled" => MembershipEventKind::AppEnabled,
            "app.disabled" => MembershipEventKind::AppDisabled,
            _ => MembershipEventKind::Other,
        }
    }

    /// Returns the trimmed, lowercase email only when `email_verified` is
    /// strictly `true`; absent or `false` counts as unverified, as at sign-in.
    pub fn verified_email(&self) -> Option<String> {
        if self.email_verified != Some(true) {
            return None;
        }
        self.email
            .as_deref()
            .map(|e| e.trim().to_ascii_lowercase())
            .filter(|e| !e.is_empty())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn match_single_email_accepts_unique_and_refuses_zero_or_ambiguous() {
        let people = vec![
            (1, "alice@northwind.example"),
            (2, "bob@northwind.example"),
            (3, "dup@northwind.example"),
            (4, "DUP@northwind.example"),
        ];
        assert_eq!(
            match_single_email(people.clone(), "ALICE@northwind.example", |p| p.1),
            EmailMatch::Matched((1, "alice@northwind.example"))
        );
        assert_eq!(
            match_single_email(people.clone(), "missing@northwind.example", |p| p.1),
            EmailMatch::NotFound
        );
        assert_eq!(
            match_single_email(people, "dup@northwind.example", |p| p.1),
            EmailMatch::Ambiguous
        );
    }

    #[test]
    fn app_enabled_claim_handles_present_and_absent() {
        assert!(app_enabled_in_claim(None, "payvy"));
        let enabled = vec!["mail".to_owned(), "payvy".to_owned()];
        assert!(app_enabled_in_claim(Some(&enabled), "payvy"));
        let disabled = vec!["mail".to_owned(), "drive".to_owned()];
        assert!(!app_enabled_in_claim(Some(&disabled), "payvy"));
        let empty: Vec<String> = Vec::new();
        assert!(!app_enabled_in_claim(Some(&empty), "payvy"));
    }

    #[test]
    fn webhook_timestamp_enforces_five_minute_window() {
        let now = 1_797_600_000i64;
        assert_eq!(
            check_webhook_timestamp("1797600000", now, WEBHOOK_TOLERANCE_SECS),
            Some(now)
        );
        assert_eq!(
            check_webhook_timestamp("1797599700", now, WEBHOOK_TOLERANCE_SECS),
            Some(now - 300)
        );
        assert_eq!(
            check_webhook_timestamp("1797600300", now, WEBHOOK_TOLERANCE_SECS),
            Some(now + 300)
        );
        assert_eq!(
            check_webhook_timestamp("1797599699", now, WEBHOOK_TOLERANCE_SECS),
            None
        );
        assert_eq!(
            check_webhook_timestamp("1797600301", now, WEBHOOK_TOLERANCE_SECS),
            None
        );
        assert_eq!(
            check_webhook_timestamp("not-a-number", now, WEBHOOK_TOLERANCE_SECS),
            None
        );
    }

    #[test]
    fn vendor_owner_only_distinguishes_outside_parties() {
        assert!(is_vendor_owner_only(&[Role::VendorOwner]));
        assert!(!is_vendor_owner_only(&[]));
        assert!(!is_vendor_owner_only(&[Role::Admin]));
        assert!(!is_vendor_owner_only(&[Role::VendorOwner, Role::Approver]));
        assert!(!is_vendor_owner_only(&[Role::VendorOwner, Role::Admin]));
    }

    #[test]
    fn proportional_removal_threshold_enforces_max_two_or_twenty_percent() {
        // <= 10 bound people -> max(2, 20%) = 2, so 2 allowed, 3 blocked.
        for bound in [0, 1, 2, 5, 10] {
            assert_eq!(removal_threshold(bound), 2);
            assert!(!exceeds_removal_threshold(2, bound));
            assert!(exceeds_removal_threshold(3, bound));
        }
        // 11..14 bound people -> floor(bound / 5) = 2 (20% is 2.2..2.8), so 2 allowed, 3 blocked.
        for bound in 11..=14 {
            assert!(!exceeds_removal_threshold(2, bound));
            assert!(exceeds_removal_threshold(3, bound));
        }
        // 15 bound people -> 20% = 3, so 3 allowed, 4 blocked.
        assert_eq!(removal_threshold(15), 3);
        assert!(!exceeds_removal_threshold(3, 15));
        assert!(exceeds_removal_threshold(4, 15));
        // 25 bound people -> 20% = 5, so 5 allowed, 6 blocked.
        assert_eq!(removal_threshold(25), 5);
        assert!(!exceeds_removal_threshold(5, 25));
        assert!(exceeds_removal_threshold(6, 25));
    }

    #[test]
    fn webhook_verified_email_requires_email_verified_true() {
        let base = |extra: &str| -> MembershipWebhookPayload {
            serde_json::from_str(&format!(
                r#"{{"id":"e1","type":"member.left","organisation_id":"11111111-2222-3333-4444-555555555555"{extra}}}"#
            ))
            .unwrap()
        };
        assert_eq!(
            base(r#","email":" Bob@Northwind.Example ""#).verified_email(),
            None
        );
        assert_eq!(
            base(r#","email":" Bob@Northwind.Example ","email_verified":true"#).verified_email(),
            Some("bob@northwind.example".to_owned())
        );
        assert_eq!(
            base(r#","email":"bob@northwind.example","email_verified":false"#).verified_email(),
            None
        );
        assert_eq!(base(r#","email_verified":true"#).verified_email(), None);
        assert_eq!(base("").verified_email(), None);
    }

    #[test]
    fn grant_state_and_visibility_are_derived_from_timestamps() {
        let t0 = DateTime::parse_from_rfc3339("2026-12-01T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let day14 = t0 + chrono::Duration::days(14);
        assert_eq!(grant_expires_at(t0), day14);
        assert_eq!(
            derive_grant_state(t0, None, None, day14 - chrono::Duration::seconds(1)),
            GrantState::Pending
        );
        assert_eq!(
            derive_grant_state(t0, None, None, day14),
            GrantState::Expired
        );
        assert_eq!(
            derive_grant_state(t0, Some(t0 + chrono::Duration::hours(1)), None, t0),
            GrantState::Cancelled
        );
        assert_eq!(
            derive_grant_state(t0, None, Some(t0 + chrono::Duration::hours(1)), day14),
            GrantState::Applied
        );
        assert!(!is_expired_grant_visible(
            t0,
            day14 - chrono::Duration::seconds(1)
        ));
        assert!(is_expired_grant_visible(t0, day14));
        assert!(is_expired_grant_visible(
            t0,
            day14 + chrono::Duration::days(7) - chrono::Duration::seconds(1)
        ));
        assert!(!is_expired_grant_visible(
            t0,
            day14 + chrono::Duration::days(7)
        ));
    }

    #[test]
    fn seat_retry_respects_hourly_and_24h_persistent_backoff() {
        let t0 = DateTime::parse_from_rfc3339("2026-12-01T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        assert!(!should_retry_seat(
            t0,
            false,
            t0 + chrono::Duration::minutes(59)
        ));
        assert!(should_retry_seat(
            t0,
            false,
            t0 + chrono::Duration::hours(1)
        ));
        assert!(!should_retry_seat(
            t0,
            true,
            t0 + chrono::Duration::hours(23)
        ));
        assert!(should_retry_seat(
            t0,
            true,
            t0 + chrono::Duration::hours(24)
        ));
    }

    #[test]
    fn seat_refusal_roundtrips_fixed_names() {
        for r in [
            SeatRefusal::SeatsNotAllowed,
            SeatRefusal::SeatLimitReached,
            SeatRefusal::NoPaymentMethod,
            SeatRefusal::NoSubscription,
            SeatRefusal::SubscriptionPastDue,
        ] {
            assert_eq!(SeatRefusal::parse(r.as_str()), Some(r));
        }
        assert_eq!(SeatRefusal::parse("arbitrary_upstream_body"), None);
    }
}
