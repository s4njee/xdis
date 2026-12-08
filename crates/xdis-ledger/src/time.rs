//! Wall-clock helpers. Times are stored as Unix milliseconds and shown in UTC.

use std::time::{SystemTime, UNIX_EPOCH};

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Days since 1970-01-01 to a proleptic Gregorian (year, month, day). Howard Hinnant's
/// `civil_from_days`.
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = yoe + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

/// `2026-12-08 17:04Z`.
pub fn format_utc_ms(ms: i64) -> String {
    let secs = ms.div_euclid(1_000);
    let (y, m, d) = civil_from_days(secs.div_euclid(86_400));
    let sod = secs.rem_euclid(86_400);
    format!("{y:04}-{m:02}-{d:02} {:02}:{:02}Z", sod / 3_600, sod % 3_600 / 60)
}

/// `20261208`, used in run ids.
pub(crate) fn utc_date_compact(ms: i64) -> String {
    let (y, m, d) = civil_from_days(ms.div_euclid(1_000).div_euclid(86_400));
    format!("{y:04}{m:02}{d:02}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_known_instants() {
        assert_eq!(format_utc_ms(0), "1970-01-01 00:00Z");
        // 2026-12-08T17:04:05Z
        assert_eq!(format_utc_ms(1_796_749_445_000), "2026-12-08 17:04Z");
        assert_eq!(utc_date_compact(1_796_749_445_000), "20261208");
        // Leap day and a negative time.
        assert_eq!(format_utc_ms(951_782_400_000), "2000-02-29 00:00Z");
        assert_eq!(format_utc_ms(-60_000), "1969-12-31 23:59Z");
    }
}
