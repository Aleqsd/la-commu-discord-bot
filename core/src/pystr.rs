//! Python `str` semantics that the bot's behaviour depends on (spec §0):
//! `isspace`, `strip`, `split()`, `splitlines()`, code-point lengths and slices, `casefold`,
//! `lower`, and `repr(float)`.
//!
//! Tables come from CPython 3.13.2 (Unicode 15.1) through `unicode_tables.rs`.

use crate::unicode_tables::{CASEFOLD, WHITESPACE};

/// Python `str.isspace()` for one character (`\s` in Python regular expressions).
#[inline]
pub fn is_space(c: char) -> bool {
    match c {
        '\t' | '\n' | '\u{b}' | '\u{c}' | '\r' | '\u{1c}'..='\u{1f}' | ' ' => true,
        _ if (c as u32) < 0x85 => false,
        _ => WHITESPACE.binary_search(&(c as u32)).is_ok(),
    }
}

/// Python `str.splitlines()` boundary characters (`\r\n` is one boundary).
#[inline]
pub fn is_line_break(c: char) -> bool {
    matches!(
        c,
        '\n' | '\r'
            | '\u{b}'
            | '\u{c}'
            | '\u{1c}'
            | '\u{1d}'
            | '\u{1e}'
            | '\u{85}'
            | '\u{2028}'
            | '\u{2029}'
    )
}

/// Whether `b` is an ASCII byte that Python treats as whitespace.
#[inline]
pub fn is_ascii_space(b: u8) -> bool {
    matches!(b, b'\t' | b'\n' | 0x0b | 0x0c | b'\r' | 0x1c..=0x1f | b' ')
}

/// Length in bytes of the Python whitespace character that starts at `i` in UTF-8 `bytes`,
/// or 0 when the character there is not whitespace (or is not valid UTF-8).
#[inline]
pub fn utf8_space_len(bytes: &[u8], i: usize) -> usize {
    let Some(&b) = bytes.get(i) else { return 0 };
    if b < 0x80 {
        return usize::from(is_ascii_space(b));
    }
    let b1 = bytes.get(i + 1).copied().unwrap_or(0);
    match b {
        0xC2 => {
            if b1 == 0x85 || b1 == 0xA0 {
                2
            } else {
                0
            }
        }
        0xE1..=0xE3 => {
            let b2 = bytes.get(i + 2).copied().unwrap_or(0);
            let hit = match (b, b1) {
                (0xE1, 0x9A) => b2 == 0x80,
                (0xE2, 0x80) => matches!(b2, 0x80..=0x8A | 0xA8 | 0xA9 | 0xAF),
                (0xE2, 0x81) => b2 == 0x9F,
                (0xE3, 0x80) => b2 == 0x80,
                _ => false,
            };
            if hit {
                3
            } else {
                0
            }
        }
        _ => 0,
    }
}

/// Length in bytes of the `splitlines()` boundary that starts at `i` in UTF-8 `bytes`
/// (2 for `\r\n`), or 0.
#[inline]
pub fn utf8_line_break_len(bytes: &[u8], i: usize) -> usize {
    let Some(&b) = bytes.get(i) else { return 0 };
    match b {
        b'\r' => {
            if bytes.get(i + 1) == Some(&b'\n') {
                2
            } else {
                1
            }
        }
        b'\n' | 0x0b | 0x0c | 0x1c | 0x1d | 0x1e => 1,
        0xC2 => {
            if bytes.get(i + 1) == Some(&0x85) {
                2
            } else {
                0
            }
        }
        0xE2 => {
            if bytes.get(i + 1) == Some(&0x80) && matches!(bytes.get(i + 2), Some(0xA8 | 0xA9)) {
                3
            } else {
                0
            }
        }
        _ => 0,
    }
}

/// Python `str.strip()`.
#[inline]
pub fn strip(s: &str) -> &str {
    // Both ends ASCII and not whitespace (the usual case): nothing to strip.
    match (s.as_bytes().first(), s.as_bytes().last()) {
        (Some(&first), Some(&last))
            if first < 0x80 && last < 0x80 && !is_ascii_space(first) && !is_ascii_space(last) =>
        {
            s
        }
        _ => s.trim_matches(is_space),
    }
}

/// Python `str.lstrip()`.
#[inline]
pub fn lstrip(s: &str) -> &str {
    s.trim_start_matches(is_space)
}

/// Python `str.rstrip()`.
#[inline]
pub fn rstrip(s: &str) -> &str {
    s.trim_end_matches(is_space)
}

/// Python `str.split()` with no arguments: runs of whitespace separate words, no empty words.
pub fn split_whitespace(s: &str) -> impl Iterator<Item = &str> {
    s.split(is_space).filter(|w| !w.is_empty())
}

/// Python `" ".join(s.split())`.
pub fn collapse_whitespace(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for word in split_whitespace(s) {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(word);
    }
    out
}

/// Python `str.splitlines()` (without `keepends`).
pub fn splitlines(s: &str) -> SplitLines<'_> {
    SplitLines { s, pos: 0 }
}

/// Iterator returned by [`splitlines`].
pub struct SplitLines<'a> {
    s: &'a str,
    pos: usize,
}

impl<'a> Iterator for SplitLines<'a> {
    type Item = &'a str;

    fn next(&mut self) -> Option<&'a str> {
        let bytes = self.s.as_bytes();
        let start = self.pos;
        if start >= bytes.len() {
            return None;
        }
        let mut i = start;
        while i < bytes.len() {
            let n = utf8_line_break_len(bytes, i);
            if n > 0 {
                self.pos = i + n;
                return self.s.get(start..i);
            }
            i += 1;
        }
        self.pos = bytes.len();
        self.s.get(start..)
    }
}

/// Python `len(s)`: the number of code points (bytes that are not UTF-8 continuation bytes,
/// counted 8 at a time).
#[inline]
pub fn char_len(s: &str) -> usize {
    const HI: u64 = 0x8080_8080_8080_8080;
    let b = s.as_bytes();
    let mut chunks = b.chunks_exact(8);
    let mut continuation = 0usize;
    for chunk in chunks.by_ref() {
        let w = u64::from_le_bytes(<[u8; 8]>::try_from(chunk).unwrap_or([0; 8]));
        // Bit 7 set and bit 6 clear: `10xxxxxx`.
        continuation += (w & !(w << 1) & HI).count_ones() as usize;
    }
    continuation += chunks
        .remainder()
        .iter()
        .filter(|&&c| (c & 0xC0) == 0x80)
        .count();
    b.len() - continuation
}

/// Python `s[:n]`: the first `n` code points.
pub fn prefix_chars(s: &str, n: usize) -> &str {
    match s.char_indices().nth(n) {
        Some((i, _)) => s.get(..i).unwrap_or(s),
        None => s,
    }
}

/// Python `str.casefold()` (full case folding, Unicode 15.1).
pub fn casefold(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match CASEFOLD.binary_search_by_key(&(c as u32), |&(cp, _)| cp) {
            Ok(i) => match CASEFOLD.get(i) {
                Some(&(_, folded)) => out.push_str(folded),
                None => out.push(c),
            },
            Err(_) => out.push(c),
        }
    }
    out
}

/// Python `str.lower()`. Rust implements the same full lowercase mapping, Final_Sigma included;
/// only characters new in Unicode 16 can differ from Python 3.13 (design 8.4).
#[inline]
pub fn lower(s: &str) -> String {
    if s.is_ascii() {
        s.to_ascii_lowercase()
    } else {
        s.to_lowercase()
    }
}

/// Python `repr(x)` for a float (`float_repr_style == "short"`): the shortest digits that round
/// trip, in fixed notation when the decimal exponent is in `-4 <= e < 16` (with `.0` added to
/// integers), else in exponent notation with a signed, at least two-digit exponent.
pub fn float_repr(x: f64) -> String {
    if x.is_nan() {
        return "nan".to_string();
    }
    if x.is_infinite() {
        return if x > 0.0 {
            "inf".to_string()
        } else {
            "-inf".to_string()
        };
    }
    let negative = x.is_sign_negative();
    // `{:e}` prints the shortest round-trip digits as `d[.ddd]e<exp>`.
    let sci = format!("{:e}", x.abs());
    let (mantissa, exp) = match sci.split_once('e') {
        Some((m, e)) => (m, e.parse::<i64>().unwrap_or(0)),
        None => (sci.as_str(), 0),
    };
    let mut digits: String = mantissa.chars().filter(char::is_ascii_digit).collect();
    while digits.len() > 1 && digits.ends_with('0') {
        digits.pop();
    }
    if digits.is_empty() {
        digits.push('0');
    }
    // Python's decpt: the decimal point sits after `decpt` digits.
    let decpt = if digits == "0" { 1 } else { exp + 1 };
    let mut out = String::new();
    if negative {
        out.push('-');
    }
    let ndigits = i64::try_from(digits.len()).unwrap_or(i64::MAX);
    if decpt <= -4 || decpt > 16 {
        let mut chars = digits.chars();
        if let Some(first) = chars.next() {
            out.push(first);
        }
        let rest: String = chars.collect();
        if !rest.is_empty() {
            out.push('.');
            out.push_str(&rest);
        }
        let e = decpt - 1;
        out.push('e');
        out.push(if e < 0 { '-' } else { '+' });
        out.push_str(&format!("{:02}", e.unsigned_abs()));
    } else if decpt <= 0 {
        out.push_str("0.");
        for _ in 0..(-decpt) {
            out.push('0');
        }
        out.push_str(&digits);
    } else if decpt >= ndigits {
        out.push_str(&digits);
        for _ in 0..(decpt - ndigits) {
            out.push('0');
        }
        out.push_str(".0");
    } else {
        let split = usize::try_from(decpt).unwrap_or(0);
        out.push_str(digits.get(..split).unwrap_or(""));
        out.push('.');
        out.push_str(digits.get(split..).unwrap_or(""));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn whitespace_matches_the_table_for_every_code_point() {
        let mut buf = [0u8; 4];
        for cp in 0..=0x10FFFFu32 {
            let Some(c) = char::from_u32(cp) else {
                continue;
            };
            let want = WHITESPACE.binary_search(&cp).is_ok();
            assert_eq!(is_space(c), want, "is_space({cp:#x})");
            let enc = c.encode_utf8(&mut buf).as_bytes();
            let len = utf8_space_len(enc, 0);
            assert_eq!(
                len,
                if want { enc.len() } else { 0 },
                "utf8_space_len({cp:#x})"
            );
            let lb = utf8_line_break_len(enc, 0);
            assert_eq!(lb > 0, is_line_break(c), "line break {cp:#x}");
        }
    }

    #[test]
    fn strip_split_and_splitlines_follow_python() {
        assert_eq!(strip("\u{a0}\u{1c} a b \u{3000}"), "a b");
        assert_eq!(
            split_whitespace("  a\u{2028}b\tc  ").collect::<Vec<_>>(),
            ["a", "b", "c"]
        );
        assert_eq!(
            collapse_whitespace("  Senior   3D\nArtist "),
            "Senior 3D Artist"
        );
        let lines: Vec<&str> = splitlines("  a \r\n\r\n b \u{c} c\u{1c} d   ").collect();
        assert_eq!(lines, ["  a ", "", " b ", " c", " d   "]);
        assert_eq!(splitlines("a\n").collect::<Vec<_>>(), ["a"]);
        assert_eq!(splitlines("\n").collect::<Vec<_>>(), [""]);
        assert_eq!(splitlines("").count(), 0);
        assert_eq!(
            splitlines("a\u{85}b\u{2029}c\r").collect::<Vec<_>>(),
            ["a", "b", "c"]
        );
    }

    #[test]
    fn code_point_lengths_and_slices() {
        assert_eq!(char_len("⚠️"), 2);
        assert_eq!(char_len("Café"), 4);
        let mixed = "Développeur·se Rust ⚠️ 日本語のテキスト 🎮 plain ascii tail, é";
        for (start, _) in mixed.char_indices() {
            for (end, _) in mixed.char_indices().skip_while(|&(e, _)| e < start) {
                let s = &mixed[start..end];
                assert_eq!(char_len(s), s.chars().count(), "{s:?}");
            }
        }
        assert_eq!(prefix_chars("Café au lait", 4), "Café");
        assert_eq!(prefix_chars("abc", 10), "abc");
        assert_eq!(prefix_chars("abc", 0), "");
    }

    #[test]
    fn casefold_is_full_case_folding() {
        assert_eq!(casefold("Straße GmbH"), "strasse gmbh");
        assert_eq!(casefold("ﬁnal Ⅻ ΣΑΣ"), "final ⅻ σασ");
        assert_eq!(lower("ΣΑΣ"), "σας");
    }

    #[test]
    fn float_repr_matches_python() {
        let cases = [
            (45000.0, "45000.0"),
            (0.0, "0.0"),
            (-0.0, "-0.0"),
            (1.0, "1.0"),
            (1e16, "1e+16"),
            (1e15, "1000000000000000.0"),
            (0.0001, "0.0001"),
            (0.00001, "1e-05"),
            (123.456, "123.456"),
            (1.5e-7, "1.5e-07"),
            (2.5, "2.5"),
            (1e22, "1e+22"),
            (1.2345e100, "1.2345e+100"),
            (5e-324, "5e-324"),
            (0.1, "0.1"),
            (1.0 / 3.0, "0.3333333333333333"),
            (f64::INFINITY, "inf"),
            (f64::NEG_INFINITY, "-inf"),
            (f64::NAN, "nan"),
            (9007199254740993.0, "9007199254740992.0"),
            (123456789012345680.0, "1.2345678901234568e+17"),
        ];
        for (x, want) in cases {
            assert_eq!(float_repr(x), want, "{x:?}");
        }
    }
}
