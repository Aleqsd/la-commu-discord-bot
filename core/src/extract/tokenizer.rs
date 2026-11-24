//! CPython 3.13.2 `html.parser.HTMLParser` (with `_markupbase.ParserBase`) as bs4 4.13.5 drives
//! it: `convert_charrefs=False`, `feed(markup)` then `close()`. Each regular expression of the
//! module is a byte matcher here; `\s` is Python's Unicode whitespace in the page's encoding.
//!
//! `feed` runs `goahead(0)` and `close` runs `goahead(1)` once. Both passes are one loop here:
//! `end_mode` starts false; the first "break" of `goahead(0)` switches it on and resumes at the
//! same position, and a "break" in end mode flushes the rest of the document as text (unless a
//! `script`/`style` element is open, in which case the rest is lost). This reproduces, among
//! others, the 3.13.2 rules of design 5.3.1: raw text ends only at `</\s*script\s*>`, `</ name>`
//! closes `name`, comments end at `--\s*>`, an unterminated construct at EOF becomes text, and
//! an `&#` that starts no valid reference ends normal parsing.

use crate::bytesearch::{byte_table, find1, find2, find_dash_dash, find_end_tag_open, in_table};

use super::charset::table_char;
use super::entities;
use super::tree::Scanner;
use crate::pystr;

/// How the scanned bytes map to characters (both are ASCII-compatible).
pub(crate) trait Enc: Copy {
    /// Whether the bytes are UTF-8 (so valid runs can be borrowed as `str`).
    const IS_UTF8: bool;
    /// Byte length of the Python whitespace character at `i`, or 0.
    fn space_len(self, b: &[u8], i: usize) -> usize;
    /// Whether the character that ends just before `i` is whitespace.
    fn space_before(self, b: &[u8], i: usize) -> bool;
    /// Appends the decoded text of `bytes`.
    fn push_decoded(self, bytes: &[u8], out: &mut String);
}

/// UTF-8, where invalid sequences decode to U+FFFD per maximal subpart (Python's `"replace"`).
/// ASCII bytes always end an invalid subpart, so decoding each run between ASCII delimiters
/// equals decoding the whole body first.
#[derive(Clone, Copy)]
pub(crate) struct Utf8;

impl Enc for Utf8 {
    const IS_UTF8: bool = true;

    #[inline]
    fn space_len(self, b: &[u8], i: usize) -> usize {
        pystr::utf8_space_len(b, i)
    }

    #[inline]
    fn space_before(self, b: &[u8], i: usize) -> bool {
        let Some(last) = i.checked_sub(1) else {
            return false;
        };
        let Some(&c) = b.get(last) else { return false };
        if c < 0x80 {
            return pystr::is_ascii_space(c);
        }
        let mut start = last;
        while start > 0 && start + 3 > last && b.get(start).is_some_and(|&x| (x & 0xC0) == 0x80) {
            start -= 1;
        }
        pystr::utf8_space_len(b, start) == i - start
    }

    #[inline]
    fn push_decoded(self, bytes: &[u8], out: &mut String) {
        match std::str::from_utf8(bytes) {
            Ok(s) => out.push_str(s),
            Err(_) => out.push_str(&String::from_utf8_lossy(bytes)),
        }
    }
}

/// An ASCII-compatible single-byte codec.
#[derive(Clone, Copy)]
pub(crate) struct SingleByte(pub(crate) &'static [u16; 256]);

impl Enc for SingleByte {
    const IS_UTF8: bool = false;

    #[inline]
    fn space_len(self, b: &[u8], i: usize) -> usize {
        match b.get(i) {
            Some(&c) if c < 0x80 => usize::from(pystr::is_ascii_space(c)),
            Some(&c) => usize::from(pystr::is_space(table_char(self.0, c))),
            None => 0,
        }
    }

    fn space_before(self, b: &[u8], i: usize) -> bool {
        i.checked_sub(1).is_some_and(|p| self.space_len(b, p) == 1)
    }

    fn push_decoded(self, bytes: &[u8], out: &mut String) {
        out.reserve(bytes.len());
        for &c in bytes {
            if c < 0x80 {
                out.push(char::from(c));
            } else {
                out.push(table_char(self.0, c));
            }
        }
    }
}

/// The element whose raw text is being skipped (`set_cdata_mode`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum RawText {
    Script,
    Style,
}

impl RawText {
    fn name(self) -> &'static [u8] {
        match self {
            RawText::Script => b"script",
            RawText::Style => b"style",
        }
    }
}

/// An attribute value as found in the tag: bytes `start..end`, quotes included when `quoted`.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Val {
    pub(crate) start: usize,
    pub(crate) end: usize,
    pub(crate) quoted: bool,
}

impl Val {
    /// The value without its quotes (what `parse_starttag` unescapes).
    pub(crate) fn inner(self) -> (usize, usize) {
        if self.quoted && self.end >= self.start + 2 {
            (self.start + 1, self.end - 1)
        } else {
            (self.start, self.end)
        }
    }
}

#[inline]
fn is_tag_name_stop(c: u8) -> bool {
    matches!(c, b'\t' | b'\n' | b'\r' | 0x0c | b' ' | b'/' | b'>' | 0)
}

#[inline]
fn is_endtag_name_byte(c: u8) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, b'-' | b'.' | b':' | b'_')
}

/// Bytes of an attribute name that the fast path of [`Scanner::fast_attr`] accepts: ASCII
/// letters, digits and `-_:.` (all inside `attrfind_tolerant`'s `[^\s/=>]`).
static SIMPLE_ATTR: [bool; 256] =
    byte_table!(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b':' | b'.'));

#[inline]
fn is_simple_attr_byte(c: u8) -> bool {
    in_table(&SIMPLE_ATTR, c)
}

#[inline]
fn is_declname_byte(c: u8) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b'.')
}

impl<E: Enc> Scanner<'_, E> {
    #[inline]
    fn at(&self, i: usize) -> Option<u8> {
        self.b.get(i).copied()
    }

    /// `\s*`.
    #[inline]
    fn skip_ws(&self, mut k: usize) -> usize {
        while let Some(&c) = self.b.get(k) {
            if c < 0x80 {
                if !pystr::is_ascii_space(c) {
                    break;
                }
                k += 1;
            } else {
                let n = self.enc.space_len(self.b, k);
                if n == 0 {
                    break;
                }
                k += n;
            }
        }
        k
    }

    /// `(?:\s|/(?!>))*`.
    #[inline(always)]
    fn skip_seps(&self, k: usize) -> usize {
        // Most calls start on a name byte or `>` (ASCII above the space, other than `/`), or on
        // one space followed by one.
        let plain = |c: u8| c > b' ' && c < 0x80 && c != b'/';
        match self.b.get(k) {
            Some(&c) if plain(c) => k,
            Some(b' ') => match self.b.get(k + 1) {
                Some(&c) if plain(c) => k + 1,
                _ => self.skip_seps_from(k + 1),
            },
            _ => self.skip_seps_from(k),
        }
    }

    /// [`Self::skip_seps`] past its first byte check.
    fn skip_seps_from(&self, mut k: usize) -> usize {
        while let Some(&c) = self.b.get(k) {
            if c < 0x80 {
                if pystr::is_ascii_space(c) || (c == b'/' && self.at(k + 1) != Some(b'>')) {
                    k += 1;
                } else {
                    break;
                }
            } else {
                let n = self.enc.space_len(self.b, k);
                if n == 0 {
                    break;
                }
                k += n;
            }
        }
        k
    }

    /// `[^>\s]*`.
    #[inline]
    fn scan_bare(&self, mut k: usize) -> usize {
        while let Some(&c) = self.b.get(k) {
            if c < 0x80 {
                if c == b'>' || pystr::is_ascii_space(c) {
                    break;
                }
            } else if self.enc.space_len(self.b, k) > 0 {
                break;
            }
            k += 1;
        }
        k
    }

    /// `[^\s/=>]*`: the rest of an attribute name.
    #[inline]
    fn scan_attr_name(&self, mut k: usize) -> usize {
        while let Some(&c) = self.b.get(k) {
            if c < 0x80 {
                if c == b'/' || c == b'=' || c == b'>' || pystr::is_ascii_space(c) {
                    break;
                }
            } else if self.enc.space_len(self.b, k) > 0 {
                break;
            }
            k += 1;
        }
        k
    }

    /// `(?<=['"\s/])` at `k`.
    #[inline]
    fn attr_lookbehind(&self, k: usize) -> bool {
        match k.checked_sub(1).and_then(|p| self.at(p)) {
            Some(b'"' | b'\'' | b'/') => true,
            Some(_) => self.enc.space_before(self.b, k),
            None => false,
        }
    }

    /// The `goahead` loop over the whole body.
    pub(crate) fn run(&mut self) {
        let n = self.b.len();
        let mut i = 0usize;
        while i < n && self.stop.is_none() {
            let j = match self.cdata {
                Some(raw) => match self.find_raw_close(i, raw) {
                    Some(j) => j,
                    None => match self.brk(i) {
                        Some(ni) => {
                            i = ni;
                            continue;
                        }
                        None => return self.finish(),
                    },
                },
                None => self
                    .b
                    .get(i..)
                    .and_then(|rest| find2(b'<', b'&', rest))
                    .map_or(n, |p| i + p),
            };
            if i < j {
                self.data_raw(i, j);
            }
            i = j;
            if i >= n {
                break;
            }
            if self.at(i) == Some(b'<') {
                let next = self.at(i + 1);
                let parsed = if next.is_some_and(|c| c.is_ascii_alphabetic()) {
                    self.parse_starttag(i)
                } else if next == Some(b'/') {
                    self.parse_endtag(i)
                } else if self.b.get(i..i + 4) == Some(b"<!--") {
                    self.parse_comment(i)
                } else if next == Some(b'?') {
                    self.parse_pi(i)
                } else if next == Some(b'!') {
                    self.parse_html_declaration(i)
                } else if i + 1 < n {
                    self.data_str("<");
                    Some(i + 1)
                } else {
                    match self.brk(i) {
                        Some(ni) => {
                            i = ni;
                            continue;
                        }
                        None => return self.finish(),
                    }
                };
                match parsed {
                    Some(k) => i = k,
                    None if !self.end_mode => {
                        self.end_mode = true;
                    }
                    None => {
                        // Incomplete construct in close(): text up to the next '>' (inclusive),
                        // else up to the next '<', else one character.
                        let k = match self.b.get(i + 1..).and_then(|r| find1(b'>', r)) {
                            Some(p) => i + 1 + p + 1,
                            None => self
                                .b
                                .get(i + 1..)
                                .and_then(|r| find1(b'<', r))
                                .map_or(i + 1, |p| i + 1 + p),
                        };
                        self.data_raw(i, k);
                        i = k;
                    }
                }
            } else if self.at(i + 1) == Some(b'#') {
                if let Some((k, number)) = self.match_charref(i) {
                    self.data_charref(number);
                    i = k;
                    continue;
                }
                let mut at = i;
                if self.last_semicolon.is_some_and(|p| p >= i) {
                    self.data_str("&#");
                    at = i + 2;
                }
                match self.brk(at) {
                    Some(ni) => i = ni,
                    None => return self.finish(),
                }
            } else {
                if let Some((name_end, k)) = self.match_entityref(i) {
                    self.data_entity(i + 1, name_end);
                    i = k;
                    continue;
                }
                if self.at(i + 1).is_some_and(|c| c.is_ascii_alphabetic()) {
                    // `incomplete` matched: only at the end of the document.
                    let at = if self.end_mode && i + 2 == n {
                        i + 1
                    } else {
                        i
                    };
                    match self.brk(at) {
                        Some(ni) => i = ni,
                        None => return self.finish(),
                    }
                } else if i + 1 < n {
                    self.data_str("&");
                    i += 1;
                } else {
                    match self.brk(i) {
                        Some(ni) => i = ni,
                        None => return self.finish(),
                    }
                }
            }
        }
        self.finish();
    }

    /// A `break` out of `goahead`: the first one ends `feed()` (resume in `close()` at `i`); the
    /// second ends parsing, `close()` handing the rest to `handle_data` unless in raw text.
    fn brk(&mut self, i: usize) -> Option<usize> {
        if !self.end_mode {
            self.end_mode = true;
            return Some(i);
        }
        let n = self.b.len();
        if i < n && self.cdata.is_none() {
            self.data_raw(i, n);
        }
        None
    }

    /// `parse_starttag` + `check_for_whole_start_tag`: `Some(end)` or `None` when incomplete.
    fn parse_starttag(&mut self, i: usize) -> Option<usize> {
        let name_start = i + 1;
        let rest = self.b.get(name_start + 1..).unwrap_or(&[]);
        let name_end = name_start
            + 1
            + rest
                .iter()
                .position(|&c| is_tag_name_stop(c))
                .unwrap_or(rest.len());
        let id = self.intern_name(name_start, name_end);
        let interest = self.attr_interest(id);
        if interest.any() {
            self.tag_attrs.clear();
        }

        let mut k = self.skip_seps(name_end);
        // `(?<=['"\s/])` holds at `k` when separators were skipped just before it, or when a
        // quoted value ends there.
        let mut after_sep = k > name_end;
        loop {
            let Some(c) = self.at(k) else { break };
            if c == b'>' {
                break;
            }
            let lookbehind = after_sep || self.attr_lookbehind(k);
            if lookbehind && is_simple_attr_byte(c) {
                if let Some((an_end, v)) = self.fast_attr(k) {
                    if interest.any() {
                        self.record_attr(interest, k, an_end, Some(v));
                    }
                    k = self.skip_seps(v.end);
                    after_sep = true;
                    continue;
                }
            }
            if !lookbehind || c == b'/' || self.enc.space_len(self.b, k) > 0 {
                break;
            }
            let an_start = k;
            k = self.scan_attr_name(k + 1);
            let an_end = k;
            let value = self.parse_attr_value(k);
            if let Some(v) = value {
                k = v.end;
            }
            if interest.any() {
                self.record_attr(interest, an_start, an_end, value);
            }
            k = self.skip_seps(k);
            after_sep = false;
        }

        let (endpos, startend) = match self.at(k) {
            Some(b'>') => (k + 1, false),
            Some(b'/') if self.at(k + 1) == Some(b'>') => (k + 2, true),
            None => return None,
            Some(c) if c.is_ascii_alphabetic() || c == b'=' || c == b'/' => return None,
            Some(_) => {
                // A start tag that ends without '>' (e.g. NUL after the name): its text is data.
                self.data_raw(i, k);
                return Some(k);
            }
        };
        self.on_start_tag(id, startend, endpos);
        if !startend {
            self.cdata = self.raw_text_kind(id);
        }
        Some(endpos)
    }

    /// The usual attribute, `name="value"` or `name='value'`, at `k` (where the general loop
    /// would start an attribute): a name of [`is_simple_attr_byte`] bytes, one `=`, and a quoted
    /// value whose closing quote exists. `attrfind_tolerant` matches it the same way (the name
    /// stops at the `=`, `\s*=+\s*` takes that one `=`, and the quoted alternative wins), so
    /// `(name end, value)` is what the general path computes. `None` for anything else.
    #[inline(always)]
    fn fast_attr(&self, k: usize) -> Option<(usize, Val)> {
        let b = self.b;
        let mut e = k;
        while b.get(e).is_some_and(|&c| is_simple_attr_byte(c)) {
            e += 1;
        }
        if b.get(e) != Some(&b'=') {
            return None;
        }
        let quote = *b.get(e + 1)?;
        if quote != b'"' && quote != b'\'' {
            return None;
        }
        let close = find1(quote, b.get(e + 2..)?)?;
        Some((
            e,
            Val {
                start: e + 1,
                end: e + 2 + close + 1,
                quoted: true,
            },
        ))
    }

    /// The optional `\s*=+\s*(VALUE)` of an attribute (both `attrfind_tolerant` and
    /// `locatestarttagend_tolerant`, with the regex engine's backtracking).
    fn parse_attr_value(&self, q: usize) -> Option<Val> {
        let p1 = self.skip_ws(q);
        if self.at(p1) != Some(b'=') {
            return None;
        }
        let mut p2 = p1;
        while self.at(p2) == Some(b'=') {
            p2 += 1;
        }
        let eq_count = p2 - p1;
        let mut p3 = p2;
        let mut last_ws = None;
        loop {
            let l = self.enc.space_len(self.b, p3);
            if l == 0 {
                break;
            }
            last_ws = Some(p3);
            p3 += l;
        }
        match self.at(p3) {
            Some(quote @ (b'\'' | b'"')) => {
                if let Some(off) = self.b.get(p3 + 1..).and_then(|r| find1(quote, r)) {
                    let end = p3 + 1 + off + 1;
                    return Some(Val {
                        start: p3,
                        end,
                        quoted: true,
                    });
                }
                // No closing quote: give back one whitespace character (empty bare value), else
                // one '=' (bare value from that '='), else no value at all.
                if let Some(ws) = last_ws {
                    return Some(Val {
                        start: ws,
                        end: ws,
                        quoted: false,
                    });
                }
                if eq_count >= 2 {
                    let s = p2 - 1;
                    return Some(Val {
                        start: s,
                        end: self.scan_bare(s),
                        quoted: false,
                    });
                }
                None
            }
            _ => Some(Val {
                start: p3,
                end: self.scan_bare(p3),
                quoted: false,
            }),
        }
    }

    /// `parse_endtag`.
    fn parse_endtag(&mut self, i: usize) -> Option<usize> {
        // endtagfind: </\s*([a-zA-Z][-.a-zA-Z0-9:_]*)\s*>. When it matches, its '>' is also the
        // first '>' after i + 1 (endendtag), since nothing before it can be a '>'.
        let p = self.skip_ws(i + 2);
        if self.at(p).is_some_and(|c| c.is_ascii_alphabetic()) {
            let rest = self.b.get(p + 1..).unwrap_or(&[]);
            let e = p
                + 1
                + rest
                    .iter()
                    .position(|&c| !is_endtag_name_byte(c))
                    .unwrap_or(rest.len());
            let q = self.skip_ws(e);
            if self.at(q) == Some(b'>') {
                let gtpos = q + 1;
                let id = self.intern_end_name(p, e);
                if let Some(raw) = self.cdata {
                    if self.raw_text_kind(id) != Some(raw) {
                        self.data_raw(i, gtpos);
                        return Some(gtpos);
                    }
                }
                self.on_end_tag(id, gtpos);
                self.cdata = None;
                return Some(gtpos);
            }
        }
        let gt = self.b.get(i + 1..).and_then(|r| find1(b'>', r))?;
        let gtpos = i + 1 + gt + 1;
        if self.cdata.is_some() {
            self.data_raw(i, gtpos);
            return Some(gtpos);
        }
        // tagfind_tolerant at i + 2: [a-zA-Z][^\t\n\r\f />\x00]*
        if self.at(i + 2).is_some_and(|c| c.is_ascii_alphabetic()) {
            let rest = self.b.get(i + 3..).unwrap_or(&[]);
            let e = i
                + 3
                + rest
                    .iter()
                    .position(|&c| is_tag_name_stop(c))
                    .unwrap_or(rest.len());
            let id = self.intern_end_name(i + 2, e);
            self.on_end_tag(id, gtpos);
            return Some(gtpos);
        }
        if self.b.get(i..i + 3) == Some(b"</>") {
            return Some(i + 3);
        }
        // parse_bogus_comment: the '>' after i + 2 is the one found above.
        self.on_markup_decl();
        Some(gtpos)
    }

    /// `parse_comment`: `<!--` ... `--\s*>`.
    fn parse_comment(&mut self, i: usize) -> Option<usize> {
        let mut from = i + 4;
        loop {
            let off = self.b.get(from..).and_then(find_dash_dash)?;
            let p = from + off;
            let q = self.skip_ws(p + 2);
            if self.at(q) == Some(b'>') {
                self.on_markup_decl();
                return Some(q + 1);
            }
            from = p + 1;
        }
    }

    /// `parse_pi`: `<?` ... `>`.
    fn parse_pi(&mut self, i: usize) -> Option<usize> {
        let off = self.b.get(i + 2..).and_then(|r| find1(b'>', r))?;
        self.on_markup_decl();
        Some(i + 2 + off + 1)
    }

    /// `parse_html_declaration`: marked sections, `<!doctype ...>`, or a bogus comment.
    fn parse_html_declaration(&mut self, i: usize) -> Option<usize> {
        if self.b.get(i..i + 3) == Some(b"<![") {
            return self.parse_marked_section(i);
        }
        let from = if self
            .b
            .get(i..i + 9)
            .is_some_and(|s| s.eq_ignore_ascii_case(b"<!doctype"))
        {
            i + 9
        } else {
            i + 2
        };
        let off = self.b.get(from..).and_then(|r| find1(b'>', r))?;
        self.on_markup_decl();
        Some(from + off + 1)
    }

    /// `parse_marked_section`. Unknown keywords made Python raise `ParserRejectedMarkup` and abort
    /// the whole command; here they are skipped up to `]\s*>` like `<![if ...]>` (Q27).
    fn parse_marked_section(&mut self, i: usize) -> Option<usize> {
        let n = self.b.len();
        let start = i + 3;
        if start >= n {
            return None;
        }
        if !self.at(start).is_some_and(|c| c.is_ascii_alphabetic()) {
            return self.skip_marked_section(i);
        }
        let mut e = start + 1;
        while self.at(e).is_some_and(is_declname_byte) {
            e += 1;
        }
        if self.skip_ws(e) >= n {
            return None;
        }
        let name = self.b.get(start..e).unwrap_or(&[]);
        let lower = |s: &[u8]| s.to_ascii_lowercase();
        match lower(name).as_slice() {
            b"temp" | b"cdata" | b"ignore" | b"include" | b"rcdata" => {
                let (ms, me) = self.find_marked_close(start, true)?;
                // unknown_decl: CData when the data starts with "CDATA[" (any case).
                let data = self.b.get(start..ms).unwrap_or(&[]);
                if data.len() >= 6
                    && data
                        .get(..5)
                        .is_some_and(|d| d.eq_ignore_ascii_case(b"cdata"))
                    && data.get(5) == Some(&b'[')
                {
                    self.on_cdata(start + 6, ms);
                } else {
                    self.on_markup_decl();
                }
                Some(me)
            }
            b"if" | b"else" | b"endif" => {
                let (_, me) = self.find_marked_close(start, false)?;
                self.on_markup_decl();
                Some(me)
            }
            _ => self.skip_marked_section(i),
        }
    }

    /// Q27: skips an unknown marked section up to `]\s*>`, or, when none follows, like a bogus
    /// comment up to the next `>` (`None` when there is no `>` either).
    fn skip_marked_section(&mut self, i: usize) -> Option<usize> {
        let end = match self.find_marked_close(i + 3, false) {
            Some((_, me)) => me,
            None => i + 3 + self.b.get(i + 3..).and_then(|r| find1(b'>', r))? + 1,
        };
        self.on_markup_decl();
        Some(end)
    }

    /// `]\s*]\s*>` (`double`) or `]\s*>`: `(match start, match end)`.
    fn find_marked_close(&self, from: usize, double: bool) -> Option<(usize, usize)> {
        let mut from = from;
        loop {
            let off = self.b.get(from..).and_then(|r| find1(b']', r))?;
            let p = from + off;
            let mut q = self.skip_ws(p + 1);
            let ok = if double {
                if self.at(q) == Some(b']') {
                    q = self.skip_ws(q + 1);
                    self.at(q) == Some(b'>')
                } else {
                    false
                }
            } else {
                self.at(q) == Some(b'>')
            };
            if ok {
                return Some((p, q + 1));
            }
            from = p + 1;
        }
    }

    /// The start of the next `</\s*script\s*>` (or `style`), ASCII case-insensitive. Python's
    /// `re.I` also matches `ſ`/`ı`/`İ` spellings, but `parse_endtag` then fails on the non-ASCII
    /// name and keeps the raw text going, which is what skipping them does.
    fn find_raw_close(&self, from: usize, raw: RawText) -> Option<usize> {
        let name = raw.name();
        let first = name.first().copied().unwrap_or(b's');
        let mut from = from;
        loop {
            let off = self
                .b
                .get(from..)
                .and_then(|r| find_end_tag_open(r, first))?;
            let p = from + off;
            let q = self.skip_ws(p + 2);
            if self
                .b
                .get(q..q + name.len())
                .is_some_and(|s| s.eq_ignore_ascii_case(name))
            {
                let r = self.skip_ws(q + name.len());
                if self.at(r) == Some(b'>') {
                    return Some(p);
                }
            }
            from = p + 2;
        }
    }

    /// `charref`: `&#(?:[0-9]+|[xX][0-9a-fA-F]+)[^0-9a-fA-F]`; `(next index, value)`.
    fn match_charref(&self, i: usize) -> Option<(usize, Option<u32>)> {
        let p = i + 2;
        let c = self.at(p)?;
        let (digits_start, hex) = if c.is_ascii_digit() {
            (p, false)
        } else if c == b'x' || c == b'X' {
            (p + 1, true)
        } else {
            return None;
        };
        let mut q = digits_start;
        while self.at(q).is_some_and(|c| {
            if hex {
                c.is_ascii_hexdigit()
            } else {
                c.is_ascii_digit()
            }
        }) {
            q += 1;
        }
        if q == digits_start {
            return None;
        }
        let term = self.at(q)?;
        if term.is_ascii_hexdigit() {
            return None;
        }
        let digits = std::str::from_utf8(self.b.get(digits_start..q)?).ok()?;
        let value = entities::parse_number(digits, hex);
        Some((if term == b';' { q + 1 } else { q }, value))
    }

    /// `entityref`: `&([a-zA-Z][-.a-zA-Z0-9]*)[^a-zA-Z0-9]`; `(name end, next index)`.
    fn match_entityref(&self, i: usize) -> Option<(usize, usize)> {
        let p = i + 1;
        if !self.at(p)?.is_ascii_alphabetic() {
            return None;
        }
        let mut q = p + 1;
        while self
            .at(q)
            .is_some_and(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'.')
        {
            q += 1;
        }
        match self.at(q) {
            Some(b';') => Some((q, q + 1)),
            Some(_) => Some((q, q)),
            None => {
                // At the end, the regex backtracks to the last '-' or '.' as the terminator.
                let r = self
                    .b
                    .get(p + 1..q)?
                    .iter()
                    .rposition(|&c| c == b'-' || c == b'.')?;
                let r = p + 1 + r;
                Some((r, r))
            }
        }
    }
}
