//! UTC timestamps as RFC 3339 strings, the form every `*_at` TEXT column
//! stores. Built on the `time` crate.

use time::format_description::well_known::Rfc3339;
use time::macros::format_description;
pub use time::{Duration, OffsetDateTime};

pub fn now() -> OffsetDateTime {
    OffsetDateTime::now_utc()
}

/// RFC 3339 in UTC (`…Z`), sub-seconds only when non-zero.
pub fn rfc3339(t: OffsetDateTime) -> String {
    // A listing has one for each file; this way it asks for memory only once.
    let mut out = Vec::with_capacity("2026-01-02T03:04:05.000000006Z".len());
    match t
        .to_offset(time::UtcOffset::UTC)
        .format_into(&mut out, &Rfc3339)
    {
        Ok(_) => String::from_utf8(out).unwrap_or_default(),
        Err(_) => String::new(),
    }
}

/// Fixed-width RFC 3339 with microseconds (`2026-01-02T03:04:05.000006Z`), so
/// plain string comparison orders correctly.
pub fn rfc3339_micros(t: OffsetDateTime) -> String {
    t.to_offset(time::UtcOffset::UTC)
        .format(format_description!(
            "[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:6]Z"
        ))
        .unwrap_or_default()
}

/// SQLite's `CURRENT_TIMESTAMP` form (`2026-01-02 03:04:05`).
pub fn sqlite(t: OffsetDateTime) -> String {
    t.to_offset(time::UtcOffset::UTC)
        .format(format_description!(
            "[year]-[month]-[day] [hour]:[minute]:[second]"
        ))
        .unwrap_or_default()
}

/// Compact, sortable, filename-safe UTC stamp (`20260102-030405`).
pub fn file_stamp(t: OffsetDateTime) -> String {
    t.to_offset(time::UtcOffset::UTC)
        .format(format_description!(
            "[year][month][day]-[hour][minute][second]"
        ))
        .unwrap_or_default()
}

/// Parses any RFC 3339 timestamp (`Z` or a numeric offset), or the form of
/// [`sqlite`].
pub fn parse(s: &str) -> Option<OffsetDateTime> {
    let rfc3339 = |s: &str| OffsetDateTime::parse(s, &Rfc3339).ok();
    rfc3339(s).or_else(|| rfc3339(&format!("{}Z", s.replacen(' ', "T", 1))))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_round_trip_and_order() {
        let t = OffsetDateTime::from_unix_timestamp_nanos(1_767_323_045_000_006_000).unwrap();
        assert_eq!(rfc3339_micros(t), "2026-01-02T03:04:05.000006Z");
        assert_eq!(sqlite(t), "2026-01-02 03:04:05");
        assert_eq!(file_stamp(t), "20260102-030405");
        assert_eq!(parse(&rfc3339(t)), Some(t));
        assert_eq!(parse(&sqlite(t)), t.replace_nanosecond(0).ok());
        assert_eq!(parse(""), None);
        // Rows written by older versions use a numeric offset.
        assert!(parse("2026-01-02T03:04:05+00:00").is_some());
        assert!(rfc3339_micros(t) < rfc3339_micros(t + Duration::microseconds(1)));
    }
}
