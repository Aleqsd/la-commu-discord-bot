//! HTTP dates (`email.utils.parsedate_tz` for `Retry-After`, and cookie `Expires`): IMF-fixdate
//! (`Sun, 06 Nov 1994 08:49:37 GMT`), RFC 850 (`Sunday, 06-Nov-94 08:49:37 GMT`), asctime
//! (`Sun Nov  6 08:49:37 1994`) and the Netscape cookie form (`Sun, 06-Nov-1994 08:49:37 GMT`),
//! with an optional numeric zone (`+0200`).

use crate::budget::days_from_civil;

fn month(name: &str) -> Option<u32> {
    let m = match name.get(..3)?.to_ascii_lowercase().as_str() {
        "jan" => 1,
        "feb" => 2,
        "mar" => 3,
        "apr" => 4,
        "may" => 5,
        "jun" => 6,
        "jul" => 7,
        "aug" => 8,
        "sep" => 9,
        "oct" => 10,
        "nov" => 11,
        "dec" => 12,
        _ => return None,
    };
    Some(m)
}

fn is_weekday(s: &str) -> bool {
    let t = s.trim_end_matches(',').to_ascii_lowercase();
    ["mon", "tue", "wed", "thu", "fri", "sat", "sun"]
        .iter()
        .any(|d| t.starts_with(d))
}

fn time_of_day(s: &str) -> Option<i64> {
    let mut parts = s.split(':');
    let h: i64 = parts.next()?.parse().ok()?;
    let m: i64 = parts.next()?.parse().ok()?;
    let sec: i64 = match parts.next() {
        Some(v) => v.parse().ok()?,
        None => 0,
    };
    if parts.next().is_some()
        || !(0..24).contains(&h)
        || !(0..60).contains(&m)
        || !(0..=61).contains(&sec)
    {
        return None;
    }
    Some(h * 3600 + m * 60 + sec)
}

fn zone_offset(s: &str) -> Option<i64> {
    match s.to_ascii_uppercase().as_str() {
        "GMT" | "UT" | "UTC" | "Z" => return Some(0),
        _ => {}
    }
    let (sign, digits) = match s.as_bytes().first() {
        Some(b'+') => (1, s.get(1..)?),
        Some(b'-') => (-1, s.get(1..)?),
        _ => return None,
    };
    if digits.len() != 4 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let v: i64 = digits.parse().ok()?;
    Some(sign * ((v / 100) * 3600 + (v % 100) * 60))
}

fn year(s: &str) -> Option<i64> {
    let y: i64 = s.parse().ok()?;
    Some(match (s.len(), y) {
        // Two-digit years, as `parsedate_tz`: 00-68 → 2000s, 69-99 → 1900s.
        (2, 0..=68) => 2000 + y,
        (2, _) => 1900 + y,
        _ => y,
    })
}

/// Parses an HTTP date into Unix seconds; `None` when it does not parse.
pub fn parse(s: &str) -> Option<i64> {
    let mut tokens: Vec<&str> = s.split_whitespace().collect();
    if tokens.first().is_some_and(|t| is_weekday(t)) {
        tokens.remove(0);
    }
    let (y, mo, d, secs, zone) = match tokens.as_slice() {
        // `06 Nov 1994 08:49:37 GMT`
        [day, mon, yr, t, rest @ ..] if day.bytes().all(|b| b.is_ascii_digit()) => (
            year(yr)?,
            month(mon)?,
            day.parse::<u32>().ok()?,
            time_of_day(t)?,
            rest.first().copied(),
        ),
        // `06-Nov-94 08:49:37 GMT` / `06-Nov-1994 08:49:37 GMT`
        [dmy, t, rest @ ..] if dmy.contains('-') => {
            let mut p = dmy.split('-');
            let day = p.next()?.parse::<u32>().ok()?;
            let mon = month(p.next()?)?;
            let yr = year(p.next()?)?;
            (yr, mon, day, time_of_day(t)?, rest.first().copied())
        }
        // asctime: `Nov  6 08:49:37 1994`
        [mon, day, t, yr, rest @ ..] => (
            year(yr)?,
            month(mon)?,
            day.parse::<u32>().ok()?,
            time_of_day(t)?,
            rest.first().copied(),
        ),
        _ => return None,
    };
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) {
        return None;
    }
    let offset = match zone {
        Some(z) => zone_offset(z).unwrap_or(0),
        None => 0,
    };
    Some(days_from_civil(y, mo, d) * 86_400 + secs - offset)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats() {
        let want = Some(784_111_777);
        assert_eq!(parse("Sun, 06 Nov 1994 08:49:37 GMT"), want);
        assert_eq!(parse("Sunday, 06-Nov-94 08:49:37 GMT"), want);
        assert_eq!(parse("Sun Nov  6 08:49:37 1994"), want);
        assert_eq!(parse("Sun, 06-Nov-1994 08:49:37 GMT"), want);
        assert_eq!(parse("Sun, 06 Nov 1994 10:49:37 +0200"), want);
        assert_eq!(parse("soon"), None);
        assert_eq!(parse(""), None);
    }
}
