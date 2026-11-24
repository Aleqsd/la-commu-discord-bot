//! Trust and rate limiting (`bot/limits.py`, spec §12): the trust rule, the URL caps and the
//! sliding-window decision. Pure: the Store DO keeps the stamps (wall-clock milliseconds) and
//! calls [`decide`].

use rustc_hash::FxHashSet;

pub const MAX_URLS_PER_REQUEST: usize = 20;
pub const MAX_URLS_PER_REQUEST_TRUSTED: usize = 50;
pub const HOUR_MS: i64 = 3_600_000;
pub const DAY_MS: i64 = 86_400_000;

/// `ADMINISTRATOR` (`1 << 3`).
pub const ADMINISTRATOR: u64 = 0x8;
/// `MANAGE_GUILD` (`1 << 5`).
pub const MANAGE_GUILD: u64 = 0x20;

/// TRUST-1 (`is_trusted`): a listed user id, or Administrator / Manage Server in the channel.
/// `permissions` is the interaction's `member.permissions` (`None` when missing or invalid).
pub fn is_trusted(user_id: u64, permissions: Option<u64>, trusted: &FxHashSet<u64>) -> bool {
    if trusted.contains(&user_id) {
        return true;
    }
    match permissions {
        Some(p) => p & (ADMINISTRATOR | MANAGE_GUILD) != 0,
        None => false,
    }
}

/// `max_urls_for(trusted)`.
pub fn max_urls_for(trusted: bool) -> usize {
    if trusted {
        MAX_URLS_PER_REQUEST_TRUSTED
    } else {
        MAX_URLS_PER_REQUEST
    }
}

/// A blocked request: the window that blocks longest.
#[derive(Debug, Clone, PartialEq)]
pub struct Blocked {
    /// Seconds until a request is allowed again.
    pub retry_after_s: f64,
    /// `hour` or `day`.
    pub window: &'static str,
    pub limit: i64,
}

/// The windows in force: `("hour", 3600 s, max_per_hour)` and `("day", 86400 s, max_per_day)`,
/// each only when its limit is above 0.
pub fn windows(max_per_hour: i64, max_per_day: i64) -> Vec<(&'static str, i64, i64)> {
    [
        ("hour", HOUR_MS, max_per_hour),
        ("day", DAY_MS, max_per_day),
    ]
    .into_iter()
    .filter(|(_, _, limit)| *limit > 0)
    .collect()
}

/// The largest active window (`horizon`), 0 when none is active.
pub fn horizon_ms(max_per_hour: i64, max_per_day: i64) -> i64 {
    windows(max_per_hour, max_per_day)
        .iter()
        .map(|(_, ms, _)| *ms)
        .max()
        .unwrap_or(0)
}

/// `RequestRateLimiter.acquire` without the recording: `stamps` are the user's stamps
/// (milliseconds, ascending). Stamps at or before `now - horizon` are ignored; the window that
/// blocks longest wins, the hour on a tie. `None` means allowed (the caller records `now`).
pub fn decide(stamps: &[i64], now: i64, max_per_hour: i64, max_per_day: i64) -> Option<Blocked> {
    let active = windows(max_per_hour, max_per_day);
    if active.is_empty() {
        return None;
    }
    let horizon = horizon_ms(max_per_hour, max_per_day);
    let live: Vec<i64> = stamps
        .iter()
        .copied()
        .filter(|s| *s > now - horizon)
        .collect();
    let mut blocked: Option<(i64, &'static str, i64)> = None;
    for (name, window, limit) in active {
        let recent: Vec<i64> = live.iter().copied().filter(|s| *s > now - window).collect();
        let count = i64::try_from(recent.len()).unwrap_or(i64::MAX);
        if count < limit {
            continue;
        }
        let idx = usize::try_from(count - limit).unwrap_or(0);
        let retry_after = recent.get(idx).copied().unwrap_or(now) + window - now;
        if blocked.is_none_or(|(best, _, _)| retry_after > best) {
            blocked = Some((retry_after, name, limit));
        }
    }
    blocked.map(|(ms, window, limit)| Blocked {
        retry_after_s: ms as f64 / 1000.0,
        window,
        limit,
    })
}

/// STR-02's timestamp: `int((utcnow() + ceil(retry_after)).timestamp())`.
pub fn retry_unix(now_ms: u64, retry_after_s: f64) -> i64 {
    let now_s = now_ms as f64 / 1000.0;
    (now_s + retry_after_s.ceil()).floor() as i64
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A test double of `RequestRateLimiter` over [`decide`] (seconds, like the Python tests).
    struct Limiter {
        hour: i64,
        day: i64,
        stamps: Vec<i64>,
    }

    impl Limiter {
        fn acquire(&mut self, now_s: i64) -> Result<i64, Blocked> {
            let now = now_s * 1000;
            match decide(&self.stamps, now, self.hour, self.day) {
                Some(b) => Err(b),
                None => {
                    if !windows(self.hour, self.day).is_empty() {
                        self.stamps.push(now);
                    }
                    Ok(now)
                }
            }
        }

        fn release(&mut self, stamp: i64) {
            if let Some(i) = self.stamps.iter().position(|s| *s == stamp) {
                self.stamps.remove(i);
            }
        }
    }

    #[test]
    fn lim_01_hourly_window_slides() {
        let mut l = Limiter {
            hour: 3,
            day: 0,
            stamps: vec![],
        };
        for t in [1000, 1060, 1120] {
            assert!(l.acquire(t).is_ok());
        }
        let b = l.acquire(1180).unwrap_err();
        assert_eq!((b.window, b.limit, b.retry_after_s), ("hour", 3, 3420.0));
        assert!(l.acquire(1180 + 3420 - 1).is_err());
        assert!(l.acquire(1180 + 3420 + 1).is_ok());
        assert!(l.acquire(1180 + 3420 + 1).is_err());
    }

    #[test]
    fn lim_02_daily_limit() {
        let mut l = Limiter {
            hour: 100,
            day: 4,
            stamps: vec![],
        };
        for i in 0..4 {
            assert!(l.acquire(i * 7200).is_ok());
        }
        let b = l.acquire(4 * 7200).unwrap_err();
        assert_eq!((b.window, b.limit), ("day", 4));
        assert_eq!(b.retry_after_s, 86400.0 - 8.0 * 3600.0);
        assert!(l.acquire(4 * 7200 + 86400 - 8 * 3600).is_ok());
    }

    #[test]
    fn lim_03_windows_and_users() {
        let mut u1 = Limiter {
            hour: 1,
            day: 2,
            stamps: vec![],
        };
        let mut u2 = Limiter {
            hour: 1,
            day: 2,
            stamps: vec![],
        };
        assert!(u1.acquire(0).is_ok());
        assert!(u1.acquire(1).is_err());
        assert!(u2.acquire(1).is_ok());
        assert!(u1.acquire(3600).is_ok());
        assert_eq!(u1.acquire(7200).unwrap_err().window, "day");
        assert!(u1.acquire(86400 + 3600).is_ok());
    }

    #[test]
    fn lim_04_zero_disables() {
        let mut l = Limiter {
            hour: 0,
            day: 0,
            stamps: vec![],
        };
        for t in 0..500 {
            assert!(l.acquire(t).is_ok());
        }
        assert!(l.stamps.is_empty());
    }

    #[test]
    fn lim_05_and_06_trust_and_caps() {
        let listed: FxHashSet<u64> = [42].into_iter().collect();
        assert!(is_trusted(1, Some(MANAGE_GUILD), &FxHashSet::default()));
        assert!(is_trusted(1, Some(ADMINISTRATOR), &FxHashSet::default()));
        assert!(is_trusted(42, None, &listed));
        assert!(!is_trusted(1, Some(1 << 11), &listed));
        assert!(!is_trusted(1, None, &listed));
        assert_eq!(max_urls_for(false), 20);
        assert_eq!(max_urls_for(true), 50);
    }

    #[test]
    fn lim_07_release() {
        let mut l = Limiter {
            hour: 2,
            day: 0,
            stamps: vec![],
        };
        let first = l.acquire(0).unwrap();
        assert!(l.acquire(1).is_ok());
        assert!(l.acquire(2).is_err());
        l.release(first);
        assert!(l.acquire(3).is_ok());
        assert!(l.acquire(4).is_err());
        l.release(first);
        assert!(l.acquire(5).is_err());
    }

    #[test]
    fn longest_wait_wins_and_a_tie_keeps_the_hour() {
        // The day blocks longer: day wins.
        assert_eq!(decide(&[0], 1, 1, 1).unwrap().window, "day");
        assert_eq!(decide(&[0], 1, 1, 0).unwrap().window, "hour");
        // Equal waits: hour 1 with a stamp at 23 h, day 2 with stamps at 0 and 23 h; at 23 h + 1 ms
        // both reopen 3,599,999 ms later. Strictly greater wins, so the hour is kept.
        let h23 = 23 * HOUR_MS;
        let b = decide(&[0, h23], h23 + 1, 1, 2).unwrap();
        assert_eq!((b.window, b.limit), ("hour", 1));
        assert_eq!(b.retry_after_s, 3_599.999);
        // STR-02's timestamp: floor(now_s + ceil(retry_after)).
        assert_eq!(retry_unix(1_000_500, 1.2), 1002);
    }
}
