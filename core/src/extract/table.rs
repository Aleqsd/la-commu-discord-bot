//! Small hash structures for the scanner's hot paths. `FxHashMap` hashes 4 bytes at a time and
//! probes 4-byte groups on wasm32; these hash 8-byte words and probe a flat array.

use crate::bytesearch::swar;

/// A hash of `bytes` over little-endian 64-bit words (not stable across versions; in-memory use).
#[inline]
pub(crate) fn hash_bytes(bytes: &[u8]) -> u64 {
    const K: u64 = 0x517c_c1b7_2722_0a95;
    let mut h = (bytes.len() as u64).wrapping_mul(K);
    let mut chunks = bytes.chunks_exact(8);
    for chunk in chunks.by_ref() {
        h = (h.rotate_left(5) ^ swar::word(chunk)).wrapping_mul(K);
    }
    if !chunks.remainder().is_empty() {
        h = (h.rotate_left(5) ^ swar::tail_word(bytes)).wrapping_mul(K);
    }
    h ^ (h >> 29)
}

/// [`hash_bytes`] of `bytes` when every byte is ASCII and none is `&` (an attribute value that
/// is its own text), else `None`. One pass over 8-byte words.
#[inline]
pub(crate) fn hash_plain_ascii(bytes: &[u8]) -> Option<u64> {
    use swar::{tail_word, word, zero_mask, HI, LO};
    const K: u64 = 0x517c_c1b7_2722_0a95;
    const AMP: u64 = LO.wrapping_mul(b'&' as u64);
    let mut h = (bytes.len() as u64).wrapping_mul(K);
    let mut bad = 0u64;
    let mut chunks = bytes.chunks_exact(8);
    for chunk in chunks.by_ref() {
        let w = word(chunk);
        bad |= (w & HI) | zero_mask(w ^ AMP);
        h = (h.rotate_left(5) ^ w).wrapping_mul(K);
    }
    if !chunks.remainder().is_empty() {
        // Padding bytes are 0, which is neither `&` nor above 0x7F.
        let w = tail_word(bytes);
        bad |= (w & HI) | zero_mask(w ^ AMP);
        h = (h.rotate_left(5) ^ w).wrapping_mul(K);
    }
    (bad == 0).then_some(h ^ (h >> 29))
}

/// [`hash_bytes`] of the concatenation `a ++ b`, without building it.
#[inline]
pub(crate) fn hash_parts(a: &[u8], b: &[u8]) -> u64 {
    const K: u64 = 0x517c_c1b7_2722_0a95;
    if a.is_empty() {
        return hash_bytes(b);
    }
    let mix = |h: u64, w: [u8; 8]| (h.rotate_left(5) ^ u64::from_le_bytes(w)).wrapping_mul(K);
    let mut h = ((a.len() + b.len()) as u64).wrapping_mul(K);
    let mut chunks = a.chunks_exact(8);
    for chunk in chunks.by_ref() {
        h = mix(h, <[u8; 8]>::try_from(chunk).unwrap_or([0; 8]));
    }
    // The word that straddles the two parts.
    let ra = chunks.remainder();
    let mut buf = [0u8; 8];
    let mut filled: usize = 0;
    for (d, s) in buf.iter_mut().zip(ra.iter().chain(b.iter())) {
        *d = *s;
        filled += 1;
    }
    let rest = match b.get(filled.saturating_sub(ra.len())..) {
        Some(rest) if filled == 8 => rest,
        _ => {
            if filled > 0 {
                h = mix(h, buf);
            }
            return h ^ (h >> 29);
        }
    };
    h = mix(h, buf);
    let mut chunks = rest.chunks_exact(8);
    for chunk in chunks.by_ref() {
        h = mix(h, <[u8; 8]>::try_from(chunk).unwrap_or([0; 8]));
    }
    let rem = chunks.remainder();
    if !rem.is_empty() {
        let mut buf = [0u8; 8];
        for (d, s) in buf.iter_mut().zip(rem) {
            *d = *s;
        }
        h = mix(h, buf);
    }
    h ^ (h >> 29)
}

const EMPTY: u32 = u32::MAX;

/// Open-addressing map from `u64` keys to `u32` values (`u32::MAX` is reserved), linear probing,
/// at most half full.
pub(crate) struct U64Map {
    keys: Vec<u64>,
    vals: Vec<u32>,
    bits: u32,
    len: usize,
}

impl U64Map {
    /// A map that holds `n` keys without growing (at most 4,096 slots up front).
    pub(crate) fn with_capacity(n: usize) -> Self {
        let slots = n.saturating_mul(2).clamp(16, 4096).next_power_of_two();
        U64Map::new(slots.trailing_zeros())
    }

    pub(crate) fn new(bits: u32) -> Self {
        let cap = 1usize << bits;
        U64Map {
            keys: vec![0; cap],
            vals: vec![EMPTY; cap],
            bits,
            len: 0,
        }
    }

    #[inline]
    fn slot(&self, key: u64) -> usize {
        (key.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> (64 - self.bits)) as usize
    }

    #[inline]
    pub(crate) fn get(&self, key: u64) -> Option<u32> {
        let mask = self.vals.len() - 1;
        let mut i = self.slot(key);
        loop {
            let v = *self.vals.get(i)?;
            if v == EMPTY {
                return None;
            }
            if self.keys.get(i) == Some(&key) {
                return Some(v);
            }
            i = (i + 1) & mask;
        }
    }

    /// Sets `key` to `val` and returns the previous value.
    pub(crate) fn insert(&mut self, key: u64, val: u32) -> Option<u32> {
        if (self.len + 1) * 2 > self.vals.len() {
            self.grow();
        }
        let mask = self.vals.len() - 1;
        let mut i = self.slot(key);
        loop {
            let v = *self.vals.get(i)?;
            if v == EMPTY {
                if let (Some(k), Some(slot)) = (self.keys.get_mut(i), self.vals.get_mut(i)) {
                    *k = key;
                    *slot = val;
                }
                self.len += 1;
                return None;
            }
            if self.keys.get(i) == Some(&key) {
                let slot = self.vals.get_mut(i)?;
                let old = *slot;
                *slot = val;
                return Some(old);
            }
            i = (i + 1) & mask;
        }
    }

    fn grow(&mut self) {
        let keys = std::mem::take(&mut self.keys);
        let vals = std::mem::take(&mut self.vals);
        *self = U64Map::new(self.bits + 1);
        for (k, v) in keys.into_iter().zip(vals) {
            if v != EMPTY {
                self.insert(k, v);
            }
        }
    }
}

/// Byte strings mapped to `u32` values, looked up by content (for the rare long tag names).
pub(crate) struct ByteMap {
    /// [`hash_bytes`] of a key -> index of the newest item with that hash.
    slots: U64Map,
    /// `(key, value, previous item with the same hash)`.
    items: Vec<(Box<[u8]>, u32, u32)>,
}

impl ByteMap {
    pub(crate) fn new() -> Self {
        ByteMap {
            slots: U64Map::new(4),
            items: Vec::new(),
        }
    }

    pub(crate) fn get(&self, key: &[u8]) -> Option<u32> {
        let mut i = self.slots.get(hash_bytes(key))?;
        while let Some((k, value, next)) = self.items.get(i as usize) {
            if **k == *key {
                return Some(*value);
            }
            i = *next;
        }
        None
    }

    /// Adds `key` (not present yet).
    pub(crate) fn insert(&mut self, key: &[u8], value: u32) {
        let idx = u32::try_from(self.items.len()).unwrap_or(EMPTY);
        let next = self.slots.insert(hash_bytes(key), idx).unwrap_or(EMPTY);
        self.items.push((key.into(), value, next));
    }
}

/// Strings (stored once, in insertion order) with exact lookup by content.
pub(crate) struct StrSet {
    slots: U64Map,
    items: Vec<(Box<str>, u32)>,
}

impl StrSet {
    /// A set sized for about `n` strings without growing.
    pub(crate) fn with_capacity(n: usize) -> Self {
        StrSet {
            slots: U64Map::with_capacity(n),
            items: Vec::new(),
        }
    }

    /// Index of the concatenation `a ++ b`, given its [`hash_parts`].
    #[inline]
    pub(crate) fn find_parts(&self, hash: u64, a: &str, b: &str) -> Option<usize> {
        let mut i = self.slots.get(hash)?;
        while let Some((item, next)) = self.items.get(i as usize) {
            let item = item.as_bytes();
            if item.len() == a.len() + b.len()
                && item.starts_with(a.as_bytes())
                && item.get(a.len()..) == Some(b.as_bytes())
            {
                return Some(i as usize);
            }
            i = *next;
        }
        None
    }

    /// Adds `s` (not present yet) and returns its index.
    pub(crate) fn push(&mut self, hash: u64, s: Box<str>) -> usize {
        let idx = self.items.len();
        let next = self
            .slots
            .insert(hash, u32::try_from(idx).unwrap_or(EMPTY))
            .unwrap_or(EMPTY);
        self.items.push((s, next));
        idx
    }

    pub(crate) fn len(&self) -> usize {
        self.items.len()
    }

    pub(crate) fn into_strings(self) -> Vec<String> {
        self.items
            .into_iter()
            .map(|(s, _)| s.into_string())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn map_and_set_behave() {
        let mut m = U64Map::new(2);
        for k in 0..5000u64 {
            assert_eq!(
                m.insert(k.wrapping_mul(7919), u32::try_from(k).unwrap()),
                None
            );
        }
        for k in 0..5000u64 {
            assert_eq!(m.get(k.wrapping_mul(7919)), Some(u32::try_from(k).unwrap()));
        }
        assert_eq!(m.get(3), None);
        assert_eq!(m.insert(0, 9), Some(0));
        let mut s = StrSet::with_capacity(16);
        let words: Vec<String> = (0..3000).map(|i| format!("https://x.com/{i}")).collect();
        for w in &words {
            let h = hash_bytes(w.as_bytes());
            assert_eq!(s.find_parts(h, "", w), None);
            s.push(h, w.clone().into_boxed_str());
        }
        // Forced collisions still compare contents.
        let idx = s.push(42, "a".into());
        let idx2 = s.push(42, "b".into());
        assert_eq!(s.find_parts(42, "", "a"), Some(idx));
        assert_eq!(s.find_parts(42, "", "b"), Some(idx2));
        assert_eq!(s.find_parts(42, "", "c"), None);
        for (i, w) in words.iter().enumerate() {
            assert_eq!(s.find_parts(hash_bytes(w.as_bytes()), "", w), Some(i));
        }
        assert_eq!(s.len(), 3002);
        let mut names = ByteMap::new();
        for (i, w) in words.iter().enumerate() {
            assert_eq!(names.get(w.as_bytes()), None);
            names.insert(w.as_bytes(), u32::try_from(i).unwrap());
        }
        for (i, w) in words.iter().enumerate() {
            assert_eq!(names.get(w.as_bytes()), Some(u32::try_from(i).unwrap()));
        }
        assert_eq!(names.get(b"nope"), None);
        assert_ne!(hash_bytes(b"abcdefgh1"), hash_bytes(b"abcdefgh2"));
        // hash_parts and find_parts agree with the whole string, at every split point.
        let whole = "https://en.wikipedia.org/wiki/Special:Random?x=1";
        for len in 0..=whole.len() {
            let w = &whole[..len];
            for cut in 0..=len {
                let (a, b) = w.split_at(cut);
                assert_eq!(
                    hash_parts(a.as_bytes(), b.as_bytes()),
                    hash_bytes(w.as_bytes())
                );
            }
        }
        // hash_plain_ascii agrees with hash_bytes on plain values and refuses the others.
        for len in 0..=whole.len() {
            let w = &whole.as_bytes()[..len];
            assert_eq!(hash_plain_ascii(w), Some(hash_bytes(w)));
        }
        for bad in [
            "a&b",
            "https://x.com/?a=1&b=2",
            "caf\u{e9}",
            "0123456\u{e9}",
            "01234567&",
        ] {
            assert_eq!(hash_plain_ascii(bad.as_bytes()), None, "{bad}");
        }
        let i = s.push(hash_bytes(whole.as_bytes()), whole.into());
        let (a, b) = whole.split_at(19);
        assert_eq!(
            s.find_parts(hash_parts(a.as_bytes(), b.as_bytes()), a, b),
            Some(i)
        );
        assert_eq!(s.find_parts(hash_parts(a.as_bytes(), b"x"), a, "x"), None);
    }
}
