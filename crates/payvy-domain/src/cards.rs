//! Cards on file: a vendor keeps one of the company's cards and charges it.
//! The vendor pulls the money, so Payvy's part is to say which bill each
//! charge paid — only when the answer is plain — and to show the rest to a
//! person. Pure: the server supplies the charges, the bills and the dates.

use chrono::NaiveDate;

use crate::Cents;

/// Where a card charge stands, from the bank's word for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChargeStatus {
    /// Authorized, not settled: it can still change or drop.
    Pending,
    /// Settled: the money went.
    Posted,
    /// Cancelled, failed, blocked or reversed: the money didn't go, or came back.
    Reversed,
}

impl ChargeStatus {
    /// Mercury's transaction status. Anything new counts as not paid, so a
    /// person looks rather than Payvy assuming the money went.
    pub fn from_mercury(s: &str) -> Self {
        match s {
            "pending" => ChargeStatus::Pending,
            "sent" => ChargeStatus::Posted,
            _ => ChargeStatus::Reversed,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            ChargeStatus::Pending => "pending",
            ChargeStatus::Posted => "posted",
            ChargeStatus::Reversed => "reversed",
        }
    }
}

/// How far a bill's invoice date may be from the charge: vendors charge on
/// the day, a little before the invoice reaches anyone, or on terms.
pub const DAYS_BEFORE_INVOICE: i64 = 14;
pub const DAYS_AFTER_INVOICE: i64 = 60;

/// A posted charge on the vendor's card that pays no bill yet.
#[derive(Debug, Clone)]
pub struct OpenCharge {
    pub amount_cents: Cents,
    pub charged_on: NaiveDate,
}

/// An open bill of the same vendor that no charge pays yet.
#[derive(Debug, Clone)]
pub struct OpenBill {
    pub amount_cents: Cents,
    pub invoice_date: NaiveDate,
}

fn fits(c: &OpenCharge, b: &OpenBill) -> bool {
    let days = (c.charged_on - b.invoice_date).num_days();
    c.amount_cents == b.amount_cents && (-DAYS_BEFORE_INVOICE..=DAYS_AFTER_INVOICE).contains(&days)
}

/// A card on file, for resolution: whether it is the vendor's general
/// card, and the purchase orders it is scoped to (empty when general).
#[derive(Debug, Clone)]
pub struct ScopedCard<T> {
    pub general: bool,
    pub po_ids: Vec<T>,
    pub site_ids: Vec<T>,
}

/// Which card a bill belongs to, from the cards on file and the POs the
/// bill is allocated to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Resolution {
    /// The one card (its index in the input).
    One(usize),
    /// Several scoped cards fit: no card. Their indexes.
    Ambiguous(Vec<usize>),
    /// No card at all.
    None,
}

/// Resolve a PO-specific card first, then a card for the bill's single site,
/// then the vendor's general card. Each step requires one distinct card, and
/// a site card on a bill that isn't wholly that site's is ambiguous.
pub fn resolve<T: PartialEq>(
    cards: &[ScopedCard<T>],
    bill_po_ids: &[T],
    allocation_sites: &[Option<T>],
) -> Resolution {
    fn matching<T>(cards: &[ScopedCard<T>], pred: impl Fn(&ScopedCard<T>) -> bool) -> Resolution {
        let hits: Vec<_> = cards
            .iter()
            .enumerate()
            .filter(|(_, c)| pred(c))
            .map(|(i, _)| i)
            .collect();
        match hits.as_slice() {
            [] => Resolution::None,
            [one] => Resolution::One(*one),
            _ => Resolution::Ambiguous(hits),
        }
    }
    let by_po = matching(cards, |c| {
        !c.general && c.po_ids.iter().any(|p| bill_po_ids.contains(p))
    });
    if by_po != Resolution::None {
        return by_po;
    }
    let single = crate::sites::bill_site(allocation_sites.iter().map(Option::as_ref));
    let by_site = matching(cards, |c| {
        !c.general
            && allocation_sites
                .iter()
                .flatten()
                .any(|id| c.site_ids.contains(id))
    });
    match by_site {
        Resolution::None => matching(cards, |c| c.general),
        // A bill across several sites never selects a site card, and never
        // falls through past one either: the vendor will charge that site's
        // card for its part, so a general card or a transfer for the whole
        // bill could pay that part twice. A person decides.
        Resolution::One(i) if single.is_none() => Resolution::Ambiguous(vec![i]),
        other => other,
    }
}

/// The charge-to-bill pairs that are plain, as (charge index, bill index).
/// A pair is plain only when that bill is the charge's one fit and that
/// charge is the bill's one fit: same amount to the cent, invoice dated
/// near the charge. Two $750 bills, or two $750 charges, are left for a
/// person — never the nearest date, never a partial amount.
pub fn plain_matches(charges: &[OpenCharge], bills: &[OpenBill]) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    for (ci, c) in charges.iter().enumerate() {
        let mut fit = bills.iter().enumerate().filter(|(_, b)| fits(c, b));
        let (Some((bi, b)), None) = (fit.next(), fit.next()) else {
            continue;
        };
        if charges.iter().filter(|other| fits(other, b)).count() == 1 {
            out.push((ci, bi));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(s: &str) -> NaiveDate {
        s.parse().unwrap()
    }
    fn charge(cents: Cents, on: &str) -> OpenCharge {
        OpenCharge {
            amount_cents: cents,
            charged_on: d(on),
        }
    }
    fn bill(cents: Cents, on: &str) -> OpenBill {
        OpenBill {
            amount_cents: cents,
            invoice_date: d(on),
        }
    }

    #[test]
    fn mercury_statuses_never_assume_the_money_went() {
        assert_eq!(ChargeStatus::from_mercury("pending"), ChargeStatus::Pending);
        assert_eq!(ChargeStatus::from_mercury("sent"), ChargeStatus::Posted);
        for s in ["cancelled", "failed", "reversed", "blocked", "new-thing"] {
            assert_eq!(ChargeStatus::from_mercury(s), ChargeStatus::Reversed, "{s}");
        }
    }

    #[test]
    fn only_a_one_to_one_fit_matches() {
        // One $710 charge, one $710 bill two weeks earlier, one $750 bill.
        let charges = [charge(71_000, "2026-11-01")];
        let bills = [bill(75_000, "2026-11-20"), bill(71_000, "2026-10-15")];
        assert_eq!(plain_matches(&charges, &bills), vec![(0, 1)]);

        // A cent off is no match.
        assert!(plain_matches(&[charge(71_001, "2026-11-01")], &bills).is_empty());

        // Two bills for the same amount: a person chooses.
        let twins = [bill(75_000, "2026-11-19"), bill(75_000, "2026-11-20")];
        assert!(plain_matches(&[charge(75_000, "2026-11-21")], &twins).is_empty());

        // Two charges for one bill: a person chooses which paid it.
        let both = [charge(75_000, "2026-11-21"), charge(75_000, "2026-11-22")];
        assert!(plain_matches(&both, &[bill(75_000, "2026-11-20")]).is_empty());

        // Two charges, two bills, amounts tell them apart.
        let charges = [charge(75_000, "2026-11-21"), charge(71_000, "2026-11-01")];
        let bills = [bill(71_000, "2026-10-15"), bill(75_000, "2026-11-20")];
        assert_eq!(plain_matches(&charges, &bills), vec![(0, 1), (1, 0)]);
    }

    #[test]
    fn the_invoice_date_must_be_near_the_charge() {
        let b = [bill(75_000, "2026-11-20")];
        // Charged up to two weeks before the invoice date, or up to sixty days after.
        assert_eq!(plain_matches(&[charge(75_000, "2026-11-06")], &b).len(), 1);
        assert!(plain_matches(&[charge(75_000, "2026-11-05")], &b).is_empty());
        assert_eq!(plain_matches(&[charge(75_000, "2027-01-19")], &b).len(), 1);
        assert!(plain_matches(&[charge(75_000, "2027-01-20")], &b).is_empty());
    }
}

#[cfg(test)]
mod resolution_tests {
    use super::*;

    fn resolve<T: PartialEq>(cards: &[ScopedCard<T>], pos: &[T]) -> Resolution {
        super::resolve(cards, pos, &[])
    }
    #[test]
    fn site_scope_is_between_po_and_general() {
        let mut site = card(false, &[]);
        site.site_ids = ids(&["yard"]);
        let general = card(true, &[]);
        let po = card(false, &["p"]);
        let cards = [general, site.clone(), po];
        let yard = String::from("yard");
        assert_eq!(
            super::resolve(&cards, &[], &[Some(yard.clone())]),
            Resolution::One(1)
        );
        assert_eq!(
            super::resolve(&cards, &ids(&["p"]), &[Some(yard.clone())]),
            Resolution::One(2)
        );
        assert_eq!(super::resolve(&cards, &[], &[]), Resolution::One(0));
        assert_eq!(
            super::resolve(&[site.clone(), site], &[], &[Some(yard.clone())]),
            Resolution::Ambiguous(vec![0, 1])
        );
    }
    #[test]
    fn mixed_sites_only_report_conflicts_and_never_select_a_site_card() {
        let mut north = card(false, &[]);
        north.site_ids = ids(&["north"]);
        let mut south = card(false, &[]);
        south.site_ids = ids(&["south"]);
        let mixed = [Some("north".to_owned()), Some("south".to_owned())];
        let cards = [
            card(true, &[]),
            north.clone(),
            south,
            card(false, &["specific"]),
        ];
        assert_eq!(
            super::resolve(&cards, &[], &mixed),
            Resolution::Ambiguous(vec![1, 2])
        );
        assert_eq!(
            super::resolve(&cards, &ids(&["specific"]), &mixed),
            Resolution::One(3)
        );
        // One site's card on a bill that also covers another site, or work
        // with no site, waits for a person even when a general card exists.
        assert_eq!(
            super::resolve(&cards[..2], &[], &mixed),
            Resolution::Ambiguous(vec![1])
        );
        assert_eq!(
            super::resolve(&[north], &[], &[Some("north".to_owned()), None]),
            Resolution::Ambiguous(vec![0])
        );
        // No site card in play: the general card, as before sites existed.
        assert_eq!(super::resolve(&cards[..1], &[], &mixed), Resolution::One(0));
    }
    fn card(general: bool, pos: &[&str]) -> ScopedCard<String> {
        ScopedCard {
            general,
            site_ids: Vec::new(),
            po_ids: pos.iter().map(|s| s.to_string()).collect(),
        }
    }
    fn ids(pos: &[&str]) -> Vec<String> {
        pos.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn the_resolution_truth_table() {
        let general = card(true, &[]);
        let a = card(false, &["po-a"]);
        let b = card(false, &["po-b"]);
        // No cards at all, and cards but none that fit and no general.
        assert_eq!(resolve::<String>(&[], &ids(&["po-a"])), Resolution::None);
        assert_eq!(
            resolve(std::slice::from_ref(&a), &ids(&["po-b"])),
            Resolution::None
        );
        assert_eq!(resolve(std::slice::from_ref(&a), &[]), Resolution::None);
        // The general card takes any bill no scoped card claims.
        assert_eq!(
            resolve(std::slice::from_ref(&general), &ids(&["po-a"])),
            Resolution::One(0)
        );
        assert_eq!(
            resolve(&[general.clone(), a.clone()], &ids(&["po-b"])),
            Resolution::One(0)
        );
        assert_eq!(
            resolve(&[general.clone(), a.clone()], &[]),
            Resolution::One(0)
        );
        // A scoped card beats the general card on its own PO.
        assert_eq!(
            resolve(&[general.clone(), a.clone()], &ids(&["po-a"])),
            Resolution::One(1)
        );
        // Two scoped cards, each on its own PO.
        assert_eq!(
            resolve(&[a.clone(), b.clone()], &ids(&["po-a"])),
            Resolution::One(0)
        );
        assert_eq!(
            resolve(&[a.clone(), b.clone()], &ids(&["po-b"])),
            Resolution::One(1)
        );
        // A bill on both POs is ambiguous, with or without a general card.
        assert_eq!(
            resolve(&[a.clone(), b.clone()], &ids(&["po-a", "po-b"])),
            Resolution::Ambiguous(vec![0, 1])
        );
        assert_eq!(
            resolve(&[general, a, b], &ids(&["po-a", "po-b"])),
            Resolution::Ambiguous(vec![1, 2])
        );
        // The same card scoped to both of the bill's POs is one card.
        let both = card(false, &["po-a", "po-b"]);
        assert_eq!(
            resolve(&[both], &ids(&["po-a", "po-b"])),
            Resolution::One(0)
        );
    }
}
/// How Payvy accounts for a purchase when calculating authorized room.
#[derive(Debug, Clone, Copy)]
pub enum ChargeResolution {
    Unresolved,
    PairedToRelease,
    ResolvedByPerson,
}

/// The latest bank observation for one distinct purchase, including old unresolved spend.
#[derive(Debug, Clone, Copy)]
pub struct WindowCharge {
    pub resolution: ChargeResolution,
    pub cents: Cents,
    pub authorized_at: chrono::DateTime<chrono::Utc>,
    pub status: ChargeStatus,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct FundingTarget {
    pub waiting_cents: Cents,
    pub paired_window_cents: Cents,
    pub aged_unresolved_cents: Cents,
    pub limit_cents: Cents,
}

/// Calculate an absolute daily limit from outstanding authorization and spend
/// that needs to be offset in the window. Invalid amounts or overflow must
/// stop the update. An idle card has a zero target even if it was used today.
pub fn funding_target(
    waiting: impl IntoIterator<Item = Cents>,
    charges: impl IntoIterator<Item = WindowCharge>,
    now: chrono::DateTime<chrono::Utc>,
) -> Option<FundingTarget> {
    let waiting_cents = waiting.into_iter().try_fold(0_i64, |sum, cents| {
        sum.checked_add(cents).filter(|_| cents >= 0)
    })?;
    let mut paired_window_cents: Cents = 0;
    let mut aged_unresolved_cents: Cents = 0;
    for charge in charges {
        if charge.cents < 0 {
            return None;
        }
        if charge.status == ChargeStatus::Reversed || charge.authorized_at > now {
            continue;
        }
        let in_window = now - charge.authorized_at < chrono::Duration::hours(24);
        match (charge.resolution, in_window) {
            (ChargeResolution::PairedToRelease, true) => {
                paired_window_cents = paired_window_cents.checked_add(charge.cents)?;
            }
            (ChargeResolution::Unresolved, false) => {
                aged_unresolved_cents = aged_unresolved_cents.checked_add(charge.cents)?;
            }
            _ => {}
        }
    }
    let limit_cents = if waiting_cents == 0 {
        0
    } else {
        waiting_cents
            .checked_add(paired_window_cents)?
            .saturating_sub(aged_unresolved_cents)
            .max(0)
    };
    Some(FundingTarget {
        waiting_cents,
        paired_window_cents,
        aged_unresolved_cents,
        limit_cents,
    })
}

#[cfg(test)]
mod funding_tests {
    use super::*;
    use chrono::{Duration, Utc};

    #[test]
    fn an_unresolved_thirty_dollar_charge_leaves_seventy_across_the_daily_boundary() {
        let now = "2026-12-04T12:34:00Z"
            .parse::<chrono::DateTime<Utc>>()
            .unwrap();
        let charge = WindowCharge {
            cents: 3000,
            resolution: ChargeResolution::Unresolved,
            authorized_at: now,
            status: ChargeStatus::Posted,
        };
        let target = |at| funding_target([10000], [charge], at).unwrap().limit_cents;
        assert_eq!(target(now) - 3000, 7000);
        assert_eq!(target(now + Duration::hours(24)), 7000);
        let later = now + Duration::days(7);
        assert_eq!(target(later), 7000);
        assert_eq!(
            funding_target([2000], [charge], later).unwrap().limit_cents,
            0
        );
        for resolution in [
            ChargeResolution::PairedToRelease,
            ChargeResolution::ResolvedByPerson,
        ] {
            assert_eq!(
                funding_target(
                    [10000],
                    [WindowCharge {
                        resolution,
                        ..charge
                    }],
                    later
                )
                .unwrap()
                .limit_cents,
                10000
            );
        }
    }

    #[test]
    fn the_limit_preserves_the_second_release_and_rests_at_zero() {
        let now = "2026-12-04T12:34:00Z"
            .parse::<chrono::DateTime<Utc>>()
            .unwrap();
        let first = WindowCharge {
            cents: 1500,
            resolution: ChargeResolution::PairedToRelease,
            authorized_at: now - Duration::minutes(1),
            status: ChargeStatus::Posted,
        };
        let limit = |waiting: &[Cents], charges: &[WindowCharge]| {
            funding_target(waiting.iter().copied(), charges.iter().copied(), now)
                .unwrap()
                .limit_cents
        };
        assert_eq!(limit(&[], &[]), 0);
        assert_eq!(limit(&[1500], &[]), 1500);
        assert_eq!(limit(&[1500, 2600], &[]), 4100);
        assert_eq!(limit(&[2600], &[first]), 4100);
        assert_eq!(limit(&[], &[first]), 0);
        assert_eq!(
            limit(
                &[2600],
                &[WindowCharge {
                    status: ChargeStatus::Reversed,
                    ..first
                }]
            ),
            2600
        );
        assert_eq!(
            limit(
                &[2600],
                &[WindowCharge {
                    authorized_at: now - Duration::hours(24),
                    ..first
                }]
            ),
            2600
        );
        assert_eq!(
            limit(
                &[2600],
                &[WindowCharge {
                    authorized_at: now - Duration::hours(24) + Duration::seconds(1),
                    ..first
                }]
            ),
            4100
        );
        assert!(funding_target([Cents::MAX], [first], now).is_none());
    }
}
