//! The daily account guard (design 2.7): UTC day keys and the admission and completion shares of
//! the `budget` table. `rows_est` is an estimate that only has to stop runaway usage.

pub const DAY_MS: u64 = 86_400_000;

/// Rows estimated for an admission of `n` sources: `12 + 10 × n`.
pub fn admission_rows(n_sources: i64) -> i64 {
    12 + 10 * n_sources
}

/// Rows estimated for a finished source: `3 × job_count + 2`.
pub fn source_rows(job_count: i64) -> i64 {
    3 * job_count + 2
}

/// Which meter refuses an admission of `new_sources` sources, if any: `sources` when
/// `sources + new > sources_max`, else `rows` when `rows_est ≥ rows_max`.
pub fn refusal(
    sources: i64,
    rows_est: i64,
    new_sources: i64,
    sources_max: i64,
    rows_max: i64,
) -> Option<&'static str> {
    if sources + new_sources > sources_max {
        Some("sources")
    } else if rows_est >= rows_max {
        Some("rows")
    } else {
        None
    }
}

/// Days since 1970-01-01 to a proleptic Gregorian `(year, month, day)` (Howard Hinnant's
/// `civil_from_days`).
pub fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (y, m as u32, d as u32)
}

/// `(year, month, day)` to days since 1970-01-01.
pub fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let m = i64::from(m);
    let mp = if m > 2 { m - 3 } else { m + 9 };
    let doy = (153 * mp + 2) / 5 + i64::from(d) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// The UTC day of `ms` as `YYYY-MM-DD` (the `budget.day` key).
pub fn day_key(ms: u64) -> String {
    let days = i64::try_from(ms / DAY_MS).unwrap_or(0);
    let (y, m, d) = civil_from_days(days);
    format!("{y:04}-{m:02}-{d:02}")
}

/// The Unix time (seconds) of the next 00:00 UTC after `ms` (STR-N8's `unix`).
pub fn next_midnight_unix(ms: u64) -> i64 {
    let days = i64::try_from(ms / DAY_MS).unwrap_or(0);
    (days + 1) * 86_400
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn day_keys() {
        assert_eq!(day_key(0), "1970-01-01");
        // 2026-11-24T12:00:00Z
        assert_eq!(day_key(1_795_521_600_000), "2026-11-24");
        assert_eq!(day_key(1_795_521_600_000 - 12 * 3_600_000), "2026-11-24");
        assert_eq!(
            day_key(1_795_521_600_000 - 12 * 3_600_000 - 1),
            "2026-11-23"
        );
        assert_eq!(next_midnight_unix(1_795_521_600_000), 1_795_564_800);
        for days in [-1000, 0, 59, 60, 365, 10_957, 20_781, 100_000] {
            let (y, m, d) = civil_from_days(days);
            assert_eq!(days_from_civil(y, m, d), days);
        }
        assert_eq!(civil_from_days(11_016), (2000, 2, 29));
    }

    #[test]
    fn shares_and_refusal() {
        assert_eq!(admission_rows(3), 42);
        assert_eq!(source_rows(5), 17);
        assert_eq!(refusal(398, 0, 3, 400, 20_000), Some("sources"));
        assert_eq!(refusal(397, 0, 3, 400, 20_000), None);
        assert_eq!(refusal(0, 20_000, 1, 400, 20_000), Some("rows"));
    }
}
