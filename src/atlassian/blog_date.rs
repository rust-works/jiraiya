//! The publication date of a Confluence blog post, which Confluence compares
//! titles within (#248).
//!
//! A space holds one blog post per title a day: a blog post may take the title
//! of one published on another date, but not of one published the same date.
//! Confluence dates a post in the site's time zone, and shows the date in the
//! post's web link (`/spaces/ENG/blog/2026/11/30/123/Title`). A post keeps its
//! date when renamed, so a rename is compared with the posts of its own date;
//! a new post takes the date of the day it is published.

use std::sync::LazyLock;

use jiff::civil::Date;
use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp};
use regex::Regex;

/// How near midnight a new post's date is taken as unknown: Confluence may
/// date it either side of midnight.
pub(crate) const MIDNIGHT_MARGIN: SignedDuration = SignedDuration::from_mins(5);

/// The date in a blog post's web link: `/spaces/KEY/blog/YYYY/MM/DD/...`, or
/// the older `/display/KEY/YYYY/MM/DD/...`.
static LINK_DATE: LazyLock<Regex> = LazyLock::new(|| {
    #[allow(clippy::expect_used)] // A literal pattern, exercised by the tests.
    Regex::new(r"(?:/blog|^/display/[^/]+)/(\d{4})/(\d{2})/(\d{2})/")
        .expect("the blog date pattern is valid")
});

/// The publication date in `webui`, a blog post's web link, or `None` when it
/// carries none.
pub(crate) fn link_date(webui: &str) -> Option<Date> {
    let captures = LINK_DATE.captures(webui)?;
    Date::new(
        captures[1].parse().ok()?,
        captures[2].parse().ok()?,
        captures[3].parse().ok()?,
    )
    .ok()
}

/// The date a blog post published at `now` would carry, in every zone of
/// `zones` (the site's, and the user's when known, each with the words that
/// name it when it has no IANA name), or why it cannot be told:
/// the zones give different dates, or `now` is within [`MIDNIGHT_MARGIN`] of
/// midnight in one of them. Refusing a title on a date that may be wrong
/// would refuse a post Confluence accepts, so an unknown date is not checked.
pub(crate) fn publication_date(now: Timestamp, zones: &[(&str, TimeZone)]) -> Result<Date, String> {
    let mut found: Option<(Date, &str)> = None;
    for (unnamed, zone) in zones {
        let name = zone.iana_name().unwrap_or(unnamed);
        let date = zone.to_datetime(now).date();
        let near_midnight = [
            now.checked_sub(MIDNIGHT_MARGIN),
            now.checked_add(MIDNIGHT_MARGIN),
        ]
        .into_iter()
        .flatten()
        .any(|edge| zone.to_datetime(edge).date() != date);
        if near_midnight {
            return Err(format!(
                "it is within {} minutes of midnight in {name}, so the date Confluence gives \
                 the post is not known",
                MIDNIGHT_MARGIN.as_mins()
            ));
        }
        match found {
            Some((first, first_name)) if first != date => {
                return Err(format!(
                    "it is {first} in {first_name} but {date} in {name}, and either could date \
                     the post"
                ));
            }
            Some(_) => {}
            None => found = Some((date, name)),
        }
    }
    found
        .map(|(date, _)| date)
        .ok_or_else(|| "no time zone is known".to_string())
}

/// The time now. Tests fix it with `fix_now`.
pub(crate) fn now() -> Timestamp {
    #[cfg(test)]
    if let Some(now) = FIXED_NOW.with(std::cell::Cell::get) {
        return now;
    }
    Timestamp::now()
}

#[cfg(test)]
thread_local! {
    static FIXED_NOW: std::cell::Cell<Option<Timestamp>> = const { std::cell::Cell::new(None) };
}

/// Fixes [`now`] on this thread at `at` until the guard is dropped.
#[cfg(test)]
pub(crate) fn fix_now(at: Timestamp) -> FixedNow {
    FIXED_NOW.with(|now| now.set(Some(at)));
    FixedNow
}

/// Unfixes [`now`] when dropped.
#[cfg(test)]
pub(crate) struct FixedNow;

#[cfg(test)]
impl Drop for FixedNow {
    fn drop(&mut self) {
        FIXED_NOW.with(|now| now.set(None));
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    const SITE: &str = "the site's time zone";
    const USER: &str = "your time zone";

    fn zone(name: &str) -> TimeZone {
        TimeZone::get(name).unwrap()
    }

    fn at(instant: &str) -> Timestamp {
        instant.parse().unwrap()
    }

    #[test]
    fn link_date_reads_the_date_of_a_blog_link() {
        assert_eq!(
            link_date("/spaces/ENG/blog/2026/11/30/123/Release+notes"),
            Some(jiff::civil::date(2026, 11, 30))
        );
        assert_eq!(
            link_date("/display/ENG/2026/01/02/Release+notes"),
            Some(jiff::civil::date(2026, 1, 2))
        );
    }

    #[test]
    fn link_date_finds_no_date_in_other_links() {
        for webui in [
            "",
            "/spaces/ENG/pages/123/Title",
            "/spaces/ENG/blog/2026/13/30/123/Title",
            "/x/2026/11/30/Title",
            "/spaces/ENG/blog/edit-v2/123",
        ] {
            assert_eq!(link_date(webui), None, "{webui}");
        }
    }

    #[test]
    fn publication_date_is_the_date_in_the_zone() {
        // 20:00 UTC is the next morning in Sydney (UTC+11 in November).
        let now = at("2026-11-24T20:00:00Z");
        assert_eq!(
            publication_date(now, &[(SITE, zone("Australia/Sydney"))]),
            Ok(jiff::civil::date(2026, 11, 25))
        );
        assert_eq!(
            publication_date(now, &[(SITE, TimeZone::UTC)]),
            Ok(jiff::civil::date(2026, 11, 24))
        );
    }

    #[test]
    fn publication_date_needs_every_zone_to_agree() {
        let now = at("2026-11-25T03:00:00Z");
        assert_eq!(
            publication_date(
                now,
                &[(SITE, zone("Australia/Sydney")), (USER, TimeZone::UTC)]
            ),
            Ok(jiff::civil::date(2026, 11, 25))
        );
        let error = publication_date(
            at("2026-11-24T20:00:00Z"),
            &[(SITE, zone("Australia/Sydney")), (USER, TimeZone::UTC)],
        )
        .unwrap_err();
        assert!(
            error.contains("2026-11-25 in Australia/Sydney but 2026-11-24 in UTC"),
            "{error}"
        );
    }

    #[test]
    fn publication_date_is_unknown_near_midnight() {
        for instant in [
            "2026-11-24T23:56:00Z",
            "2026-11-25T00:00:00Z",
            "2026-11-25T00:04:59Z",
        ] {
            let error = publication_date(at(instant), &[(SITE, TimeZone::UTC)]).unwrap_err();
            assert!(
                error.contains("within 5 minutes of midnight in UTC"),
                "{error}"
            );
        }
        assert!(publication_date(at("2026-11-24T23:54:59Z"), &[(SITE, TimeZone::UTC)]).is_ok());
        assert!(publication_date(at("2026-11-25T00:05:00Z"), &[(SITE, TimeZone::UTC)]).is_ok());
    }

    #[test]
    fn publication_date_names_an_unnamed_zone_by_its_words() {
        let fixed = TimeZone::fixed(jiff::tz::offset(1));
        let error = publication_date(at("2026-11-24T23:00:00Z"), &[(USER, fixed)]).unwrap_err();
        assert!(error.contains("midnight in your time zone"), "{error}");
    }

    #[test]
    fn publication_date_without_a_zone_is_unknown() {
        let error = publication_date(at("2026-11-25T12:00:00Z"), &[]).unwrap_err();
        assert_eq!(error, "no time zone is known");
    }

    #[test]
    fn now_can_be_fixed_and_unfixed() {
        let fixed = at("2026-11-25T12:00:00Z");
        {
            let _guard = fix_now(fixed);
            assert_eq!(now(), fixed);
        }
        assert_ne!(now(), fixed);
    }
}
