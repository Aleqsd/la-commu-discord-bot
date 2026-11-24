//! Byte searches for the scanner's hot loops (text runs, attribute values, raw text).
//!
//! Native targets use `memchr` (SIMD). The Worker build targets wasm32 without SIMD, where
//! `memchr` falls back to 4-byte words; [`swar`] searches 8-byte words instead (wasm has native
//! 64-bit integers), which roughly halves the time of long scans such as quoted attribute values.

#[cfg(not(target_arch = "wasm32"))]
pub(crate) use memchr::{memchr as find1, memchr2 as find2};

#[cfg(target_arch = "wasm32")]
pub(crate) use swar::{find1, find2};

/// Position of the first `</` at or after the start of `hay`.
#[inline]
pub(crate) fn find_lt_slash(hay: &[u8]) -> Option<usize> {
    let mut from = 0;
    loop {
        let p = from + find1(b'<', hay.get(from..)?)?;
        if hay.get(p + 1) == Some(&b'/') {
            return Some(p);
        }
        from = p + 1;
    }
}

/// Position of the first `--` at or after the start of `hay`.
#[inline]
pub(crate) fn find_dash_dash(hay: &[u8]) -> Option<usize> {
    let mut from = 0;
    loop {
        let p = from + find1(b'-', hay.get(from..)?)?;
        if hay.get(p + 1) == Some(&b'-') {
            return Some(p);
        }
        from = p + 1;
    }
}

/// SWAR searches over little-endian 64-bit words (used on wasm32; tested on every target).
#[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
pub(crate) mod swar {
    const LO: u64 = 0x0101_0101_0101_0101;
    const HI: u64 = 0x8080_8080_8080_8080;

    /// Bit 7 of the lowest zero byte of `x` is set (higher bytes may give false positives, which
    /// `trailing_zeros` never reaches).
    #[inline(always)]
    fn zero_mask(x: u64) -> u64 {
        x.wrapping_sub(LO) & !x & HI
    }

    #[inline(always)]
    fn word(chunk: &[u8]) -> u64 {
        u64::from_le_bytes(<[u8; 8]>::try_from(chunk).unwrap_or([0; 8]))
    }

    #[inline(always)]
    fn lane(mask: u64) -> usize {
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
            let hay: Vec<u8> = (0..len).map(|_| alphabet[(next() % 8) as usize]).collect();
            for (i, &n) in alphabet.iter().enumerate() {
                assert_eq!(swar::find1(n, &hay), memchr::memchr(n, &hay));
                let m = alphabet[(i + 3) % 8];
                assert_eq!(swar::find2(n, m, &hay), memchr::memchr2(n, m, &hay));
            }
            assert_eq!(find_lt_slash(&hay), memchr::memmem::find(&hay, b"</"));
        }
        assert_eq!(find_dash_dash(b"a-b--c"), Some(3));
        assert_eq!(find_dash_dash(b"a-b-c-"), None);
    }
}
