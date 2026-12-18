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
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SeatRefusal {
    SeatsNotAllowed,
    SeatLimitReached,
    NoPaymentMethod,
    NoSubscription,
    SubscriptionPastDue,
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
}
