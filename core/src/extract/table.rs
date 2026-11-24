//! Small hash structures for the scanner's hot paths. `FxHashMap` hashes 4 bytes at a time and
//! probes 4-byte groups on wasm32; these hash 8-byte words and probe a flat array.

/// A hash of `bytes` over little-endian 64-bit words (not stable across versions; in-memory use).
#[inline]
pub(crate) fn hash_bytes(bytes: &[u8]) -> u64 {
    const K: u64 = 0x517c_c1b7_2722_0a95;
    let mut h = (bytes.len() as u64).wrapping_mul(K);
    let mut chunks = bytes.chunks_exact(8);
    for chunk in chunks.by_ref() {
        let w = u64::from_le_bytes(<[u8; 8]>::try_from(chunk).unwrap_or([0; 8]));
        h = (h.rotate_left(5) ^ w).wrapping_mul(K);
    }
    let rem = chunks.remainder();
    if !rem.is_empty() {
        let mut buf = [0u8; 8];
        for (d, s) in buf.iter_mut().zip(rem) {
            *d = *s;
        }
        h = (h.rotate_left(5) ^ u64::from_le_bytes(buf)).wrapping_mul(K);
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

/// Strings (stored once, in insertion order) with exact lookup by content.
pub(crate) struct StrSet {
    slots: U64Map,
    items: Vec<(Box<str>, u32)>,
}

impl StrSet {
    pub(crate) fn new() -> Self {
        StrSet {
            slots: U64Map::new(10),
            items: Vec::new(),
        }
    }

    /// Index of `s`, given its [`hash_bytes`].
    #[inline]
    pub(crate) fn find(&self, hash: u64, s: &str) -> Option<usize> {
        let mut i = self.slots.get(hash)?;
        while let Some((item, next)) = self.items.get(i as usize) {
            if &**item == s {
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
        let mut s = StrSet::new();
        let words: Vec<String> = (0..3000).map(|i| format!("https://x.com/{i}")).collect();
        for w in &words {
            let h = hash_bytes(w.as_bytes());
            assert_eq!(s.find(h, w), None);
            s.push(h, w.clone().into_boxed_str());
        }
        // Forced collisions still compare contents.
        let idx = s.push(42, "a".into());
        let idx2 = s.push(42, "b".into());
        assert_eq!(s.find(42, "a"), Some(idx));
        assert_eq!(s.find(42, "b"), Some(idx2));
        assert_eq!(s.find(42, "c"), None);
        for (i, w) in words.iter().enumerate() {
            assert_eq!(s.find(hash_bytes(w.as_bytes()), w), Some(i));
        }
        assert_eq!(s.len(), 3002);
        assert_ne!(hash_bytes(b"abcdefgh1"), hash_bytes(b"abcdefgh2"));
    }
}
