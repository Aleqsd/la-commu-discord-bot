//! Byte searches and byte tables for the hot loops (text runs, attribute values, raw text, hrefs).
//!
//! Native targets use `memchr` (SIMD). The Worker build targets wasm32 without SIMD, where
//! `memchr` falls back to 4-byte words and pays a setup cost on every call; [`swar`] searches
//! 8-byte words instead (wasm has native 64-bit integers), which roughly halves the time of long
//! scans such as quoted attribute values and is cheaper on the short strings of hrefs.

#[cfg(not(target_arch = "wasm32"))]
pub(crate) use memchr::{memchr as find1, memchr2 as find2, memchr3 as find3};

#[cfg(target_arch = "wasm32")]
pub(crate) use swar::{find1, find2, find3};

/// A `[bool; 256]` table of a byte predicate, built at compile time:
/// `byte_table!(|c| c.is_ascii_digit())`.
macro_rules! byte_table {
    (|$c:ident| $pred:expr) => {{
        let mut table = [false; 256];
        let mut rest: &mut [bool] = &mut table;
        let mut $c: u8 = 0;
        while let [first, tail @ ..] = rest {
            *first = $pred;
            rest = tail;
            $c = $c.wrapping_add(1);
        }
        table
    }};
}
pub(crate) use byte_table;

/// `table[c]` (a `u8` index is always in bounds of a 256-entry table).
#[inline(always)]
pub(crate) fn in_table(table: &[bool; 256], c: u8) -> bool {
    table.get(usize::from(c)).copied().unwrap_or(false)
}

/// Position of the first `a` immediately followed by `b`.
#[cfg(not(target_arch = "wasm32"))]
#[inline]
pub(crate) fn find_pair(a: u8, b: u8, hay: &[u8]) -> Option<usize> {
    memchr::memmem::find(hay, &[a, b])
}

#[cfg(target_arch = "wasm32")]
pub(crate) use swar::find_pair;

/// Whether `needle` occurs in `hay`.
#[inline]
pub(crate) fn contains(hay: &[u8], needle: &[u8]) -> bool {
    let Some((&first, rest)) = needle.split_first() else {
        return true;
    };
    let mut from = 0;
    while let Some(p) = hay.get(from..).and_then(|h| find1(first, h)) {
        let at = from + p;
        if hay.get(at + 1..at + 1 + rest.len()) == Some(rest) {
            return true;
        }
        from = at + 1;
    }
    false
}

/// Position of the first byte below 0x20 or above 0x7F (control characters, which include
/// the ASCII line breaks, and the bytes of non-ASCII characters).
#[inline]
pub(crate) fn find_control_or_non_ascii(hay: &[u8]) -> Option<usize> {
    use swar::{lane, word, HI, LO};
    let mut chunks = hay.chunks_exact(8);
    let mut base = 0;
    for chunk in chunks.by_ref() {
        let w = word(chunk);
        // Lanes below 0x20 (exact for the lowest one), or with the high bit set.
        let m = (w.wrapping_sub(LO.wrapping_mul(0x20)) & !w & HI) | (w & HI);
        if m != 0 {
            return Some(base + lane(m));
        }
        base += 8;
    }
    chunks
        .remainder()
        .iter()
        .position(|&c| !(0x20..0x80).contains(&c))
        .map(|p| base + p)
}

/// Whether the byte after `</` can begin `\s*NAME` for a name that starts with `first` (an ASCII
/// lowercase letter): that letter in either case, whitespace (any byte that is not an ASCII
/// letter, digit or punctuation could start one), or the end of the input.
#[inline(always)]
fn may_open_end_tag(next: Option<u8>, first: u8) -> bool {
    match next {
        Some(c) => (c | 0x20) == first || !c.is_ascii_graphic(),
        None => true,
    }
}

/// Position of the first `</` that may start `</\s*NAME`, where NAME starts with `first` (an
/// ASCII lowercase letter): `</b>` in a script is skipped without leaving the search.
#[inline]
pub(crate) fn find_end_tag_open(hay: &[u8], first: u8) -> Option<usize> {
    #[cfg(not(target_arch = "wasm32"))]
    {
        let mut from = 0;
        loop {
            let p = from + memchr::memmem::find(hay.get(from..)?, b"</")?;
            if may_open_end_tag(hay.get(p + 2).copied(), first) {
                return Some(p);
            }
            from = p + 2;
        }
    }
    #[cfg(target_arch = "wasm32")]
    {
        swar::find_end_tag_open(hay, first)
    }
}

/// Position of the first `--` at or after the start of `hay`.
#[inline]
pub(crate) fn find_dash_dash(hay: &[u8]) -> Option<usize> {
    find_pair(b'-', b'-', hay)
}

/// SWAR searches over little-endian 64-bit words (used on wasm32; tested on every target).
#[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
pub(crate) mod swar {
    pub(crate) const LO: u64 = 0x0101_0101_0101_0101;
    pub(crate) const HI: u64 = 0x8080_8080_8080_8080;

    /// Bit 7 of the lowest zero byte of `x` is set (higher bytes may give false positives, which
    /// `trailing_zeros` never reaches; with no zero byte the result is 0).
    #[inline(always)]
    pub(crate) fn zero_mask(x: u64) -> u64 {
        x.wrapping_sub(LO) & !x & HI
    }

    /// `chunk` as a little-endian word (`chunk` has 8 bytes).
    #[inline(always)]
    pub(crate) fn word(chunk: &[u8]) -> u64 {
        u64::from_le_bytes(<[u8; 8]>::try_from(chunk).unwrap_or([0; 8]))
    }

    /// The first `len` (< 8) bytes of `bytes` as a word, zero-padded.
    #[inline(always)]
    pub(crate) fn partial_word(bytes: &[u8]) -> u64 {
        let mut buf = [0u8; 8];
        for (d, s) in buf.iter_mut().zip(bytes) {
            *d = *s;
        }
        u64::from_le_bytes(buf)
    }

    /// The last `bytes.len() % 8` bytes of `bytes` as a zero-padded word (0 when there are none),
    /// read with overlapping loads instead of byte by byte.
    #[inline(always)]
    pub(crate) fn tail_word(bytes: &[u8]) -> u64 {
        let len = bytes.len();
        let rem = len % 8;
        if rem == 0 {
            return 0;
        }
        if let Some(last) = len.checked_sub(8).and_then(|s| bytes.get(s..)) {
            // The tail is the top `rem` lanes of the last 8 bytes.
            return word(last).checked_shr(8 * (8 - rem as u32)).unwrap_or(0);
        }
        let u32_at = |s: usize| {
            bytes
                .get(s..s + 4)
                .and_then(|b| <[u8; 4]>::try_from(b).ok())
                .map(u32::from_le_bytes)
        };
        match (u32_at(0), len.checked_sub(4).and_then(u32_at)) {
            // 4 to 7 bytes: the first 4, then bytes 4.. from the last 4.
            (Some(lo), Some(hi)) => {
                let high = u64::from(hi.checked_shr(8 * (8 - len as u32)).unwrap_or(0));
                u64::from(lo) | (high << 32)
            }
            _ => partial_word(bytes),
        }
    }

    #[inline(always)]
    pub(crate) fn lane(mask: u64) -> usize {
        (mask.trailing_zeros() / 8) as usize
    }

    /// First position of `a` in `hay`.
    #[inline]
    pub(crate) fn find1(a: u8, hay: &[u8]) -> Option<usize> {
        let ra = LO.wrapping_mul(u64::from(a));
        let mut chunks = hay.chunks_exact(8);
        let mut base = 0;
        for chunk in chunks.by_ref() {
            let m = zero_mask(word(chunk) ^ ra);
            if m != 0 {
                return Some(base + lane(m));
            }
            base += 8;
        }
        chunks
            .remainder()
            .iter()
            .position(|&c| c == a)
            .map(|p| base + p)
    }

    /// First position of `a` or `b` in `hay`.
    #[inline]
    pub(crate) fn find2(a: u8, b: u8, hay: &[u8]) -> Option<usize> {
        let ra = LO.wrapping_mul(u64::from(a));
        let rb = LO.wrapping_mul(u64::from(b));
        let mut chunks = hay.chunks_exact(8);
        let mut base = 0;
        for chunk in chunks.by_ref() {
            let w = word(chunk);
            let m = zero_mask(w ^ ra) | zero_mask(w ^ rb);
            if m != 0 {
                return Some(base + lane(m));
            }
            base += 8;
        }
        chunks
            .remainder()
            .iter()
            .position(|&c| c == a || c == b)
            .map(|p| base + p)
    }

    /// Bit 7 of every zero byte of `x` is set, and nothing else (no false positives).
    #[inline(always)]
    pub(crate) fn exact_zero_mask(x: u64) -> u64 {
        const LOW7: u64 = 0x7F7F_7F7F_7F7F_7F7F;
        !((((x & LOW7).wrapping_add(LOW7)) | x) | LOW7)
    }

    /// First position of `a` immediately followed by `b`: every `a` of a word is tried without
    /// restarting the search.
    #[inline]
    pub(crate) fn find_pair(a: u8, b: u8, hay: &[u8]) -> Option<usize> {
        let ra = LO.wrapping_mul(u64::from(a));
        let mut chunks = hay.chunks_exact(8);
        let mut base = 0;
        for chunk in chunks.by_ref() {
            let mut m = exact_zero_mask(word(chunk) ^ ra);
            while m != 0 {
                let p = base + lane(m);
                if hay.get(p + 1) == Some(&b) {
                    return Some(p);
                }
                m &= m - 1;
            }
            base += 8;
        }
        let rem = chunks.remainder();
        (0..rem.len())
            .map(|j| base + j)
            .find(|&p| hay.get(p) == Some(&a) && hay.get(p + 1) == Some(&b))
    }

    /// [`super::find_end_tag_open`] over 16-byte blocks: a block without `<` costs one cheap
    /// test, and every `<` of a block is tried in place.
    #[inline]
    pub(crate) fn find_end_tag_open(hay: &[u8], first: u8) -> Option<usize> {
        let lt = LO.wrapping_mul(u64::from(b'<'));
        let hit = |p: usize| {
            hay.get(p + 1) == Some(&b'/') && super::may_open_end_tag(hay.get(p + 2).copied(), first)
        };
        let mut chunks = hay.chunks_exact(16);
        let mut base = 0;
        for chunk in chunks.by_ref() {
            let (lo, hi) = chunk.split_at_checked(8).unwrap_or((chunk, chunk));
            let (a, b) = (word(lo) ^ lt, word(hi) ^ lt);
            if zero_mask(a) | zero_mask(b) != 0 {
                for (x, at) in [(a, base), (b, base + 8)] {
                    let mut m = exact_zero_mask(x);
                    while m != 0 {
                        let p = at + lane(m);
                        if hit(p) {
                            return Some(p);
                        }
                        m &= m - 1;
                    }
                }
            }
            base += 16;
        }
        let rem = chunks.remainder();
        (0..rem.len())
            .map(|j| base + j)
            .find(|&p| hay.get(p) == Some(&b'<') && hit(p))
    }

    /// First position of `a`, `b` or `c` in `hay`.
    #[inline]
    pub(crate) fn find3(a: u8, b: u8, c: u8, hay: &[u8]) -> Option<usize> {
        let ra = LO.wrapping_mul(u64::from(a));
        let rb = LO.wrapping_mul(u64::from(b));
        let rc = LO.wrapping_mul(u64::from(c));
        let mut chunks = hay.chunks_exact(8);
        let mut base = 0;
        for chunk in chunks.by_ref() {
            let w = word(chunk);
            let m = zero_mask(w ^ ra) | zero_mask(w ^ rb) | zero_mask(w ^ rc);
            if m != 0 {
                return Some(base + lane(m));
            }
            base += 8;
        }
        chunks
            .remainder()
            .iter()
            .position(|&x| x == a || x == b || x == c)
            .map(|p| base + p)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn swar_matches_memchr() {
        let mut seed: u64 = 0x9E37_79B9_7F4A_7C15;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for _ in 0..20_000 {
            let len = (next() % 70) as usize;
            let alphabet = [b'a', b'<', b'&', b'"', 0x80, 0xff, 0x00, 0x01];
            let mut hay: Vec<u8> = (0..len).map(|_| alphabet[(next() % 8) as usize]).collect();
            // Some end-tag openings: `</` then a letter, a space or the end.
            for _ in 0..(next() % 3) {
                if len > 0 {
                    let at = (next() as usize) % len;
                    let tail = [
                        b'<',
                        b'/',
                        [b'A', b's', b'S', b' ', b'b'][(next() % 5) as usize],
                    ];
                    for (k, &c) in tail.iter().enumerate() {
                        if let Some(slot) = hay.get_mut(at + k) {
                            *slot = c;
                        }
                    }
                }
            }
            for (i, &n) in alphabet.iter().enumerate() {
                assert_eq!(swar::find1(n, &hay), memchr::memchr(n, &hay));
                let m = alphabet[(i + 3) % 8];
                let o = alphabet[(i + 5) % 8];
                assert_eq!(swar::find2(n, m, &hay), memchr::memchr2(n, m, &hay));
                assert_eq!(swar::find3(n, m, o, &hay), memchr::memchr3(n, m, o, &hay));
                assert_eq!(find_pair(n, m, &hay), memchr::memmem::find(&hay, &[n, m]));
                assert_eq!(
                    swar::find_pair(n, m, &hay),
                    memchr::memmem::find(&hay, &[n, m])
                );
                assert_eq!(
                    swar::find_pair(n, n, &hay),
                    memchr::memmem::find(&hay, &[n, n])
                );
            }
            assert_eq!(
                find_control_or_non_ascii(&hay),
                hay.iter().position(|&c| !(0x20..0x80).contains(&c))
            );
            for w in hay.chunks_exact(8) {
                let x = swar::word(w);
                let exact = swar::exact_zero_mask(x);
                for (lane, &byte) in w.iter().enumerate() {
                    assert_eq!(exact >> (8 * lane + 7) & 1 == 1, byte == 0);
                }
            }
            assert_eq!(
                find_pair(b'<', b'/', &hay),
                memchr::memmem::find(&hay, b"</")
            );
            for first in [b'a', b's'] {
                let want = (0..hay.len()).find(|&p| {
                    hay.get(p..p + 2) == Some(b"</")
                        && may_open_end_tag(hay.get(p + 2).copied(), first)
                });
                assert_eq!(find_end_tag_open(&hay, first), want);
                assert_eq!(swar::find_end_tag_open(&hay, first), want);
            }
        }
        assert_eq!(find_dash_dash(b"a-b--c"), Some(3));
        assert_eq!(find_dash_dash(b"a-b-c-"), None);
        assert_eq!(
            swar::partial_word(b"ab"),
            u64::from_le_bytes(*b"ab\0\0\0\0\0\0")
        );
        let text: Vec<u8> = (1..=40u8).collect();
        for len in 0..=text.len() {
            let bytes = &text[..len];
            let tail = &bytes[len - len % 8..];
            assert_eq!(swar::tail_word(bytes), swar::partial_word(tail), "{len}");
        }
    }

    #[test]
    fn control_or_non_ascii_at_every_byte_and_lane() {
        for special in 0..=255u8 {
            for len in 1..=19 {
                for at in 0..len {
                    let mut hay = vec![b'x'; len];
                    hay[at] = special;
                    // A later control byte must not hide behind a borrow from an earlier lane.
                    if at + 1 < len {
                        hay[at + 1] = 0x00;
                    }
                    let want = hay.iter().position(|&c| !(0x20..0x80).contains(&c));
                    assert_eq!(
                        find_control_or_non_ascii(&hay),
                        want,
                        "{special:#x} {len} {at}"
                    );
                }
            }
        }
    }

    #[test]
    fn contains_finds_subslices() {
        assert!(contains(b"card related-posts x", b"related-posts"));
        assert!(contains(b"related-posts", b"related-posts"));
        assert!(!contains(b"related-post", b"related-posts"));
        assert!(contains(b"rrelated-posts", b"related-posts"));
        assert!(contains(b"abc", b""));
        assert!(!contains(b"", b"a"));
    }

    #[test]
    fn byte_tables() {
        static DIGITS: [bool; 256] = byte_table!(|c| c.is_ascii_digit());
        for c in 0..=255u8 {
            assert_eq!(in_table(&DIGITS, c), c.is_ascii_digit());
        }
    }
}
