//! Character references.
//!
//! - In text, html.parser (with `convert_charrefs=False`) reports `&#N;` and `&name;` to bs4 4.13.5,
//!   which decodes them (`BeautifulSoupHTMLParser.handle_charref` / `handle_entityref`):
//!   numbers below 256 as windows-1252 (Python's codec, so its 5 undefined bytes fall back to the
//!   code point itself), other numbers as code points or U+FFFD; known names from the HTML5 table,
//!   unknown ones as `&name` (the `;` is lost).
//! - In attribute values, html.parser calls Python's `html.unescape`.
//!
//! The name table is generated from Python's `html.entities.html5` (`entities_table.rs`).

use super::entities_table::{LEGACY, MAX_NAME_LEN, SEMICOLON};

/// Python's cp1252 decoding of 0x80-0x9F; the undefined bytes keep their code point
/// (bs4 then uses `chr(n)`, and `html.unescape` maps them the same way).
const C1: [char; 32] = [
    '\u{20ac}', '\u{81}', '\u{201a}', '\u{192}', '\u{201e}', '\u{2026}', '\u{2020}', '\u{2021}',
    '\u{2c6}', '\u{2030}', '\u{160}', '\u{2039}', '\u{152}', '\u{8d}', '\u{17d}', '\u{8f}',
    '\u{90}', '\u{2018}', '\u{2019}', '\u{201c}', '\u{201d}', '\u{2022}', '\u{2013}', '\u{2014}',
    '\u{2dc}', '\u{2122}', '\u{161}', '\u{203a}', '\u{153}', '\u{9d}', '\u{17e}', '\u{178}',
];

fn lookup(table: &'static [(&'static str, &'static str)], name: &str) -> Option<&'static str> {
    let i = table.binary_search_by(|&(k, _)| k.cmp(name)).ok()?;
    table.get(i).map(|&(_, v)| v)
}

/// The text of `&name;` (bs4's `HTML_ENTITY_TO_CHARACTER`, the HTML5 names without `;`).
pub fn named(name: &str) -> Option<&'static str> {
    lookup(&SEMICOLON, name)
}

/// Value of a run of decimal (`hex == false`) or hexadecimal digits; `None` above U+10FFFF.
pub fn parse_number(digits: &str, hex: bool) -> Option<u32> {
    let radix = if hex { 16 } else { 10 };
    let mut value: u32 = 0;
    for c in digits.chars() {
        let d = c.to_digit(radix)?;
        value = value.checked_mul(radix)?.checked_add(d)?;
        if value > 0x10FFFF {
            return None;
        }
    }
    Some(value)
}

/// bs4 `handle_charref`: the text of `&#N;` in data. `number` is `None` when it exceeds U+10FFFF.
pub fn charref_text(number: Option<u32>) -> char {
    match number {
        Some(n) if (0x80..0xA0).contains(&n) => {
            C1.get((n - 0x80) as usize).copied().unwrap_or('\u{fffd}')
        }
        // Python would keep a lone surrogate (chr(0xD800)); a Rust string cannot.
        Some(n) => char::from_u32(n).unwrap_or('\u{fffd}'),
        None => '\u{fffd}',
    }
}

/// Appends bs4's text for `&name` (no `;` in `name`): the entity's text, or `&name` itself.
pub fn push_entityref(name: &str, out: &mut String) {
    match named(name) {
        Some(v) => out.push_str(v),
        None => {
            out.push('&');
            out.push_str(name);
        }
    }
}

fn is_invalid_codepoint(n: u32) -> bool {
    matches!(n, 0x1..=0x8 | 0xb | 0xe..=0x1f | 0x7f..=0x9f | 0xfdd0..=0xfdef)
        || (n & 0xFFFE) == 0xFFFE
}

/// `html._replace_charref` for a numeric reference.
fn push_unescaped_number(number: Option<u32>, out: &mut String) {
    match number {
        Some(0x00) => out.push('\u{fffd}'),
        Some(0x0d) => out.push('\r'),
        Some(n) if (0x80..0xA0).contains(&n) => {
            out.push(C1.get((n - 0x80) as usize).copied().unwrap_or('\u{fffd}'))
        }
        Some(n) if (0xD800..=0xDFFF).contains(&n) => out.push('\u{fffd}'),
        Some(n) if is_invalid_codepoint(n) => {}
        Some(n) => out.push(char::from_u32(n).unwrap_or('\u{fffd}')),
        None => out.push('\u{fffd}'),
    }
}

fn is_name_stop(c: char) -> bool {
    matches!(c, '\t' | '\n' | '\u{c}' | ' ' | '<' | '&' | '#' | ';')
}

/// Python `html.unescape(s)` (HTML5 rules: legacy names without `;`, longest prefix, invalid
/// numeric references).
pub fn unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    unescape_into(s, &mut out);
    out
}

/// [`unescape`] appending to `out`.
pub fn unescape_into(s: &str, out: &mut String) {
    let mut rest = s;
    while let Some(amp) = rest.find('&') {
        out.push_str(rest.get(..amp).unwrap_or(""));
        let after = rest.get(amp + 1..).unwrap_or("");
        let consumed = unescape_one(after, out);
        match consumed {
            Some(n) => rest = after.get(n..).unwrap_or(""),
            None => {
                out.push('&');
                rest = after;
            }
        }
    }
    out.push_str(rest);
}

/// Matches `_charref` right after an `&`; pushes the replacement and returns the bytes consumed
/// after the `&`, or `None` when nothing matches (the `&` stays literal).
fn unescape_one(after: &str, out: &mut String) -> Option<usize> {
    let b = after.as_bytes();
    if b.first() == Some(&b'#') {
        // #[0-9]+;?  |  #[xX][0-9a-fA-F]+;?
        let digits = b
            .get(1..)
            .map_or(0, |r| r.iter().take_while(|c| c.is_ascii_digit()).count());
        if digits > 0 {
            let text = after.get(1..1 + digits).unwrap_or("");
            push_unescaped_number(parse_number(text, false), out);
            let semi = usize::from(b.get(1 + digits) == Some(&b';'));
            return Some(1 + digits + semi);
        }
        if matches!(b.get(1), Some(b'x' | b'X')) {
            let hex = b.get(2..).map_or(0, |r| {
                r.iter().take_while(|c| c.is_ascii_hexdigit()).count()
            });
            if hex > 0 {
                let text = after.get(2..2 + hex).unwrap_or("");
                push_unescaped_number(parse_number(text, true), out);
                let semi = usize::from(b.get(2 + hex) == Some(&b';'));
                return Some(2 + hex + semi);
            }
        }
        return None;
    }
    // [^\t\n\f <&#;]{1,32};?
    let mut end = 0;
    for (count, (i, c)) in after.char_indices().enumerate() {
        if count >= 32 || is_name_stop(c) {
            break;
        }
        end = i + c.len_utf8();
    }
    if end == 0 {
        return None;
    }
    let name = after.get(..end).unwrap_or("");
    let semi = after.as_bytes().get(end) == Some(&b';');
    let total = end + usize::from(semi);
    if semi {
        if let Some(v) = named(name) {
            out.push_str(v);
            return Some(total);
        }
    } else if let Some(v) = lookup(&LEGACY, name) {
        out.push_str(v);
        return Some(total);
    }
    // Longest prefix (at least 2 characters, never the whole match) among the legacy names.
    let s = after.get(..total).unwrap_or("");
    let chars: Vec<(usize, char)> = s.char_indices().collect();
    let mut x = chars.len().saturating_sub(1);
    while x >= 2 {
        let cut = chars.get(x).map_or(s.len(), |&(i, _)| i);
        let prefix = s.get(..cut).unwrap_or("");
        if prefix.len() <= MAX_NAME_LEN {
            if let Some(v) = lookup(&LEGACY, prefix) {
                out.push_str(v);
                out.push_str(s.get(cut..).unwrap_or(""));
                return Some(total);
            }
        }
        x -= 1;
    }
    out.push('&');
    out.push_str(s);
    Some(total)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unescape_follows_python() {
        assert_eq!(unescape("a &amp; b"), "a & b");
        assert_eq!(unescape("&amp"), "&");
        assert_eq!(unescape("&ampx;"), "&x;");
        assert_eq!(unescape("&notit;"), "\u{ac}it;");
        assert_eq!(unescape("&notin;"), "\u{2209}");
        assert_eq!(unescape("&#65;&#x42;&#X43"), "ABC");
        assert_eq!(
            unescape("&#0;&#13;&#128;&#129;"),
            "\u{fffd}\r\u{20ac}\u{81}"
        );
        assert_eq!(unescape("&#xD800;&#x110000;&#1;"), "\u{fffd}\u{fffd}");
        assert_eq!(unescape("&#z &# &;&"), "&#z &# &;&");
        assert_eq!(unescape("&unknown;"), "&unknown;");
        assert_eq!(unescape("&lt&gt"), "<>");
    }

    #[test]
    fn data_rules_follow_bs4() {
        assert_eq!(charref_text(parse_number("233", false)), 'é');
        assert_eq!(charref_text(parse_number("147", false)), '\u{201c}');
        assert_eq!(charref_text(parse_number("129", false)), '\u{81}');
        assert_eq!(charref_text(parse_number("99999999999", false)), '\u{fffd}');
        let mut s = String::new();
        push_entityref("nbsp", &mut s);
        push_entityref("nosuch", &mut s);
        assert_eq!(s, "\u{a0}&nosuch");
    }
}
