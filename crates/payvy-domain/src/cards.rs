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

    /// Airwallex Issuing `card_transactions` status.
    ///
    /// `DECLINED` and `VERIFIED` are not charges (`None`). `AUTHORIZED` is
    /// pending, `CLEARED` is posted, and `REVERSED` / `EXPIRED` are reversed.
    /// A status Payvy doesn't know is skipped (`None`), leaving any recorded
    /// charge as it was: treating it as reversed would reopen the bills a
    /// charge paid, inviting a second payment.
    pub fn from_airwallex(s: &str) -> Option<Self> {
        match s {
            "AUTHORIZED" => Some(ChargeStatus::Pending),
            "CLEARED" => Some(ChargeStatus::Posted),
            "REVERSED" | "EXPIRED" => Some(ChargeStatus::Reversed),
            _ => None,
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

/// Maximum number of bills combined into one automatic set match.
pub const MAX_SET_BILLS: usize = 12;
/// Maximum number of in-window candidate bills searched for one charge.
/// Past this bound, automatic set search stops and leaves the charge for a person.
pub const MAX_SET_CANDIDATES: usize = 20;
/// Maximum calendar days between a receipt's printed date and a card charge's date
/// for automatic receipt filing.
pub const RECEIPT_DATE_WINDOW_DAYS: i64 = 3;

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

pub fn in_charge_window(c: &OpenCharge, b: &OpenBill) -> bool {
    let days = (c.charged_on - b.invoice_date).num_days();
    (-DAYS_BEFORE_INVOICE..=DAYS_AFTER_INVOICE).contains(&days)
}

fn fits(c: &OpenCharge, b: &OpenBill) -> bool {
    c.amount_cents == b.amount_cents && in_charge_window(c, b)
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

fn set_candidates(charge: &OpenCharge, bills: &[OpenBill]) -> Vec<(usize, Cents)> {
    let mut cands: Vec<(usize, Cents)> = bills
        .iter()
        .enumerate()
        .filter(|(_, b)| {
            b.amount_cents > 0
                && b.amount_cents < charge.amount_cents
                && in_charge_window(charge, b)
        })
        .map(|(bi, b)| (bi, b.amount_cents))
        .collect();
    // Largest amounts first for fast pruning; bill index breaks ties deterministically.
    cands.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    cands
}

/// True when the charge has more in-window candidate bills than automatic set
/// search will explore. Callers surface this in the charge's `needs` text.
pub fn set_candidates_exceed_bound(charge: &OpenCharge, bills: &[OpenBill]) -> bool {
    bills
        .iter()
        .filter(|b| {
            b.amount_cents > 0
                && b.amount_cents < charge.amount_cents
                && in_charge_window(charge, b)
        })
        .count()
        > MAX_SET_CANDIDATES
}

fn suffix_sums(cands: &[(usize, Cents)]) -> Vec<Cents> {
    let mut suffix: Vec<Cents> = vec![0; cands.len() + 1];
    for i in (0..cands.len()).rev() {
        suffix[i] = suffix[i + 1].saturating_add(cands[i].1);
    }
    suffix
}

struct SubsetSearch<'a> {
    cands: &'a [(usize, Cents)],
    suffix: Vec<Cents>,
    min_len: usize,
    max_len: usize,
    limit: usize,
    chosen: Vec<usize>,
    found: Vec<Vec<usize>>,
}

impl<'a> SubsetSearch<'a> {
    fn new(cands: &'a [(usize, Cents)], min_len: usize, max_len: usize, limit: usize) -> Self {
        Self {
            suffix: suffix_sums(cands),
            cands,
            min_len,
            max_len,
            limit,
            chosen: Vec::with_capacity(max_len),
            found: Vec::with_capacity(limit),
        }
    }

    /// Finds up to `self.limit` subsets of `self.cands` with size in
    /// `min_len..=max_len` summing to `remaining`. Stops immediately once
    /// `limit` solutions are found.
    fn run(&mut self, idx: usize, remaining: Cents) {
        if self.found.len() >= self.limit {
            return;
        }
        if remaining == 0 {
            if self.chosen.len() >= self.min_len {
                let mut sol = self.chosen.clone();
                sol.sort_unstable();
                self.found.push(sol);
            }
            return;
        }
        if idx >= self.cands.len()
            || self.chosen.len() >= self.max_len
            || remaining < 0
            || remaining > self.suffix[idx]
        {
            return;
        }
        if self.cands[idx].1 <= remaining {
            self.chosen.push(self.cands[idx].0);
            self.run(idx + 1, remaining - self.cands[idx].1);
            self.chosen.pop();
        }
        self.run(idx + 1, remaining);
    }
}

fn unique_set_for_charge(charge: &OpenCharge, bills: &[OpenBill]) -> Option<Vec<usize>> {
    if charge.amount_cents <= 0 {
        return None;
    }
    let cands = set_candidates(charge, bills);
    if cands.len() < 2 || cands.len() > MAX_SET_CANDIDATES {
        return None;
    }
    let mut search = SubsetSearch::new(&cands, 2, MAX_SET_BILLS, 2);
    if search.suffix[0] < charge.amount_cents {
        return None;
    }
    search.run(0, charge.amount_cents);
    if search.found.len() == 1 {
        search.found.into_iter().next()
    } else {
        None
    }
}

/// True when `charge` could claim `forced_bi` either as a single-bill fit, as
/// part of any 2..=MAX_SET_BILLS subset, or because its candidate pool exceeds
/// `MAX_SET_CANDIDATES` (unsearched, so not known to be free of conflict).
fn charge_can_claim_bill(charge: &OpenCharge, bills: &[OpenBill], forced_bi: usize) -> bool {
    if charge.amount_cents <= 0 {
        return false;
    }
    let forced = &bills[forced_bi];
    if fits(charge, forced) {
        return true;
    }
    if !(forced.amount_cents > 0
        && forced.amount_cents < charge.amount_cents
        && in_charge_window(charge, forced))
    {
        return false;
    }
    let cands = set_candidates(charge, bills);
    if cands.len() > MAX_SET_CANDIDATES {
        return true;
    }
    let rest: Vec<(usize, Cents)> = cands
        .into_iter()
        .filter(|(bi, _)| *bi != forced_bi)
        .collect();
    if rest.is_empty() {
        return false;
    }
    let remaining = charge.amount_cents - forced.amount_cents;
    let mut search = SubsetSearch::new(&rest, 1, MAX_SET_BILLS - 1, 1);
    if search.suffix[0] < remaining {
        return false;
    }
    search.run(0, remaining);
    !search.found.is_empty()
}

/// Multi-bill pairings that are plain, as `(charge index, Vec<bill index>)`.
/// Run after `plain_matches`, on the remaining unmatched posted charges and
/// remaining unpaired **released** open bills on the same card.
///
/// A set of `2..=MAX_SET_BILLS` bills is plain only when it is the **sole**
/// subset summing to the charge to the cent within the invoice-date window,
/// the candidate pool does not exceed `MAX_SET_CANDIDATES`, and no bill in
/// the set can be claimed by any other unmatched charge.
pub fn plain_set_matches(charges: &[OpenCharge], bills: &[OpenBill]) -> Vec<(usize, Vec<usize>)> {
    let unique: Vec<Option<Vec<usize>>> = charges
        .iter()
        .map(|c| unique_set_for_charge(c, bills))
        .collect();
    let mut out = Vec::new();
    for (ci, maybe_set) in unique.iter().enumerate() {
        let Some(set) = maybe_set else {
            continue;
        };
        let contested = set.iter().any(|&bi| {
            charges
                .iter()
                .enumerate()
                .any(|(cj, other)| cj != ci && charge_can_claim_bill(other, bills, bi))
        });
        if !contested {
            out.push((ci, set.clone()));
        }
    }
    out
}

/// The one unreceipted card charge of the same vendor that plainly fits a
/// receipt reading: exact amount to the cent, charged within
/// `RECEIPT_DATE_WINDOW_DAYS` of the receipt's printed date, and unique.
pub fn plain_receipt_charge(
    receipt_cents: Cents,
    receipt_date: NaiveDate,
    charges: &[OpenCharge],
) -> Option<usize> {
    if receipt_cents <= 0 {
        return None;
    }
    let mut hits = charges.iter().enumerate().filter(|(_, c)| {
        c.amount_cents == receipt_cents
            && (c.charged_on - receipt_date).num_days().abs() <= RECEIPT_DATE_WINDOW_DAYS
    });
    match (hits.next(), hits.next()) {
        (Some((i, _)), None) => Some(i),
        _ => None,
    }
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
    fn airwallex_statuses_map_conservatively_and_skip_non_charges() {
        assert_eq!(
            ChargeStatus::from_airwallex("AUTHORIZED"),
            Some(ChargeStatus::Pending)
        );
        assert_eq!(
            ChargeStatus::from_airwallex("CLEARED"),
            Some(ChargeStatus::Posted)
        );
        assert_eq!(ChargeStatus::from_airwallex("DECLINED"), None);
        assert_eq!(ChargeStatus::from_airwallex("VERIFIED"), None);
        assert_eq!(ChargeStatus::from_airwallex("UNKNOWN_FUTURE_STATUS"), None);
        for s in ["REVERSED", "EXPIRED"] {
            assert_eq!(
                ChargeStatus::from_airwallex(s),
                Some(ChargeStatus::Reversed),
                "{s}"
            );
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

    #[test]
    fn three_identical_released_bills_pair_to_one_combined_charge() {
        let charges = [charge(68_985, "2026-11-15")];
        let bills = [
            bill(22_995, "2026-11-10"),
            bill(22_995, "2026-11-11"),
            bill(22_995, "2026-11-12"),
        ];
        assert_eq!(
            plain_set_matches(&charges, &bills),
            vec![(0, vec![0, 1, 2])]
        );
        // A cent off in either direction never pairs.
        assert!(plain_set_matches(&[charge(68_984, "2026-11-15")], &bills).is_empty());
        assert!(plain_set_matches(&[charge(68_986, "2026-11-15")], &bills).is_empty());
    }

    #[test]
    fn ambiguous_subsets_are_left_for_a_person() {
        // Both {0, 1, 2} (100+200+300) and {2, 3} (300+300) sum to 600.
        let charges = [charge(60_000, "2026-11-15")];
        let bills = [
            bill(10_000, "2026-11-10"),
            bill(20_000, "2026-11-11"),
            bill(30_000, "2026-11-12"),
            bill(30_000, "2026-11-13"),
        ];
        assert!(plain_set_matches(&charges, &bills).is_empty());
    }

    #[test]
    fn competing_charges_claiming_one_bill_pair_neither() {
        // Charge 0 ($500) wants {0 ($200), 1 ($300)}; Charge 1 ($700) wants {1 ($300), 2 ($400)}.
        let charges = [charge(50_000, "2026-11-15"), charge(70_000, "2026-11-16")];
        let bills = [
            bill(20_000, "2026-11-10"),
            bill(30_000, "2026-11-11"),
            bill(40_000, "2026-11-12"),
        ];
        assert!(plain_set_matches(&charges, &bills).is_empty());

        // Also contested when another charge fits one of the bills one-to-one.
        let charges_1to1 = [charge(50_000, "2026-11-15"), charge(20_000, "2026-11-16")];
        assert!(plain_set_matches(&charges_1to1, &bills[..2]).is_empty());
    }

    #[test]
    fn one_to_one_rule_runs_first_and_wins_when_it_applies() {
        let charges = [charge(60_000, "2026-11-15")];
        let bills = [
            bill(60_000, "2026-11-10"),
            bill(20_000, "2026-11-11"),
            bill(40_000, "2026-11-12"),
        ];
        assert_eq!(plain_matches(&charges, &bills), vec![(0, 0)]);
    }

    #[test]
    fn set_matching_respects_candidate_and_size_bounds_and_date_window() {
        // Exceeding MAX_SET_CANDIDATES skips search and reports the bound.
        let many: Vec<OpenBill> = (0..=MAX_SET_CANDIDATES)
            .map(|i| bill(1_000 + i as i64 * 100, "2026-11-10"))
            .collect();
        let target = many[many.len() - 1].amount_cents + many[many.len() - 2].amount_cents;
        let big = charge(target, "2026-11-15");
        assert!(set_candidates_exceed_bound(&big, &many));
        assert!(plain_set_matches(&[big], &many).is_empty());

        // Exceeding MAX_SET_BILLS (13 identical bills) does not pair.
        let thirteen: Vec<OpenBill> = (0..=MAX_SET_BILLS)
            .map(|_| bill(1_000, "2026-11-10"))
            .collect();
        assert!(
            plain_set_matches(
                &[charge((MAX_SET_BILLS as i64 + 1) * 1_000, "2026-11-15")],
                &thirteen
            )
            .is_empty()
        );

        // Out-of-window bill is excluded.
        let dated = [bill(20_000, "2026-11-10"), bill(30_000, "2026-08-01")];
        assert!(plain_set_matches(&[charge(50_000, "2026-11-15")], &dated).is_empty());
    }

    #[test]
    fn receipt_matches_only_one_charge_within_three_days() {
        let charges = [charge(68_985, "2026-11-15"), charge(12_000, "2026-11-15")];
        assert_eq!(
            plain_receipt_charge(68_985, d("2026-11-12"), &charges),
            Some(0)
        );
        assert_eq!(
            plain_receipt_charge(68_985, d("2026-11-18"), &charges),
            Some(0)
        );
        assert_eq!(
            plain_receipt_charge(68_985, d("2026-11-11"), &charges),
            None
        );
        assert_eq!(
            plain_receipt_charge(68_985, d("2026-11-19"), &charges),
            None
        );
        assert_eq!(
            plain_receipt_charge(68_984, d("2026-11-15"), &charges),
            None
        );

        // Two charges of the same amount within 3 days: left in inbox.
        let twins = [charge(68_985, "2026-11-15"), charge(68_985, "2026-11-16")];
        assert_eq!(plain_receipt_charge(68_985, d("2026-11-15"), &twins), None);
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
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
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

/// A refund (credit) on the card, as the bank reports it: positive cents
/// that may net against the charge they refund inside the window.
#[derive(Debug, Clone, Copy)]
pub struct WindowRefund {
    pub cents: Cents,
    pub authorized_at: chrono::DateTime<chrono::Utc>,
    pub status: ChargeStatus,
}

/// How long Mercury's per-bill limit window is: a charge counts against a
/// yearly limit from its authorization until this much time has passed.
pub const FUNDING_WINDOW_DAYS: i64 = 365;

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct FundingTarget {
    pub waiting_cents: Cents,
    /// Spend inside the window that Payvy offsets in the limit, net of
    /// posted refunds in the window: charges paired to a release, charges
    /// a person resolved, and charges authorized before the card started
    /// following bills.
    pub offset_window_cents: Cents,
    /// Unresolved charges made since the card started following bills
    /// that have already left the window; they still take room away.
    pub expired_unresolved_cents: Cents,
    /// Posted refunds inside the window, subtracted from the offsets.
    pub refund_window_cents: Cents,
    /// The absolute limit to write at the bank.
    pub limit_cents: Cents,
    /// What the vendor can charge once `limit_cents` is in place: the
    /// bank's limit minus the spend the bank counts in the window,
    /// floored at zero. This can be smaller than `limit_cents`, which
    /// carries the offsets, and smaller than the waiting amounts minus
    /// unresolved charges since following bills: pending prior-history
    /// holds and pending dismissed charges are counted by the bank but
    /// not offset, and posted refunds reduce the offsets without
    /// reducing the spend the bank counts.
    pub chargeable_cents: Cents,
}

/// Calculate the absolute yearly limit for a card that follows released
/// bills, and what the vendor can charge under it.
///
/// The bank's room is its limit minus every charge it still counts in
/// the 365-day window. That room is `chargeable_cents`:
///
/// ```text
/// limit      = waiting + offset-in-window − expired-unresolved
/// chargeable = limit − spend-the-bank-counts-in-window, floored at zero
/// ```
///
/// Without a pending prior-history hold, a pending dismissed charge, or
/// a posted refund, that room equals the waiting amounts minus the
/// unresolved charges made since the card started following bills
/// (`following_since`). Each of those three lowers it further, below.
///
/// The spend the bank counts in the window is every charge it still
/// counts there (pending and posted, never reversed), including a
/// pending charge from before following bills and a pending dismissed
/// charge: both use room until they post. Payvy assumes that window
/// spend never goes below zero; a posted refund does not reduce the
/// spend the bank counts, it only reduces the offsets below, so a
/// refund lowers the chargeable room as well as the limit.
///
/// A charge inside the window is offset (added to the limit the bank
/// will subtract it from) when it is paired to a release, or — once it
/// has posted — when a person resolved it or it was authorized before
/// `following_since`: prior spend on a used card must not eat the room
/// a release creates.
/// An unresolved charge made since `following_since` is never offset:
/// inside the window the bank itself subtracts it, and after it leaves
/// the window Payvy subtracts it from the limit instead, so it takes
/// room until a person pairs or dismisses it. Reversed charges count
/// for nothing. With nothing waiting the limit rests at zero, however
/// much offset spend is still in the window. Only charges Payvy has
/// recorded are accounted here; spend from before the recorded history
/// reaches (see `charges_from` on the card) is not offset, which errs
/// toward less room, never more. Invalid amounts or overflow must stop
/// the update (`None`).
///
/// Two choices err toward less room where Mercury's counting is
/// unknown. Posted refunds (credits) inside the window are subtracted
/// from the offsets, floored at zero: if Mercury nets a refund against
/// the charge it refunded, the offset charge would otherwise leave
/// extra room; if Mercury does not net refunds, subtracting only gives
/// less room. Prior-history and person-resolved (dismissed) charges are
/// offset only once posted, never while still pending: a hold that
/// vanishes from Mercury's count must not stay as room. A charge paired
/// to a release keeps its offset while pending, because the bank is
/// holding exactly the spend the release created.
pub fn funding_target(
    waiting: impl IntoIterator<Item = Cents>,
    charges: impl IntoIterator<Item = WindowCharge>,
    refunds: impl IntoIterator<Item = WindowRefund>,
    now: chrono::DateTime<chrono::Utc>,
    following_since: chrono::DateTime<chrono::Utc>,
) -> Option<FundingTarget> {
    let waiting_cents = waiting.into_iter().try_fold(0_i64, |sum, cents| {
        sum.checked_add(cents).filter(|_| cents >= 0)
    })?;
    let mut offset_window_cents: Cents = 0;
    let mut expired_unresolved_cents: Cents = 0;
    // Spend the bank counts in the window: every pending or posted
    // charge still in the window, offset or not. Never below zero,
    // because every counted charge is nonnegative.
    let mut counted_window_cents: Cents = 0;
    for charge in charges {
        if charge.cents < 0 {
            return None;
        }
        if charge.status == ChargeStatus::Reversed || charge.authorized_at > now {
            continue;
        }
        let in_window = now - charge.authorized_at < chrono::Duration::days(FUNDING_WINDOW_DAYS);
        if in_window {
            counted_window_cents = counted_window_cents.checked_add(charge.cents)?;
        }
        if charge.authorized_at < following_since {
            // Prior history on a used card: offset what the bank counts,
            // but only once posted (a paired charge keeps its offset).
            if in_window
                && (charge.status == ChargeStatus::Posted
                    || charge.resolution == ChargeResolution::PairedToRelease)
            {
                offset_window_cents = offset_window_cents.checked_add(charge.cents)?;
            }
            continue;
        }
        match charge.resolution {
            ChargeResolution::PairedToRelease => {
                if in_window {
                    offset_window_cents = offset_window_cents.checked_add(charge.cents)?;
                }
            }
            ChargeResolution::ResolvedByPerson => {
                // A dismissed charge is offset only once posted.
                if in_window && charge.status == ChargeStatus::Posted {
                    offset_window_cents = offset_window_cents.checked_add(charge.cents)?;
                }
            }
            ChargeResolution::Unresolved => {
                if !in_window {
                    expired_unresolved_cents =
                        expired_unresolved_cents.checked_add(charge.cents)?;
                }
            }
        }
    }
    let mut refund_window_cents: Cents = 0;
    for refund in refunds {
        if refund.cents < 0 {
            return None;
        }
        if refund.status != ChargeStatus::Posted || refund.authorized_at > now {
            continue;
        }
        if now - refund.authorized_at < chrono::Duration::days(FUNDING_WINDOW_DAYS) {
            refund_window_cents = refund_window_cents.checked_add(refund.cents)?;
        }
    }
    let effective_offset = offset_window_cents
        .saturating_sub(refund_window_cents)
        .max(0);
    let limit_cents = if waiting_cents == 0 {
        0
    } else {
        waiting_cents
            .checked_add(effective_offset)?
            .saturating_sub(expired_unresolved_cents)
            .max(0)
    };
    // The room the bank will actually give: its limit minus the spend
    // it counts in the window, floored at zero. This is lower than
    // waiting minus unresolved whenever a pending prior hold or a
    // pending dismissed charge is counted but not offset, and lower
    // again when a posted refund has reduced the offsets.
    let chargeable_cents = limit_cents
        .saturating_sub(counted_window_cents.max(0))
        .max(0);
    Some(FundingTarget {
        waiting_cents,
        offset_window_cents: effective_offset,
        expired_unresolved_cents,
        refund_window_cents,
        limit_cents,
        chargeable_cents,
    })
}

/// Calculate the absolute `ALL_TIME` limit for an Airwallex card that follows
/// released bills, and what the vendor can charge under it.
///
/// Airwallex's `ALL_TIME` limit caps cumulative lifetime net spend on the card:
/// authorizations (`AUTHORIZED`) and cleared purchases (`CLEARED`) consume room,
/// while reversals (`REVERSED`), expirations (`EXPIRED`) and cleared refunds
/// (`CREDIT`) restore it. Charges never roll off a window.
///
/// ```text
/// effective_offset = max(0, lifetime_offsets − posted_refunds)
/// limit            = waiting + effective_offset
/// net_spend        = max(0, counted_debits − posted_refunds)
/// chargeable       = max(0, limit − net_spend)
/// ```
///
/// Releasing a bill raises `limit`; a paired charge moves from `waiting` into
/// `lifetime_offsets` without changing `limit`; a posted refund lowers `limit`
/// so restored room is not double-counted; an unresolved stray charge since
/// `following_since` is counted by Airwallex without being offset, eating room
/// dollar for dollar until a person pairs or dismisses it (once posted).
pub fn airwallex_funding_target(
    waiting: impl IntoIterator<Item = Cents>,
    charges: impl IntoIterator<Item = WindowCharge>,
    refunds: impl IntoIterator<Item = WindowRefund>,
    now: chrono::DateTime<chrono::Utc>,
    following_since: chrono::DateTime<chrono::Utc>,
) -> Option<FundingTarget> {
    let waiting_cents = waiting.into_iter().try_fold(0_i64, |sum, cents| {
        sum.checked_add(cents).filter(|_| cents >= 0)
    })?;
    let mut offset_cents: Cents = 0;
    let mut counted_debits: Cents = 0;
    for charge in charges {
        if charge.cents < 0 {
            return None;
        }
        if charge.status == ChargeStatus::Reversed || charge.authorized_at > now {
            continue;
        }
        counted_debits = counted_debits.checked_add(charge.cents)?;
        if charge.authorized_at < following_since {
            // Prior spend on an existing card: offset once posted (or if
            // paired to a release) so earlier history does not eat room.
            if charge.status == ChargeStatus::Posted
                || charge.resolution == ChargeResolution::PairedToRelease
            {
                offset_cents = offset_cents.checked_add(charge.cents)?;
            }
            continue;
        }
        match charge.resolution {
            ChargeResolution::PairedToRelease => {
                offset_cents = offset_cents.checked_add(charge.cents)?;
            }
            ChargeResolution::ResolvedByPerson => {
                if charge.status == ChargeStatus::Posted {
                    offset_cents = offset_cents.checked_add(charge.cents)?;
                }
            }
            ChargeResolution::Unresolved => {}
        }
    }
    let mut posted_refunds: Cents = 0;
    for refund in refunds {
        if refund.cents < 0 {
            return None;
        }
        if refund.status != ChargeStatus::Posted || refund.authorized_at > now {
            continue;
        }
        posted_refunds = posted_refunds.checked_add(refund.cents)?;
    }
    let effective_offset = offset_cents.saturating_sub(posted_refunds).max(0);
    let limit_cents = waiting_cents.checked_add(effective_offset)?;
    let net_spend = counted_debits.saturating_sub(posted_refunds).max(0);
    let chargeable_cents = limit_cents.saturating_sub(net_spend).max(0);
    Some(FundingTarget {
        waiting_cents,
        offset_window_cents: effective_offset,
        expired_unresolved_cents: 0,
        refund_window_cents: posted_refunds,
        limit_cents,
        chargeable_cents,
    })
}

#[cfg(test)]
mod funding_tests {
    use super::*;
    use chrono::{Duration, Utc};

    fn at(s: &str) -> chrono::DateTime<Utc> {
        s.parse().unwrap()
    }

    #[test]
    fn an_unresolved_charge_takes_room_until_a_person_resolves_it() {
        let now = at("2026-12-04T12:34:00Z");
        let since = now - Duration::days(1);
        let stray = WindowCharge {
            cents: 3000,
            resolution: ChargeResolution::Unresolved,
            authorized_at: now,
            status: ChargeStatus::Posted,
        };
        // The bank subtracts the stray while it counts, so the limit
        // stays at the release and the room is $70 — after 24 hours,
        // after 30 days, and after the stray leaves the yearly window.
        for later in [
            now,
            now + Duration::hours(24),
            now + Duration::days(30),
            now + Duration::days(FUNDING_WINDOW_DAYS),
            now + Duration::days(FUNDING_WINDOW_DAYS + 30),
        ] {
            let t = funding_target([10000], [stray], [], later, since).unwrap();
            assert_eq!(t.chargeable_cents, 7000, "at {later}");
        }
        let in_window =
            funding_target([10000], [stray], [], now + Duration::days(30), since).unwrap();
        assert_eq!(
            (in_window.limit_cents, in_window.expired_unresolved_cents),
            (10000, 0)
        );
        let expired =
            funding_target([10000], [stray], [], now + Duration::days(400), since).unwrap();
        assert_eq!(
            (expired.limit_cents, expired.expired_unresolved_cents),
            (7000, 3000)
        );
        // Room never goes negative. The stray below has already posted,
        // so resolving it restores the room at once, inside the window
        // too; a still-pending dismissed charge does not (see
        // `chargeable_is_the_room_the_bank_will_actually_give`).
        assert_eq!(
            funding_target([2000], [stray], [], now, since)
                .unwrap()
                .chargeable_cents,
            0
        );
        for resolution in [
            ChargeResolution::PairedToRelease,
            ChargeResolution::ResolvedByPerson,
        ] {
            let t = funding_target(
                [10000],
                [WindowCharge {
                    resolution,
                    ..stray
                }],
                [],
                now + Duration::days(30),
                since,
            )
            .unwrap();
            assert_eq!((t.limit_cents, t.chargeable_cents), (13000, 10000));
        }
    }

    #[test]
    fn prior_spend_on_a_used_card_is_offset_and_a_paid_amount_never_returns() {
        let now = at("2026-12-04T12:34:00Z");
        let since = now - Duration::days(10);
        let prior = WindowCharge {
            cents: 50000,
            resolution: ChargeResolution::Unresolved,
            authorized_at: since - Duration::days(20),
            status: ChargeStatus::Posted,
        };
        // $500 of earlier spend this year: the bank counts it, Payvy
        // offsets it, and the released $100 is fully chargeable.
        let t = funding_target([10000], [prior], [], now, since).unwrap();
        assert_eq!((t.limit_cents, t.chargeable_cents), (60000, 10000));
        // Prior spend that has left the window needs no offset.
        let t = funding_target(
            [10000],
            [WindowCharge {
                authorized_at: now - Duration::days(FUNDING_WINDOW_DAYS),
                ..prior
            }],
            [],
            now,
            now - Duration::days(300),
        )
        .unwrap();
        assert_eq!((t.limit_cents, t.chargeable_cents), (10000, 10000));

        // A charge paired to its release keeps the room at the second
        // release, and does not hand the first amount back after a day
        // or a month.
        let paid = WindowCharge {
            cents: 1500,
            resolution: ChargeResolution::PairedToRelease,
            authorized_at: now - Duration::minutes(1),
            status: ChargeStatus::Posted,
        };
        for later in [now, now + Duration::days(1), now + Duration::days(30)] {
            let t = funding_target([2600], [paid], [], later, since - Duration::days(1)).unwrap();
            assert_eq!((t.limit_cents, t.chargeable_cents), (4100, 2600));
        }
    }

    #[test]
    fn the_limit_preserves_the_second_release_and_rests_at_zero() {
        let now = at("2026-12-04T12:34:00Z");
        let since = now - Duration::days(1);
        let first = WindowCharge {
            cents: 1500,
            resolution: ChargeResolution::PairedToRelease,
            authorized_at: now - Duration::minutes(1),
            status: ChargeStatus::Posted,
        };
        let limit = |waiting: &[Cents], charges: &[WindowCharge]| {
            funding_target(
                waiting.iter().copied(),
                charges.iter().copied(),
                [],
                now,
                since,
            )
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
        // At exactly one window the paired charge stops counting.
        assert_eq!(
            limit(
                &[2600],
                &[WindowCharge {
                    authorized_at: now - Duration::days(FUNDING_WINDOW_DAYS),
                    ..first
                }]
            ),
            2600
        );
        assert_eq!(
            limit(
                &[2600],
                &[WindowCharge {
                    authorized_at: now - Duration::days(FUNDING_WINDOW_DAYS) + Duration::seconds(1),
                    ..first
                }]
            ),
            4100
        );
        assert!(funding_target([Cents::MAX], [first], [], now, since).is_none());
        assert!(funding_target([-1], [], [], now, since).is_none());
        assert!(
            funding_target([100], [WindowCharge { cents: -1, ..first }], [], now, since).is_none()
        );
    }

    #[test]
    fn a_posted_refund_inside_the_window_is_subtracted_from_the_offset() {
        let now = at("2026-12-04T12:34:00Z");
        let since = now - Duration::days(10);
        let paired = WindowCharge {
            cents: 10000,
            resolution: ChargeResolution::PairedToRelease,
            authorized_at: now - Duration::days(1),
            status: ChargeStatus::Posted,
        };
        let refund = |cents, status, at| WindowRefund {
            cents,
            status,
            authorized_at: at,
        };
        // $100 paired, $30 refunded and posted: the limit carries only
        // the net $70 offset. The bank still counts the $100 charge in
        // the window, so the room the vendor gets is $70, not $100.
        let t = funding_target(
            [10000],
            [paired],
            [refund(3000, ChargeStatus::Posted, now)],
            now,
            since,
        )
        .unwrap();
        assert_eq!(
            (
                t.limit_cents,
                t.chargeable_cents,
                t.refund_window_cents,
                t.offset_window_cents
            ),
            (17000, 7000, 3000, 7000)
        );
        // Refunds larger than the offsets floor the offset at zero.
        let t = funding_target(
            [10000],
            [paired],
            [refund(15000, ChargeStatus::Posted, now)],
            now,
            since,
        )
        .unwrap();
        assert_eq!((t.limit_cents, t.offset_window_cents), (10000, 0));
        // A pending or reversed refund, or one outside the window, does
        // not reduce the offset.
        for r in [
            refund(3000, ChargeStatus::Pending, now),
            refund(3000, ChargeStatus::Reversed, now),
            refund(
                3000,
                ChargeStatus::Posted,
                now - Duration::days(FUNDING_WINDOW_DAYS),
            ),
        ] {
            let t = funding_target([10000], [paired], [r], now, since).unwrap();
            assert_eq!((t.limit_cents, t.refund_window_cents), (20000, 0));
        }
        assert!(
            funding_target(
                [100],
                [],
                [refund(-1, ChargeStatus::Posted, now)],
                now,
                since
            )
            .is_none()
        );
    }

    #[test]
    fn pending_prior_and_dismissed_charges_are_not_offset_until_posted() {
        let now = at("2026-12-04T12:34:00Z");
        let since = now - Duration::days(10);
        let prior_pending = WindowCharge {
            cents: 5000,
            resolution: ChargeResolution::Unresolved,
            authorized_at: since - Duration::days(1),
            status: ChargeStatus::Pending,
        };
        // A prior hold still pending gives no offset: less room.
        let t = funding_target([10000], [prior_pending], [], now, since).unwrap();
        assert_eq!((t.limit_cents, t.offset_window_cents), (10000, 0));
        let t = funding_target(
            [10000],
            [WindowCharge {
                status: ChargeStatus::Posted,
                ..prior_pending
            }],
            [],
            now,
            since,
        )
        .unwrap();
        assert_eq!((t.limit_cents, t.offset_window_cents), (15000, 5000));

        let dismissed_pending = WindowCharge {
            cents: 3000,
            resolution: ChargeResolution::ResolvedByPerson,
            authorized_at: now - Duration::days(1),
            status: ChargeStatus::Pending,
        };
        let t = funding_target([10000], [dismissed_pending], [], now, since).unwrap();
        assert_eq!((t.limit_cents, t.offset_window_cents), (10000, 0));
        let t = funding_target(
            [10000],
            [WindowCharge {
                status: ChargeStatus::Posted,
                ..dismissed_pending
            }],
            [],
            now,
            since,
        )
        .unwrap();
        assert_eq!((t.limit_cents, t.offset_window_cents), (13000, 3000));

        // A charge paired to its release keeps its offset while pending.
        let paired_pending = WindowCharge {
            resolution: ChargeResolution::PairedToRelease,
            ..dismissed_pending
        };
        let t = funding_target([10000], [paired_pending], [], now, since).unwrap();
        assert_eq!((t.limit_cents, t.offset_window_cents), (13000, 3000));
    }

    #[test]
    fn chargeable_is_the_room_the_bank_will_actually_give() {
        let now = at("2026-12-04T12:34:00Z");
        let since = now - Duration::days(10);
        // A $50 pending hold from before following bills, plus $100
        // released: the bank counts the hold but Payvy does not offset
        // it, so the vendor can charge only $50.
        let prior_hold = WindowCharge {
            cents: 5000,
            resolution: ChargeResolution::Unresolved,
            authorized_at: since - Duration::days(1),
            status: ChargeStatus::Pending,
        };
        let t = funding_target([10000], [prior_hold], [], now, since).unwrap();
        assert_eq!((t.limit_cents, t.chargeable_cents), (10000, 5000));

        // A pending dismissed $30 charge, plus $100 released: $70
        // until it posts, then the full $100 once it joins the offsets.
        let dismissed = WindowCharge {
            cents: 3000,
            resolution: ChargeResolution::ResolvedByPerson,
            authorized_at: now - Duration::days(1),
            status: ChargeStatus::Pending,
        };
        let t = funding_target([10000], [dismissed], [], now, since).unwrap();
        assert_eq!((t.limit_cents, t.chargeable_cents), (10000, 7000));
        let t = funding_target(
            [10000],
            [WindowCharge {
                status: ChargeStatus::Posted,
                ..dismissed
            }],
            [],
            now,
            since,
        )
        .unwrap();
        assert_eq!((t.limit_cents, t.chargeable_cents), (13000, 10000));

        // A $30 posted refund of a $100 paired charge, plus $100
        // released: the refund reduces the offset to $70, and the
        // bank still counts the $100 charge, so the room is $70.
        let paired = WindowCharge {
            cents: 10000,
            resolution: ChargeResolution::PairedToRelease,
            authorized_at: now - Duration::days(1),
            status: ChargeStatus::Posted,
        };
        let refund = WindowRefund {
            cents: 3000,
            authorized_at: now,
            status: ChargeStatus::Posted,
        };
        let t = funding_target([10000], [paired], [refund], now, since).unwrap();
        assert_eq!((t.limit_cents, t.chargeable_cents), (17000, 7000));
        // Room never goes below zero.
        let t = funding_target([2000], [prior_hold], [], now, since).unwrap();
        assert_eq!(t.chargeable_cents, 0);
    }

    #[test]
    fn airwallex_release_raises_limit_and_charge_does_not_change_it() {
        let now = at("2026-12-04T12:34:00Z");
        let since = now - Duration::days(1);

        // Fresh card: $0 limit, $0 chargeable.
        let t = airwallex_funding_target([], [], [], now, since).unwrap();
        assert_eq!((t.limit_cents, t.chargeable_cents), (0, 0));

        // Release Bill 1 ($100): limit rises to $100, chargeable $100.
        let t = airwallex_funding_target([10_000], [], [], now, since).unwrap();
        assert_eq!((t.limit_cents, t.chargeable_cents), (10_000, 10_000));

        // Pending authorization for $100 lands before pairing: limit stays $100,
        // chargeable drops to $0 because Airwallex holds the $100 immediately.
        let pending = WindowCharge {
            cents: 10_000,
            resolution: ChargeResolution::Unresolved,
            authorized_at: now,
            status: ChargeStatus::Pending,
        };
        let t = airwallex_funding_target([10_000], [pending], [], now, since).unwrap();
        assert_eq!((t.limit_cents, t.chargeable_cents), (10_000, 0));

        // Charge posts and pairs to Bill 1: Bill 1 leaves waiting and enters offset,
        // so limit stays $100 (unchanged!) and chargeable stays $0.
        let paired = WindowCharge {
            resolution: ChargeResolution::PairedToRelease,
            status: ChargeStatus::Posted,
            ..pending
        };
        let t = airwallex_funding_target([], [paired], [], now, since).unwrap();
        assert_eq!((t.limit_cents, t.chargeable_cents), (10_000, 0));

        // Release Bill 2 ($250): limit rises to $350, chargeable $250.
        let t = airwallex_funding_target([25_000], [paired], [], now, since).unwrap();
        assert_eq!((t.limit_cents, t.chargeable_cents), (35_000, 25_000));

        // Even 500 days later (past any yearly window), ALL_TIME never rolls off.
        let far_future = now + Duration::days(500);
        let t = airwallex_funding_target([25_000], [paired], [], far_future, since).unwrap();
        assert_eq!((t.limit_cents, t.chargeable_cents), (35_000, 25_000));
    }

    #[test]
    fn airwallex_refund_restores_limit_without_double_counting() {
        let now = at("2026-12-04T12:34:00Z");
        let since = now - Duration::days(10);
        let paired = WindowCharge {
            cents: 10_000,
            resolution: ChargeResolution::PairedToRelease,
            authorized_at: now - Duration::days(2),
            status: ChargeStatus::Posted,
        };
        let refund = |cents, status| WindowRefund {
            cents,
            authorized_at: now,
            status,
        };

        // $100 paid, then $30 refunded: Airwallex restores $30 of net spend (now $70).
        // Payvy lowers the ALL_TIME limit to $70 so the $30 is not double-counted as room.
        let t = airwallex_funding_target(
            [],
            [paired],
            [refund(3_000, ChargeStatus::Posted)],
            now,
            since,
        )
        .unwrap();
        assert_eq!(
            (t.limit_cents, t.chargeable_cents, t.refund_window_cents),
            (7_000, 0, 3_000)
        );

        // With a $250 bill waiting alongside the $100 paid and $30 refunded:
        // limit = $250 + ($100 - $30) = $320; Airwallex net spend = $70; room = $250.
        let t = airwallex_funding_target(
            [25_000],
            [paired],
            [refund(3_000, ChargeStatus::Posted)],
            now,
            since,
        )
        .unwrap();
        assert_eq!((t.limit_cents, t.chargeable_cents), (32_000, 25_000));

        // Full $100 refund with nothing waiting brings limit back to $0, room $0.
        let t = airwallex_funding_target(
            [],
            [paired],
            [refund(10_000, ChargeStatus::Posted)],
            now,
            since,
        )
        .unwrap();
        assert_eq!((t.limit_cents, t.chargeable_cents), (0, 0));

        // Refund larger than offsets floors offset and net spend at 0; waiting stays exact.
        let t = airwallex_funding_target(
            [10_000],
            [paired],
            [refund(15_000, ChargeStatus::Posted)],
            now,
            since,
        )
        .unwrap();
        assert_eq!((t.limit_cents, t.chargeable_cents), (10_000, 10_000));

        // Pending or reversed refund does not change limit.
        for status in [ChargeStatus::Pending, ChargeStatus::Reversed] {
            let t = airwallex_funding_target([], [paired], [refund(3_000, status)], now, since)
                .unwrap();
            assert_eq!((t.limit_cents, t.refund_window_cents), (10_000, 0));
        }
    }

    #[test]
    fn airwallex_unresolved_stray_eats_room_and_reversal_restores_it() {
        let now = at("2026-12-04T12:34:00Z");
        let since = now - Duration::days(10);
        let stray = WindowCharge {
            cents: 3_000,
            resolution: ChargeResolution::Unresolved,
            authorized_at: now - Duration::hours(1),
            status: ChargeStatus::Pending,
        };

        // $100 released, $30 pending stray: limit $100, Airwallex counts $30, room $70.
        let t = airwallex_funding_target([10_000], [stray], [], now, since).unwrap();
        assert_eq!((t.limit_cents, t.chargeable_cents), (10_000, 7_000));

        // Reversed/expired stray stops counting: full $100 room is back.
        let reversed = WindowCharge {
            status: ChargeStatus::Reversed,
            ..stray
        };
        let t = airwallex_funding_target([10_000], [reversed], [], now, since).unwrap();
        assert_eq!((t.limit_cents, t.chargeable_cents), (10_000, 10_000));

        // Dismissed while still pending: not offset yet, room stays $70.
        let dismissed_pending = WindowCharge {
            resolution: ChargeResolution::ResolvedByPerson,
            status: ChargeStatus::Pending,
            ..stray
        };
        let t = airwallex_funding_target([10_000], [dismissed_pending], [], now, since).unwrap();
        assert_eq!((t.limit_cents, t.chargeable_cents), (10_000, 7_000));

        // Once the dismissed stray posts, it joins the offset: limit $130, room $100.
        let dismissed_posted = WindowCharge {
            status: ChargeStatus::Posted,
            ..dismissed_pending
        };
        let t = airwallex_funding_target([10_000], [dismissed_posted], [], now, since).unwrap();
        assert_eq!((t.limit_cents, t.chargeable_cents), (13_000, 10_000));

        // Prior posted spend on an existing card is offset regardless of age.
        let prior_old = WindowCharge {
            cents: 50_000,
            resolution: ChargeResolution::Unresolved,
            authorized_at: since - Duration::days(500),
            status: ChargeStatus::Posted,
        };
        let t = airwallex_funding_target([10_000], [prior_old], [], now, since).unwrap();
        assert_eq!((t.limit_cents, t.chargeable_cents), (60_000, 10_000));

        // Prior pending hold is not offset until posted.
        let prior_pending = WindowCharge {
            status: ChargeStatus::Pending,
            ..prior_old
        };
        let t = airwallex_funding_target([10_000], [prior_pending], [], now, since).unwrap();
        assert_eq!((t.limit_cents, t.chargeable_cents), (10_000, 0));

        // Negative amounts or overflow return None.
        assert!(airwallex_funding_target([-1], [], [], now, since).is_none());
        assert!(
            airwallex_funding_target([100], [WindowCharge { cents: -1, ..stray }], [], now, since)
                .is_none()
        );
        assert!(
            airwallex_funding_target(
                [100],
                [],
                [WindowRefund {
                    cents: -1,
                    authorized_at: now,
                    status: ChargeStatus::Posted,
                }],
                now,
                since,
            )
            .is_none()
        );
        assert!(
            airwallex_funding_target([Cents::MAX], [dismissed_posted], [], now, since).is_none()
        );
    }
}
