//! RFC 3339 timestamp parsing into Unix epoch seconds.

use jiff::fmt::temporal::Pieces;

/// Parse an RFC 3339 timestamp string into Unix seconds, truncating fractional seconds.
pub(crate) fn parse(value: &str) -> Option<i64> {
    // Session logs use ISO 8601 / RFC 3339 'T'/'t' separators, not spaces.
    if value
        .as_bytes()
        .get(10)
        .is_none_or(|b| !matches!(b, b'T' | b't'))
    {
        return None;
    }
    let pieces = Pieces::parse(value).ok()?;
    let time = pieces.time()?;
    let offset = pieces.to_numeric_offset()?;
    // RFC 3339 offsets are bounded to ±23:59 (jiff's Temporal parser allows up to ±25:59:59).
    if offset.seconds().abs() >= 86_400 || pieces.time_zone_annotation().is_some() {
        return None;
    }
    offset
        .to_timestamp(pieces.date().to_datetime(time))
        .ok()
        .map(jiff::Timestamp::as_second)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_offsets_fractions_and_calendar_boundaries() {
        for (value, expected) in [
            ("1970-01-01T00:00:00Z", 0),
            ("2025-01-01t00:00:00Z", 1_735_689_600),
            ("2025-01-01T00:00:00z", 1_735_689_600),
            ("2025-01-01t00:00:00.123z", 1_735_689_600),
            ("1969-12-31T23:59:59Z", -1),
            ("1970-01-01T01:30:00.123456+01:30", 0),
            ("1969-12-31T22:30:00-01:30", 0),
            ("2000-02-29T00:00:00Z", 951_782_400),
            ("1900-03-01T00:00:00Z", -2_203_891_200),
            // POSIX/jiff clamps leap second :60 to :59.
            ("2016-12-31T23:59:60Z", 1_483_228_799),
        ] {
            assert_eq!(parse(value), Some(expected), "{value}");
        }
    }

    #[test]
    fn rejects_malformed_timestamps() {
        for value in [
            "2025-02-29T00:00:00Z",
            "1900-02-29T00:00:00Z",
            "2025-04-31T00:00:00Z",
            "2025-01-01T24:00:00Z",
            "2025-01-01T00:60:00Z",
            "2025-01-01T00:00:61Z",
            "2025-01-01T-1:00:00Z",
            "2025-01-01X00:00:00Z",
            "2025-01-01 00:00:00Z",
            "2025-01-01T00-00:00Z",
            "2025-01-01T00:00:00.Z",
            "2025-01-01T00:00:00+24:00",
            "2025-01-01T00:00:00+00:60",
            "2025-01-01T00:00:00+01-30",
            "2025-01-01T00:00:00+01:30junk",
            "2025-01-01T00:00:00Zjunk",
            "2025-01-01T00:00:00",
            "2025-01-01T00:00:00.123",
            "2025-01-01T00:00:00é",
            "1735787045",
        ] {
            assert_eq!(parse(value), None, "{value}");
        }
    }
}
