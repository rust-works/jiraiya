//! A worklog's start time, taken in ISO 8601 / RFC 3339 and sent in the one
//! form Jira accepts, `yyyy-MM-ddTHH:mm:ss.SSS±hhmm` (#320).
//!
//! - A date-time with an offset or `Z` keeps its wall time and offset
//!   (`2026-11-29T09:00:00+10:00` becomes `2026-11-29T09:00:00.000+1000`).
//!   Jira's own form is one of these and is sent unchanged.
//! - A date-time without an offset is that wall time in the user's Jira
//!   profile time zone, the zone Jira shows and takes their worklog times in.
//!   A time the zone skips or repeats (a daylight-saving change) is refused.
//! - A bare date is the start of that day in the profile time zone.
//!
//! Nothing reads the machine's zone: the result must not depend on where
//! jiraiya runs.

use anyhow::{anyhow, bail, Result};
use jiff::civil::{Date, DateTime};
use jiff::fmt::temporal::{Pieces, PiecesOffset};
use jiff::tz::{AmbiguousOffset, Offset, TimeZone};
use jiff::Timestamp;

/// The forms accepted, for error messages.
const EXPECTED: &str =
    "an ISO 8601 / RFC 3339 calendar date or date-time, such as 2026-11-29T09:00:00+10:00, \
                        2026-11-29T09:00:00Z, 2026-11-29T09:00 (in your Jira profile's time \
                        zone), 2026-11-29 (the start of that day there), or Jira's own \
                        2026-11-29T09:00:00.000+1000";

/// The largest UTC offset Jira takes, as Java's `ZoneOffset` does: 18 hours.
const MAX_OFFSET_SECONDS: i32 = 18 * 60 * 60;

/// A parsed start time.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum WorklogStarted {
    /// An instant, already in Jira's form.
    Exact(String),
    /// A wall time with no offset, for the profile time zone.
    Local(DateTime),
    /// A date alone, whose start in the profile time zone is meant.
    Day(Date),
}

impl WorklogStarted {
    /// Parses `input`, refusing anything that is not an ISO 8601 date or
    /// date-time, and a bracketed time-zone annotation.
    pub(crate) fn parse(input: &str) -> Result<Self> {
        let reject = || anyhow!("the worklog start time {input:?} is not {EXPECTED}");
        let pieces = Pieces::parse(input.trim()).map_err(|_| reject())?;
        if pieces.time_zone_annotation().is_some() {
            bail!(
                "the worklog start time {input:?} names a time zone in brackets; give a UTC \
                 offset instead (e.g. 2026-11-29T09:00:00+10:00)"
            );
        }
        let Some(time) = pieces.time() else {
            return Ok(Self::Day(pieces.date()));
        };
        let datetime = pieces.date().to_datetime(time);
        let offset = match pieces.offset() {
            None => return Ok(Self::Local(datetime)),
            Some(PiecesOffset::Zulu) => Offset::UTC,
            Some(PiecesOffset::Numeric(numeric)) => numeric.offset(),
            Some(_) => return Err(reject()), // patchcov: coverage ignore-line reason="jiff's PiecesOffset is non_exhaustive; it has no other variant to parse"
        };
        // Jira (Java) takes offsets up to 18 hours; jiff takes up to 26.
        if offset.seconds().abs() > MAX_OFFSET_SECONDS {
            bail!(
                "the worklog start time {input:?} has the UTC offset {}, beyond the 18 hours \
                 Jira takes",
                rfc3339_offset(offset)
            );
        }
        // An instant beyond the range of time jiff holds.
        let instant = offset.to_timestamp(datetime).map_err(|_| reject())?;
        Ok(Self::Exact(jira_form(instant, offset)))
    }

    /// Whether the profile time zone is needed to convert it.
    pub(crate) fn needs_zone(&self) -> bool {
        !matches!(self, Self::Exact(_))
    }

    /// Jira's form of the start time, reading a local one in `zone`, named
    /// `zone_name` in messages.
    pub(crate) fn to_jira(&self, zone: &TimeZone, zone_name: &str) -> Result<String> {
        match self {
            Self::Exact(jira) => Ok(jira.clone()),
            Self::Local(datetime) => {
                let ambiguous = zone.to_ambiguous_timestamp(*datetime);
                match ambiguous.offset() {
                    AmbiguousOffset::Unambiguous { offset } => {
                        Ok(jira_form(ambiguous.unambiguous()?, offset))
                    }
                    AmbiguousOffset::Gap { before, after } => bail!(
                        "{datetime} does not exist in {zone_name} (the clocks skip it, from \
                         {} to {}); give a UTC offset (e.g. {})",
                        rfc3339_offset(before),
                        rfc3339_offset(after),
                        example(*datetime, before)
                    ),
                    AmbiguousOffset::Fold { before, after } => bail!(
                        "{datetime} happens twice in {zone_name} (at {} and at {}); give the \
                         UTC offset meant (e.g. {})",
                        rfc3339_offset(before),
                        rfc3339_offset(after),
                        example(*datetime, before)
                    ),
                }
            }
            Self::Day(date) => {
                // The first instant of the day, which is not midnight where a
                // daylight-saving change skips it.
                let start = date.to_zoned_datetime(zone.clone())?.start_of_day()?;
                Ok(jira_form(start.timestamp(), start.offset()))
            }
        }
    }
}

/// `datetime` at `offset` written in RFC 3339, for messages.
fn example(datetime: DateTime, offset: Offset) -> String {
    format!(
        "{}{}",
        datetime.strftime("%Y-%m-%dT%H:%M:%S"),
        rfc3339_offset(offset)
    )
}

/// `offset` as RFC 3339 writes it, `±hh:mm`, for messages. Seconds, which
/// only old local mean times have, are dropped.
fn rfc3339_offset(offset: Offset) -> String {
    let seconds = offset.seconds();
    let sign = if seconds < 0 { '-' } else { '+' };
    let minutes = seconds.unsigned_abs() / 60;
    format!("{sign}{:02}:{:02}", minutes / 60, minutes % 60)
}

/// `instant` in Jira's form, as the wall time at `offset`. An offset with
/// seconds, which `±hhmm` cannot carry, is written as UTC. Precision beyond
/// milliseconds is truncated.
fn jira_form(instant: Timestamp, offset: Offset) -> String {
    let offset = if offset.seconds() % 60 == 0 {
        offset
    } else {
        Offset::UTC
    };
    let datetime = offset.to_datetime(instant);
    let seconds = offset.seconds();
    let sign = if seconds < 0 { '-' } else { '+' };
    let minutes = seconds.unsigned_abs() / 60;
    format!(
        "{}.{:03}{sign}{:02}{:02}",
        datetime.strftime("%Y-%m-%dT%H:%M:%S"),
        datetime.millisecond(),
        minutes / 60,
        minutes % 60
    )
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    const ZONE: &str = "your Jira profile's time zone (Australia/Sydney)";

    fn sydney() -> TimeZone {
        TimeZone::get("Australia/Sydney").unwrap()
    }

    /// `input` as Jira's form, converted in Sydney.
    fn jira(input: &str) -> String {
        WorklogStarted::parse(input)
            .unwrap()
            .to_jira(&sydney(), ZONE)
            .unwrap()
    }

    #[test]
    fn an_offset_is_kept() {
        for (input, sent) in [
            ("2026-11-29T09:00:00+10:00", "2026-11-29T09:00:00.000+1000"),
            ("2026-11-29T09:00:00Z", "2026-11-29T09:00:00.000+0000"),
            ("2026-11-29T09:00:00z", "2026-11-29T09:00:00.000+0000"),
            ("2026-11-29T09:00Z", "2026-11-29T09:00:00.000+0000"),
            ("2026-11-29T09:00:00-05:30", "2026-11-29T09:00:00.000-0530"),
            ("2026-11-29T09:00:00+18:00", "2026-11-29T09:00:00.000+1800"),
            ("2026-11-29T09:00:00-18:00", "2026-11-29T09:00:00.000-1800"),
            (
                "2026-11-29T09:00:00.25+00:00",
                "2026-11-29T09:00:00.250+0000",
            ),
            (
                "2026-11-29T09:00:00.123456789Z",
                "2026-11-29T09:00:00.123+0000",
            ),
            ("2026-11-29 09:00:00+10:00", "2026-11-29T09:00:00.000+1000"),
            (" 2026-11-29T09:00:00Z ", "2026-11-29T09:00:00.000+0000"),
        ] {
            let parsed = WorklogStarted::parse(input).unwrap();
            assert!(!parsed.needs_zone(), "{input}");
            assert_eq!(parsed, WorklogStarted::Exact(sent.to_string()), "{input}");
            assert_eq!(jira(input), sent, "{input}");
        }
    }

    #[test]
    fn jiras_own_form_is_sent_unchanged() {
        for input in [
            "2026-11-29T09:00:00.000+1000",
            "2026-04-16T09:00:00.000+0000",
            "2026-04-16T09:00:00.000-0330",
        ] {
            assert_eq!(
                WorklogStarted::parse(input).unwrap(),
                WorklogStarted::Exact(input.to_string())
            );
        }
    }

    #[test]
    fn an_offset_with_seconds_is_sent_in_utc() {
        assert_eq!(
            jira("2026-11-29T09:00:00+01:00:30"),
            "2026-11-29T07:59:30.000+0000"
        );
    }

    #[test]
    fn a_time_without_an_offset_is_in_the_profile_zone() {
        // Sydney is UTC+11 in November (daylight saving), UTC+10 in June.
        let parsed = WorklogStarted::parse("2026-11-29T09:00").unwrap();
        assert!(parsed.needs_zone());
        assert_eq!(
            parsed.to_jira(&sydney(), ZONE).unwrap(),
            "2026-11-29T09:00:00.000+1100"
        );
        assert_eq!(jira("2026-06-01T09:00:00"), "2026-06-01T09:00:00.000+1000");
        assert_eq!(
            WorklogStarted::parse("2026-11-29T09:00:00")
                .unwrap()
                .to_jira(&TimeZone::UTC, "UTC")
                .unwrap(),
            "2026-11-29T09:00:00.000+0000"
        );
    }

    #[test]
    fn a_date_is_the_start_of_the_day_in_the_profile_zone() {
        let parsed = WorklogStarted::parse("2026-11-29").unwrap();
        assert!(parsed.needs_zone());
        assert_eq!(parsed, WorklogStarted::Day(jiff::civil::date(2026, 11, 29)));
        assert_eq!(jira("2026-11-29"), "2026-11-29T00:00:00.000+1100");
        assert_eq!(jira("2026-06-01"), "2026-06-01T00:00:00.000+1000");
    }

    #[test]
    fn a_day_that_skips_midnight_starts_at_its_first_instant() {
        // Santiago's clocks went from 00:00 to 01:00 on 2026-09-06.
        let santiago = TimeZone::get("America/Santiago").unwrap();
        assert_eq!(
            WorklogStarted::parse("2026-09-06")
                .unwrap()
                .to_jira(&santiago, "America/Santiago")
                .unwrap(),
            "2026-09-06T01:00:00.000-0300"
        );
    }

    #[test]
    fn a_skipped_time_is_refused() {
        // Sydney's clocks went from 02:00 to 03:00 on 2026-10-04.
        let err = WorklogStarted::parse("2026-10-04T02:30")
            .unwrap()
            .to_jira(&sydney(), ZONE)
            .unwrap_err()
            .to_string();
        assert_eq!(
            err,
            "2026-10-04T02:30:00 does not exist in your Jira profile's time zone \
             (Australia/Sydney) (the clocks skip it, from +10:00 to +11:00); give a UTC \
             offset (e.g. 2026-10-04T02:30:00+10:00)"
        );
    }

    #[test]
    fn a_skipped_time_west_of_utc_names_negative_offsets() {
        // New York's clocks went from 02:00 to 03:00 on 2026-03-08.
        let new_york = TimeZone::get("America/New_York").unwrap();
        let err = WorklogStarted::parse("2026-03-08T02:30")
            .unwrap()
            .to_jira(&new_york, "America/New_York")
            .unwrap_err()
            .to_string();
        assert!(
            err.contains(
                "from -05:00 to -04:00); give a UTC offset (e.g. 2026-03-08T02:30:00-05:00)"
            ),
            "{err}"
        );
    }

    #[test]
    fn a_repeated_time_is_refused() {
        // Sydney's clocks went from 03:00 back to 02:00 on 2026-04-05.
        let err = WorklogStarted::parse("2026-04-05T02:30:00")
            .unwrap()
            .to_jira(&sydney(), ZONE)
            .unwrap_err()
            .to_string();
        assert_eq!(
            err,
            "2026-04-05T02:30:00 happens twice in your Jira profile's time zone \
             (Australia/Sydney) (at +11:00 and at +10:00); give the UTC offset meant (e.g. \
             2026-04-05T02:30:00+11:00)"
        );
    }

    #[test]
    fn other_text_is_refused() {
        for input in [
            "",
            "yesterday",
            "29/11/2026",
            "2026-11-31",
            "2026-11-29T25:00",
            "2026-11-29T09:00:00+26:00",
            "2026-W48-7",
        ] {
            let err = WorklogStarted::parse(input).unwrap_err().to_string();
            assert_eq!(
                err,
                format!("the worklog start time {input:?} is not {EXPECTED}"),
                "{input}"
            );
        }
    }

    #[test]
    fn an_offset_beyond_18_hours_is_refused() {
        for (input, offset) in [
            ("2026-11-29T09:00:00+18:01", "+18:01"),
            ("2026-11-29T09:00:00-19:00", "-19:00"),
        ] {
            let err = WorklogStarted::parse(input).unwrap_err().to_string();
            assert_eq!(
                err,
                format!(
                    "the worklog start time {input:?} has the UTC offset {offset}, beyond the \
                     18 hours Jira takes"
                )
            );
        }
    }

    #[test]
    fn a_bracketed_zone_is_refused() {
        let err = WorklogStarted::parse("2026-11-29T09:00:00+11:00[Australia/Sydney]")
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("names a time zone in brackets; give a UTC offset instead"),
            "{err}"
        );
    }

    #[test]
    fn an_instant_out_of_range_is_refused() {
        let input = "9999-12-31T23:00:00-18:00";
        let err = WorklogStarted::parse(input).unwrap_err().to_string();
        assert_eq!(
            err,
            format!("the worklog start time {input:?} is not {EXPECTED}")
        );
        assert!(WorklogStarted::Day(Date::MIN)
            .to_jira(&sydney(), ZONE)
            .is_err());
        assert!(WorklogStarted::Local(DateTime::MAX)
            .to_jira(&sydney(), ZONE)
            .is_err());
    }

    #[test]
    fn a_zone_offset_with_seconds_is_sent_in_utc() {
        // Sydney kept local mean time, UTC+10:04:52, until 1895.
        assert_eq!(jira("1890-01-01T09:00"), "1889-12-31T22:55:08.000+0000");
    }
}
