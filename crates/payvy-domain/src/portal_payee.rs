//! Payment details a vendor contact gives in the vendor portal (#184).
//!
//! A submission becomes a payee proposal. By default the vendor contact's
//! details take effect at once: the proposal is accepted by the contact in
//! the same transaction, and the vendor is emailed (#234). A company that
//! turns on `require_payee_approval` has a person accept it under the
//! two-person payee rule instead. This module says what the vendor sees about a
//! submission. Like an invoice's public status it is derived, never
//! stored: from the bank's invitation and the payee proposal it became
//! (Mercury), or from what a person did with the details Payvy holds
//! (Airwallex). It never carries a reason, a name, or an internal note.

use serde::Serialize;

/// Which way the details go. Follows how the company pays.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Route {
    /// The bank emails the contact its own page for the details (Mercury's
    /// recipient invitation). The numbers never reach Payvy.
    BankInvite,
    /// The details are sealed and held until Payvy creates the beneficiary
    /// from them (Airwallex, #213): at once, or when a person accepts them
    /// if the company requires that. A person may decline them.
    Held,
}

impl Route {
    pub fn as_str(self) -> &'static str {
        match self {
            Route::BankInvite => "bank_invite",
            Route::Held => "held",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "bank_invite" => Some(Route::BankInvite),
            "held" => Some(Route::Held),
            _ => None,
        }
    }
}

/// What the vendor sees.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DetailsStatus {
    /// The bank emailed the contact a page to enter the details on.
    AtBank,
    /// A person at the company has yet to decide.
    Pending,
    Accepted,
    Declined,
    /// The bank's page expired or was closed, or Payvy stopped holding the
    /// details: send them again.
    Expired,
    /// The bank refused to send its page: try again.
    NotSent,
    /// A newer submission took its place.
    Replaced,
}

impl DetailsStatus {
    /// The words the vendor reads. `company` is the company's name.
    pub fn label(self, company: &str) -> String {
        match self {
            DetailsStatus::AtBank => {
                "Check your email: finish entering your details on the bank's page".into()
            }
            DetailsStatus::Pending => format!("Pending review by {company}"),
            DetailsStatus::Accepted => "Accepted".into(),
            DetailsStatus::Declined => "Declined".into(),
            DetailsStatus::Expired => "Expired: send your details again".into(),
            DetailsStatus::NotSent => "Not sent: try again".into(),
            DetailsStatus::Replaced => "Replaced by a newer submission".into(),
        }
    }

    /// Whether this submission is still open: a new one through the bank
    /// waits for it, a new held one replaces it.
    pub fn open(self) -> bool {
        matches!(self, DetailsStatus::AtBank | DetailsStatus::Pending)
    }
}

/// What the status is derived from.
#[derive(Debug, Clone, Copy)]
pub struct DetailsFacts<'a> {
    pub route: Route,
    /// `vendor_payee_invites.status`, for a bank invitation.
    pub invite_status: Option<&'a str>,
    /// `vendor_payees.status` of the proposal it became, if any.
    pub proposal_status: Option<&'a str>,
    /// `portal_payment_details.outcome`, for held details.
    pub outcome: Option<&'a str>,
}

/// The public status. A proposal decides it once there is one; before
/// that the invitation (bank) or the outcome (held) does. Anything
/// unrecognised reads as pending: the vendor is never told more than that a
/// person has yet to decide.
pub fn public_status(f: &DetailsFacts<'_>) -> DetailsStatus {
    match f.proposal_status {
        Some("active" | "superseded") => return DetailsStatus::Accepted,
        Some("declined") => return DetailsStatus::Declined,
        Some(_) => return DetailsStatus::Pending,
        None => {}
    }
    match f.route {
        Route::BankInvite => match f.invite_status {
            Some("created") => DetailsStatus::AtBank,
            Some("expired" | "declined") => DetailsStatus::Expired,
            Some("failed") => DetailsStatus::NotSent,
            // Unknown (delivery unclear: a person looks) or completed and
            // not yet proposed.
            _ => DetailsStatus::Pending,
        },
        Route::Held => match f.outcome {
            None => DetailsStatus::Pending,
            Some("accepted") => DetailsStatus::Accepted,
            Some("declined") => DetailsStatus::Declined,
            Some("replaced") => DetailsStatus::Replaced,
            Some("expired") => DetailsStatus::Expired,
            // The bank refused to create the beneficiary: nothing exists.
            Some("refused") => DetailsStatus::NotSent,
            Some(_) => DetailsStatus::Pending,
        },
    }
}

/// How long Payvy holds sealed details a person hasn't decided on.
pub const HOLD_DAYS: i64 = 30;
/// Submissions a vendor may make in any 24 hours, every route and contact
/// together.
pub const PER_DAY: i64 = 3;

/// The actor a vendor contact acts as, when `origin` is one: the payee
/// proposal came from the vendor portal.
pub fn from_vendor_portal(origin: &str) -> bool {
    origin.starts_with("vendor_contact:")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bank(invite: &'static str, proposal: Option<&'static str>) -> DetailsStatus {
        public_status(&DetailsFacts {
            route: Route::BankInvite,
            invite_status: Some(invite),
            proposal_status: proposal,
            outcome: None,
        })
    }

    fn held(outcome: Option<&'static str>, proposal: Option<&'static str>) -> DetailsStatus {
        public_status(&DetailsFacts {
            route: Route::Held,
            invite_status: None,
            proposal_status: proposal,
            outcome,
        })
    }

    #[test]
    fn a_bank_invitation_reads_from_the_invitation_then_the_proposal() {
        assert_eq!(bank("created", None), DetailsStatus::AtBank);
        assert_eq!(bank("unknown", None), DetailsStatus::Pending);
        assert_eq!(bank("completed", None), DetailsStatus::Pending);
        assert_eq!(bank("expired", None), DetailsStatus::Expired);
        assert_eq!(bank("declined", None), DetailsStatus::Expired);
        assert_eq!(bank("failed", None), DetailsStatus::NotSent);
        assert_eq!(bank("completed", Some("proposed")), DetailsStatus::Pending);
        assert_eq!(bank("completed", Some("active")), DetailsStatus::Accepted);
        // Accepted, then replaced by a later payee: it was still accepted.
        assert_eq!(
            bank("completed", Some("superseded")),
            DetailsStatus::Accepted
        );
        assert_eq!(bank("completed", Some("declined")), DetailsStatus::Declined);
    }

    #[test]
    fn held_details_read_from_what_a_person_did() {
        assert_eq!(held(None, None), DetailsStatus::Pending);
        assert_eq!(held(Some("declined"), None), DetailsStatus::Declined);
        assert_eq!(held(Some("replaced"), None), DetailsStatus::Replaced);
        assert_eq!(held(Some("expired"), None), DetailsStatus::Expired);
        assert_eq!(held(Some("refused"), None), DetailsStatus::NotSent);
        assert_eq!(held(Some("accepted"), None), DetailsStatus::Accepted);
        assert_eq!(
            held(Some("accepted"), Some("active")),
            DetailsStatus::Accepted
        );
    }

    #[test]
    fn labels_name_the_company_and_nothing_internal() {
        assert_eq!(
            DetailsStatus::Pending.label("Acme"),
            "Pending review by Acme"
        );
        assert_eq!(DetailsStatus::Declined.label("Acme"), "Declined");
        assert!(DetailsStatus::AtBank.open());
        assert!(DetailsStatus::Pending.open());
        assert!(!DetailsStatus::Declined.open());
        assert!(from_vendor_portal(
            "vendor_contact:6f1c1d4e-0000-0000-0000-000000000000"
        ));
        assert!(!from_vendor_portal("robert"));
    }
}
