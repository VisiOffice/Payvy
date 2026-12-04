//! Plan entitlements for hosted Payvy (docs/hosted.md).
//!
//! A hosted company's plan says two things: whether Payvy's built-in reader
//! may read its documents (`reader`), and whether it may send new payments
//! through its bank (`payments`). Only the operator sets them
//! (`entitlement.set`); a company with nothing stored is provisional, with
//! both off. Self-hosted installs have no plans and never check.
//!
//! What a lapse never stops: signing in, reading and exporting, status
//! polling and bank webhooks (`payment.refresh`), resending an attempt that
//! is already `submitting` with its own key, and `bill.mark_paid` for a
//! payment made elsewhere.

use payvy_store::{self as store, Entitlement};
use uuid::Uuid;

use crate::AppState;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Need {
    /// A paid call to the model provider (`document.extract`, and the
    /// workers that run it).
    Reader,
    /// A new payment through the bank (`bill.release` with a paying bank,
    /// `bill.auto_pay`, `payments::submit`).
    Payments,
    /// Configuring or activating single sign-on (`sso.configure`, `sso.activate`).
    /// A lapse turns `required` off and never blocks signing in or `sso.disable`.
    Sso,
}

impl Need {
    pub fn refusal(self) -> &'static str {
        match self {
            Need::Reader => {
                "this plan reads invoices with your own agent: read the document with your agent, submit what it read with document.submit_reading (Payvy checks it like its own reading), then create the bill with bill.create"
            }
            Need::Payments => {
                "this company's plan doesn't include payments right now: an Admin can check Settings > Billing. You can still pay outside Payvy and record it with bill.mark_paid"
            }
            Need::Sso => {
                "this company's plan doesn't include single sign-on right now: an Admin can check Settings > Billing"
            }
        }
    }
}

/// What a stored entitlement allows. None (no row) is provisional: nothing.
pub fn allows(stored: Option<&Entitlement>, need: Need) -> bool {
    stored.is_some_and(|e| match need {
        Need::Reader => e.reader,
        Need::Payments => e.payments,
        Need::Sso => e.sso,
    })
}

/// For the workers, which skip a company rather than fail each item: does
/// the plan include `need`? Always true when self-hosted.
pub async fn company_allows(state: &AppState, org: Uuid, need: Need) -> anyhow::Result<bool> {
    if !state.hosted {
        return Ok(true);
    }
    let mut tx = state.store.begin(org).await?;
    let stored = store::entitlement(&mut tx, org).await?;
    let own_key = need == Need::Reader && store::reader_key(&mut tx, org).await?.is_some();
    tx.rollback().await?;
    Ok(allows(stored.as_ref(), need) || own_key)
}

/// For the background reader: None to skip the company (no reader on its
/// plan and no model key of its own); otherwise the time documents must have arrived since to be read
/// automatically (None: all of them, as when self-hosted).
pub async fn auto_read_since(
    state: &AppState,
    org: Uuid,
) -> anyhow::Result<Option<Option<chrono::DateTime<chrono::Utc>>>> {
    if !state.hosted {
        return Ok(Some(None));
    }
    let mut tx = state.store.begin(org).await?;
    let stored = store::entitlement(&mut tx, org).await?;
    let own_key = store::reader_key(&mut tx, org).await?;
    tx.rollback().await?;
    Ok(match (stored, own_key) {
        (Some(e), _) if e.reader => Some(e.reader_since),
        // Reading with the company's own key: what arrives from when it was
        // set, so setting one doesn't read a backlog on the company's bill.
        (_, Some(k)) => Some(Some(k.set_at)),
        _ => None,
    })
}

/// What a company sees about its own plan (`org.get`).
pub fn view(hosted: bool, stored: Option<&Entitlement>) -> serde_json::Value {
    if !hosted {
        return serde_json::json!({ "hosted": false, "reader": true, "payments": true, "sso": true });
    }
    serde_json::json!({
        "hosted": true,
        "provisional": stored.is_none(),
        "reader": allows(stored, Need::Reader),
        "payments": allows(stored, Need::Payments),
        "sso": allows(stored, Need::Sso),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stored(reader: bool, payments: bool, sso: bool) -> Entitlement {
        Entitlement {
            org_id: Uuid::nil(),
            reader,
            payments,
            sso,
            reader_since: None,
            version: 1,
            updated_at: chrono::DateTime::from_timestamp(0, 0).unwrap(),
            updated_by: "operator".into(),
        }
    }

    #[test]
    fn nothing_stored_is_provisional() {
        assert!(!allows(None, Need::Reader));
        assert!(!allows(None, Need::Payments));
        assert!(!allows(None, Need::Sso));
    }

    #[test]
    fn each_flag_gates_only_its_own_need() {
        let byoa = stored(false, true, false);
        assert!(!allows(Some(&byoa), Need::Reader));
        assert!(allows(Some(&byoa), Need::Payments));
        assert!(!allows(Some(&byoa), Need::Sso));
        let lapsed = stored(false, false, false);
        assert!(!allows(Some(&lapsed), Need::Payments));
        let with_sso = stored(true, true, true);
        assert!(allows(Some(&with_sso), Need::Sso));
    }

    #[test]
    fn self_hosted_view_has_everything_on() {
        let v = view(false, None);
        assert_eq!(v["reader"], true);
        assert_eq!(v["payments"], true);
        assert_eq!(v["sso"], true);
        assert_eq!(view(true, None)["provisional"], true);
    }
}
