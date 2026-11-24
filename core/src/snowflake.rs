//! Discord snowflakes and the request deadlines (design 2.6): T0 comes from the interaction id.

/// Discord's epoch (2015-01-01T00:00:00Z) in milliseconds.
pub const DISCORD_EPOCH_MS: u64 = 1_420_070_400_000;
/// The summary stage: T0 + 13 min.
pub const SUMMARY_AFTER_MS: u64 = 13 * 60_000;
/// Interaction tokens are valid for 15 minutes; no webhook call after T0 + 15 min − 10 s.
pub const TOKEN_VALID_MS: u64 = 15 * 60_000 - 10_000;
/// The collection hard stop for `post` and `probe`: T0 + 120 min.
pub const HARD_AFTER_MS: u64 = 120 * 60_000;
/// A deferred response must exist before it is edited: T0 + 3 s.
pub const DEFER_SETTLE_MS: u64 = 3_000;
/// Interactions older than this are refused (m2).
pub const STALE_AFTER_MS: u64 = 15 * 60_000;

/// Parses a snowflake (a decimal `u64` string).
pub fn parse(id: &str) -> Option<u64> {
    if id.is_empty() || id.len() > 20 || !id.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    id.parse().ok()
}

/// T0 = `(id >> 22) + 1420070400000`.
pub fn timestamp_ms(id: u64) -> u64 {
    (id >> 22) + DISCORD_EPOCH_MS
}

/// T0 of a snowflake string; `None` when it does not parse.
pub fn t0_ms(id: &str) -> Option<u64> {
    parse(id).map(timestamp_ms)
}

/// The deadlines of a request created at `t0`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Deadlines {
    pub t0: u64,
}

impl Deadlines {
    pub fn new(t0: u64) -> Self {
        Deadlines { t0 }
    }

    pub fn summary_at(&self) -> u64 {
        self.t0 + SUMMARY_AFTER_MS
    }

    pub fn token_until(&self) -> u64 {
        self.t0 + TOKEN_VALID_MS
    }

    pub fn hard_at(&self) -> u64 {
        self.t0 + HARD_AFTER_MS
    }

    pub fn settle_at(&self) -> u64 {
        self.t0 + DEFER_SETTLE_MS
    }
}

fn base36(mut n: u64) -> String {
    const DIGITS: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    if n == 0 {
        return "0".to_string();
    }
    let mut out = Vec::with_capacity(13);
    while n > 0 {
        let d = usize::try_from(n % 36).unwrap_or(0);
        out.push(DIGITS.get(d).copied().unwrap_or(b'0'));
        n /= 36;
    }
    out.reverse();
    String::from_utf8(out).unwrap_or_default()
}

/// The channel-post nonce of job `seq` of request `rid`: `"lc" + base36(rid) + "-" + base36(seq)`
/// (≤ 19 characters; Discord allows 25). A non-numeric `rid` (probes) is hashed.
pub fn nonce(rid: &str, seq: u32) -> String {
    let id = parse(rid).unwrap_or_else(|| {
        // FNV-1a, so the nonce stays short and stable for any request id.
        rid.bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| {
            (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
        })
    });
    format!("lc{}-{}", base36(id), base36(u64::from(seq)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn t0_and_deadlines() {
        // 175928847299117063 is Discord's documented example: 2016-04-30 11:18:25.796 UTC.
        assert_eq!(t0_ms("175928847299117063"), Some(1_462_015_105_796));
        assert_eq!(t0_ms("abc"), None);
        let d = Deadlines::new(1000);
        assert_eq!(d.summary_at(), 1000 + 780_000);
        assert_eq!(d.token_until(), 1000 + 890_000);
        assert_eq!(d.hard_at(), 1000 + 7_200_000);
    }

    #[test]
    fn nonces_fit_discord() {
        let n = nonce(&u64::MAX.to_string(), u32::MAX);
        assert_eq!(n, "lc3w5e11264sgsf-1z141z3");
        assert!(n.len() <= 25);
        assert_eq!(nonce("1011", 0), "lcs3-0");
        assert!(nonce("probe-0123456789abcdef", 7).len() <= 25);
    }
}
