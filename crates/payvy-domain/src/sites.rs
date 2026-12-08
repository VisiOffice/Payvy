//! A site's calendar and the facts that can be derived from its purchase orders.
use crate::Cents;
use chrono::{Days, Months, NaiveDate};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use uuid::Uuid;

pub fn bill_site<T: Copy + PartialEq>(sites: impl IntoIterator<Item = Option<T>>) -> Option<T> {
    let mut sites = sites.into_iter();
    let first = sites.next()??;
    sites.all(|s| s == Some(first)).then_some(first)
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(tag = "cadence", rename_all = "snake_case", deny_unknown_fields)]
pub enum Cadence {
    Monthly,
    EveryDays { every_days: u16 },
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct Expectation {
    pub expected_cents: Cents,
    pub anchor_date: NaiveDate,
    #[serde(flatten)]
    pub cadence: Cadence,
}

#[derive(Debug, Clone, Serialize)]
pub struct Period {
    pub start: NaiveDate,
    pub end: NaiveDate,
    pub po_ids: Vec<Uuid>,
    pub bill_ids: Vec<Uuid>,
    pub missing: bool,
    pub extra: bool,
    pub amount_differs: Vec<Uuid>,
}

pub struct PeriodPo {
    pub id: Uuid,
    pub start: NaiveDate,
    pub end: NaiveDate,
    pub bills: Vec<(Uuid, Cents)>,
}

impl Expectation {
    pub fn valid(&self) -> bool {
        self.expected_cents >= 0
            && match self.cadence {
                Cadence::Monthly => true,
                Cadence::EveryDays { every_days } => (1..=366).contains(&every_days),
            }
    }

    fn start(&self, index: u32) -> Option<NaiveDate> {
        match self.cadence {
            Cadence::Monthly => self.anchor_date.checked_add_months(Months::new(index)),
            Cadence::EveryDays { every_days } => self
                .anchor_date
                .checked_add_days(Days::new(u64::from(every_days) * u64::from(index))),
        }
    }

    pub fn periods(
        &self,
        today: NaiveDate,
        grace_days: i32,
        tolerance: Cents,
        pos: &[PeriodPo],
        unallocated: &[(NaiveDate, Uuid, Cents)],
    ) -> Vec<Period> {
        if !self.valid() || today < self.anchor_date {
            return Vec::new();
        }
        let mut calendar = Vec::new();
        for index in 0.. {
            let Some(start) = self.start(index) else {
                break;
            };
            if start > today {
                break;
            }
            let end = self
                .start(index + 1)
                .and_then(|d| d.pred_opt())
                .unwrap_or(NaiveDate::MAX);
            calendar.push((start, end));
        }
        // Group allocations by the exact service period. Several POs can
        // authorize the same period and a split bill counts there only once.
        let mut groups = BTreeMap::<_, (Vec<Uuid>, BTreeMap<Uuid, Cents>)>::new();
        let mut covered_slots = std::collections::BTreeSet::new();
        for po in pos
            .iter()
            .filter(|p| p.end >= self.anchor_date && p.start <= today)
        {
            let (ids, bills) = groups.entry((po.start, po.end)).or_default();
            ids.push(po.id);
            bills.extend(po.bills.iter().copied());
            // Keep missing-invoice checks for gaps. A one-day overlap with
            // the next cadence slot does not fulfil that next expectation.
            let mut best = None;
            for &(start, end) in &calendar {
                let overlap = (po.end.min(end) - po.start.max(start)).num_days() + 1;
                if overlap > 0 && best.is_none_or(|(days, _)| overlap > days) {
                    best = Some((overlap, start));
                }
                if po.start <= start && end <= po.end {
                    covered_slots.insert(start);
                }
            }
            if let Some((_, start)) = best {
                covered_slots.insert(start);
            }
        }
        for &(start, end) in &calendar {
            if !covered_slots.contains(&start) {
                groups.entry((start, end)).or_default();
            }
        }
        for &(date, id, amount) in unallocated {
            if date < self.anchor_date || date > today {
                continue;
            }
            let mut dated = groups
                .iter()
                .filter(|((s, e), (pos, _))| !pos.is_empty() && *s <= date && date <= *e);
            let period = match (dated.next(), dated.next()) {
                (Some((&period, _)), None) => Some(period),
                (None, _) => calendar
                    .iter()
                    .copied()
                    .find(|&(s, e)| s <= date && date <= e),
                _ => None, // Overlapping, distinct service periods need an allocation.
            };
            if let Some(period) = period {
                groups.entry(period).or_default().1.insert(id, amount);
            }
        }
        groups
            .into_iter()
            .rev()
            .map(|((start, end), (po_ids, bills))| Period {
                start,
                end,
                po_ids,
                missing: bills.is_empty() && (today - end).num_days() > i64::from(grace_days),
                extra: bills.len() > 1,
                amount_differs: bills
                    .iter()
                    .filter(|(_, amount)| {
                        amount.abs_diff(self.expected_cents) > tolerance.unsigned_abs()
                    })
                    .map(|(id, _)| *id)
                    .collect(),
                bill_ids: bills.into_keys().collect(),
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn date(s: &str) -> NaiveDate {
        s.parse().unwrap()
    }
    #[test]
    fn only_unanimous_live_allocations_name_a_site() {
        assert_eq!(bill_site::<u8>([]), None);
        assert_eq!(bill_site([Some(1), None]), None);
        assert_eq!(bill_site([Some(1), Some(2)]), None);
        assert_eq!(bill_site([Some(1), Some(1)]), Some(1));
    }
    #[test]
    fn months_keep_the_anchor_after_february_and_days_cross_leap_day() {
        let mut e = Expectation {
            expected_cents: 100,
            cadence: Cadence::Monthly,
            anchor_date: date("2024-01-31"),
        };
        let p = e.periods(date("2024-03-31"), 10, 0, &[], &[]);
        assert_eq!(
            (p[1].start, p[1].end),
            (date("2024-02-29"), date("2024-03-30"))
        );
        assert_eq!(p[0].start, date("2024-03-31"));
        e.anchor_date = date("2023-01-31");
        assert_eq!(e.start(1), Some(date("2023-02-28")));
        e.anchor_date = date("2024-02-02");
        e.cadence = Cadence::EveryDays { every_days: 28 };
        assert_eq!(e.start(1), Some(date("2024-03-01")));
    }
    #[test]
    fn grace_and_cents_are_exact_and_multiple_allocations_count_once() {
        let e = Expectation {
            expected_cents: 99,
            cadence: Cadence::Monthly,
            anchor_date: date("2024-01-01"),
        };
        assert!(!e.periods(date("2024-02-10"), 10, 0, &[], &[])[1].missing);
        assert!(e.periods(date("2024-02-11"), 10, 0, &[], &[])[1].missing);
        let a = Uuid::from_u128(1);
        let b = Uuid::from_u128(2);
        let po = PeriodPo {
            id: a,
            start: date("2024-01-20"),
            end: date("2024-01-28"),
            bills: vec![(a, 99), (a, 99), (b, 100)],
        };
        let p = e.periods(date("2024-01-20"), 10, 0, std::slice::from_ref(&po), &[]);
        assert!(p[0].extra);
        assert!(!p[0].missing);
        assert_eq!(p[0].amount_differs, [b]);
        assert!(
            e.periods(date("2024-01-20"), 10, 1, &[po], &[])[0]
                .amount_differs
                .is_empty()
        );
    }
}
