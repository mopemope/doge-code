//! UTC timestamps in RFC3339 form without a date/time dependency.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use toml::value::{Datetime, Offset};

/// Current UTC time as `YYYY-MM-DDTHH:MM:SS.mmmZ`.
pub fn now_rfc3339() -> String {
    // A clock before 1970 is treated as the epoch rather than failing.
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i128)
        .unwrap_or(0);
    format_rfc3339(millis)
}

/// Format milliseconds since the Unix epoch as `YYYY-MM-DDTHH:MM:SS.mmmZ` (UTC).
pub fn format_rfc3339(unix_millis: i128) -> String {
    let millis = unix_millis.rem_euclid(1000);
    let total_secs = unix_millis.div_euclid(1000);
    let days = total_secs.div_euclid(86_400) as i64;
    let secs_of_day = total_secs.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    let (hour, minute, second) = (
        secs_of_day / 3600,
        (secs_of_day % 3600) / 60,
        secs_of_day % 60,
    );
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z")
}

/// The cutoff for an age measured backwards from the current instant.
pub fn rfc3339_before(age: Duration) -> Option<String> {
    rfc3339_before_at(SystemTime::now(), age)
}

pub(crate) fn rfc3339_before_at(now: SystemTime, age: Duration) -> Option<String> {
    let at = now.checked_sub(age)?;
    let nanos = match at.duration_since(UNIX_EPOCH) {
        Ok(elapsed) => elapsed.as_nanos() as i128,
        Err(before) => -(before.duration().as_nanos() as i128),
    };
    let millis = nanos.div_euclid(1_000_000);
    let day = millis.div_euclid(86_400_000) as i64;
    let (year, _, _) = civil_from_days(day);
    (0..=9999).contains(&year).then(|| format_rfc3339(millis))
}

/// A sortable RFC 3339 instant. Normalize the UTC offset and retain the
/// original fraction (without trailing zeros) for exact decimal comparison.
pub(crate) fn parse_rfc3339(value: &str) -> Option<(i64, bool, &str)> {
    if !matches!(value.as_bytes().get(10), Some(b'T' | b't')) {
        return None;
    }
    let parsed: Datetime = value.parse().ok()?;
    let date = parsed.date?;
    let time = parsed.time?;
    let second = time.second?;
    let offset = match parsed.offset? {
        Offset::Z => 0,
        Offset::Custom { minutes } => i64::from(minutes) * 60,
    };
    let leap = second == 60;
    let seconds = days_from_civil(
        i64::from(date.year),
        i64::from(date.month),
        i64::from(date.day),
    ) * 86_400
        + i64::from(time.hour) * 3600
        + i64::from(time.minute) * 60
        + i64::from(second.min(59))
        - offset;
    // A leap second sorts after the last ordinary second of a UTC month.
    if leap
        && (seconds.rem_euclid(86_400) != 86_399
            || civil_from_days(seconds.div_euclid(86_400) + 1).2 != 1)
    {
        return None;
    }
    let fraction = value.get(19..)?.strip_prefix('.').map_or("", |suffix| {
        let end = suffix
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(suffix.len());
        suffix[..end].trim_end_matches('0')
    });
    Some((seconds, leap, fraction))
}

/// Inverse of `civil_from_days`, for a validated calendar date.
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = year - i64::from(month <= 2);
    let era = year.div_euclid(400);
    let yoe = year.rem_euclid(400);
    let month = (month + 9) % 12;
    let doy = (153 * month + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Days since 1970-01-01 to a proleptic Gregorian (year, month, day).
/// Howard Hinnant's `civil_from_days` algorithm.
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097); // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32; // [1, 31]
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32; // [1, 12]
    let year = yoe + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn epoch() {
        assert_eq!(format_rfc3339(0), "1970-01-01T00:00:00.000Z");
    }

    #[test]
    fn leap_day_with_millis() {
        assert_eq!(format_rfc3339(951_782_400_123), "2000-02-29T00:00:00.123Z");
    }

    #[test]
    fn after_2038() {
        // 2^31 seconds: the 32-bit time_t rollover.
        assert_eq!(
            format_rfc3339(2_147_483_648_123),
            "2038-01-19T03:14:08.123Z"
        );
        assert_eq!(
            format_rfc3339(4_102_444_800_000),
            "2100-01-01T00:00:00.000Z"
        );
    }

    #[test]
    fn end_of_day_and_year() {
        assert_eq!(
            format_rfc3339(1_798_761_599_999),
            "2026-12-31T23:59:59.999Z"
        );
    }

    #[test]
    fn now_has_rfc3339_shape() {
        let s = now_rfc3339();
        assert_eq!(s.len(), 24);
        assert!(s.ends_with('Z'));
        assert_eq!(&s[10..11], "T");
    }
}
