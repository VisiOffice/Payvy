//! Company calendar dates. Callers supply the instant and the configured zone.
use chrono::{DateTime, NaiveDate, NaiveTime, TimeZone, Utc};
pub use chrono_tz::Tz;
use icu_time::zone::iana::IanaParserExtended;

/// chrono-tz keeps aliases as distinct variants. Resolve their IANA names
/// before storing or comparing settings. UTC is Payvy's spelling of Etc/UTC.
pub fn parse_zone(name: &str) -> Result<Tz, String> {
    let invalid =
        || format!("expected an IANA time zone such as America/Los_Angeles, got {name:?}");
    name.parse::<Tz>().map_err(|_| invalid())?;
    if name != "UTC" && !name.contains('/') && name == name.to_ascii_uppercase() {
        return Err(invalid());
    }
    match IanaParserExtended::new().parse(name).canonical {
        "Etc/UTC" => Ok(Tz::UTC),
        canonical => canonical.parse().map_err(|_| invalid()),
    }
}

/// Command inputs must use a name, including when an optional field is supplied.
pub fn deserialize_zone<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Tz, D::Error> {
    let name = <String as serde::Deserialize>::deserialize(deserializer)?;
    parse_zone(&name).map_err(serde::de::Error::custom)
}

pub fn local_date(at: DateTime<Utc>, zone: Tz) -> NaiveDate {
    at.with_timezone(&zone).date_naive()
}

/// First instant of the date. For a repeated midnight use its first occurrence.
/// A skipped midnight (or skipped date) starts at the far side of the gap.
pub fn start_of_day(date: NaiveDate, zone: Tz) -> Option<DateTime<Utc>> {
    let midnight = date.and_time(NaiveTime::MIN);
    zone.from_local_datetime(&midnight)
        .earliest()
        .or_else(|| chrono_tz::GapInfo::new(&midnight, &zone)?.end)
        .map(|at| at.to_utc())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_aliases() {
        assert_eq!(parse_zone("US/Pacific"), parse_zone("America/Los_Angeles"));
        assert_eq!(parse_zone("Etc/UTC"), Ok(Tz::UTC));
        for name in ["PST", "EST", "+12:00", "America/Unknown"] {
            assert!(parse_zone(name).is_err(), "{name}");
        }
    }

    #[test]
    fn a_gap_at_midnight_starts_at_the_next_valid_instant() {
        let date = "2011-12-30".parse().unwrap();
        let next = start_of_day(date, chrono_tz::Pacific::Apia).unwrap();
        assert_eq!(
            next,
            "2011-12-30T10:00:00Z".parse::<DateTime<Utc>>().unwrap()
        );
        assert_eq!(
            local_date(next, chrono_tz::Pacific::Apia),
            date.succ_opt().unwrap()
        );
    }

    #[test]
    fn local_midnights_across_both_clock_changes() {
        for (zone, instant, expected) in [
            ("America/Los_Angeles", "2026-03-08T07:59:59Z", "2026-03-07"),
            ("America/Los_Angeles", "2026-03-08T08:00:00Z", "2026-03-08"),
            ("America/Los_Angeles", "2026-03-09T07:00:00Z", "2026-03-09"),
            ("America/Los_Angeles", "2026-11-01T07:00:00Z", "2026-11-01"),
            ("America/Los_Angeles", "2026-11-02T07:59:59Z", "2026-11-01"),
            ("America/Los_Angeles", "2026-11-02T08:00:00Z", "2026-11-02"),
            ("Pacific/Auckland", "2026-12-27T11:00:00Z", "2026-12-28"),
        ] {
            assert_eq!(
                local_date(instant.parse().unwrap(), parse_zone(zone).unwrap()),
                expected.parse::<NaiveDate>().unwrap(),
                "{instant} in {zone}"
            );
        }
    }
}
