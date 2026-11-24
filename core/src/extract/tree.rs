//! bs4 4.13.5's tree building on top of the tokenizer, and `_extract_page`'s use of the tree,
//! computed while scanning instead of on a built tree.
//!
//! Tree rules (`BeautifulSoupHTMLParser` + `BeautifulSoup`):
//! - no implicit end tags; a start tag pushes an element;
//! - an end tag pops up to the most recent open element of that (full) name, or does nothing
//!   when none is open (`_popToTag` with `open_tag_counter`);
//! - a void element (`<br>`) is pushed and popped at once, and its name is remembered in
//!   `already_closed_empty_element`; a later `</br>`, or the end half of a later `<br/>`, is then
//!   swallowed, which leaves that `<br/>` open (a `<img/>` after an `<img>` therefore swallows the
//!   following content into a dropped `img`, as in Python);
//! - consecutive data events form one string until the next tag or markup declaration
//!   (`endData`); a swallowed end tag does not split it.
//!
//! The element stack at a start tag is exactly the element's final ancestor chain, so the
//! removals of `_extract_page` (dropped names, page `header`/`footer` outside `article`/`main`/
//! `section`, LinkedIn `.related-posts`) are decided when the element opens. Text is
//! `get_text("\n")`: strings of type `NavigableString` or `CData`, i.e. outside dropped subtrees,
//! and outside `template`/`rt`/`rp`/`script`/`style` unless they are CDATA.

use std::borrow::Cow;

use memchr::memrchr;

use super::table::{hash_bytes, hash_parts, hash_plain_ascii, ByteMap, StrSet, U64Map};
use super::tokenizer::{Enc, RawText, SingleByte, Utf8, Val};
use super::{entities, Extracted, Limits, PageInput, Stop, TextSink, MAX_LINK_LABEL_CHARS};
use crate::bytesearch::{contains, find1};
use crate::pyurl::BaseJoin;
use crate::{links, pystr};

const F_DROP: u8 = 1;
const F_CHROME: u8 = 2;
const F_CONTAINER: u8 = 4;
const F_STRING: u8 = 8;
const F_VOID: u8 = 16;

/// Names with a role, pre-interned with these ids (index = id).
const KNOWN: [(&[u8], u8); 38] = [
    (b"a", 0),
    (b"script", F_DROP | F_STRING),
    (b"style", F_DROP | F_STRING),
    (b"noscript", F_DROP),
    (b"svg", F_DROP),
    (b"img", F_DROP | F_VOID),
    (b"nav", F_DROP),
    (b"header", F_CHROME),
    (b"footer", F_CHROME),
    (b"article", F_CONTAINER),
    (b"main", F_CONTAINER),
    (b"section", F_CONTAINER),
    (b"template", F_STRING),
    (b"rt", F_STRING),
    (b"rp", F_STRING),
    (b"area", F_VOID),
    (b"base", F_VOID),
    (b"br", F_VOID),
    (b"col", F_VOID),
    (b"embed", F_VOID),
    (b"hr", F_VOID),
    (b"input", F_VOID),
    (b"keygen", F_VOID),
    (b"link", F_VOID),
    (b"menuitem", F_VOID),
    (b"meta", F_VOID),
    (b"param", F_VOID),
    (b"source", F_VOID),
    (b"track", F_VOID),
    (b"wbr", F_VOID),
    (b"basefont", F_VOID),
    (b"bgsound", F_VOID),
    (b"command", F_VOID),
    (b"frame", F_VOID),
    (b"image", F_VOID),
    (b"isindex", F_VOID),
    (b"nextid", F_VOID),
    (b"spacer", F_VOID),
];
const ID_A: u32 = 0;
const ID_SCRIPT: u32 = 1;
const ID_STYLE: u32 = 2;
const NO_DROP: usize = usize::MAX;

/// Which attributes of the current start tag matter.
#[derive(Clone, Copy)]
pub(crate) struct Interest {
    anchor: bool,
    class: bool,
}

impl Interest {
    #[inline]
    pub(crate) fn any(self) -> bool {
        self.anchor || self.class
    }
}

/// The last value of each attribute that matters (bs4 keeps the last duplicate).
#[derive(Default, Clone, Copy)]
pub(crate) struct TagAttrs {
    href: Option<Val>,
    title: Option<Val>,
    aria: Option<Val>,
    class: Option<Val>,
}

impl TagAttrs {
    pub(crate) fn clear(&mut self) {
        *self = TagAttrs::default();
    }
}

/// What the scanner keeps per interned name (index = id).
#[derive(Clone, Copy)]
struct NameInfo {
    /// The packed name (`short_key`), 0 for longer names.
    key: u64,
    /// Open elements with this name (bs4's `open_tag_counter`).
    open: u32,
    flags: u8,
}

#[derive(Clone, Copy)]
struct Open {
    id: u32,
    flags: u8,
    anchor: bool,
    /// The packed name (`short_key`), 0 for longer names.
    key: u64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Node {
    /// No data since the last `endData`.
    Idle,
    /// The current string is not needed.
    Skip,
    /// The current string is collected.
    Collect,
}

/// An open anchor whose label may still decide its link's label.
struct Anchor {
    link: usize,
    order: u32,
    label: String,
    chars: usize,
    full: bool,
    title: Option<Val>,
    aria: Option<Val>,
}

pub(crate) struct Scanner<'a, E: Enc> {
    pub(crate) b: &'a [u8],
    pub(crate) enc: E,
    pub(crate) end_mode: bool,
    pub(crate) cdata: Option<RawText>,
    pub(crate) last_semicolon: Option<usize>,
    pub(crate) stop: Option<Stop>,
    pub(crate) tag_attrs: TagAttrs,
    lim: Limits,
    /// Lowercased names that have no packed key (longer than 8 bytes, or not ASCII).
    long_names: ByteMap,
    /// Lowercase ASCII names of at most 8 bytes, packed in a `u64` (names never contain NUL).
    short_names: U64Map,
    name_buf: Vec<u8>,
    info: Vec<NameInfo>,
    void_closed: [u32; KNOWN.len()],
    stack: Vec<Open>,
    drop_at: usize,
    containers: u32,
    string_containers: u32,
    noise: bool,
    text: TextSink,
    node: Node,
    node_range: Option<(usize, usize)>,
    node_buf: String,
    scratch: String,
    anchors: Vec<Anchor>,
    collecting: usize,
    anchor_order: u32,
    join: BaseJoin,
    job_rule: links::JoinedJobRule,
    href_cache: HrefCache,
    hrefs_resolved: usize,
    /// Kept links, in page order.
    links: StrSet,
    labels: Vec<Option<(u32, String)>>,
    extra_preferred: usize,
    link_bytes: usize,
    links_capped: bool,
    preferred_skipped: bool,
    hrefs_capped: bool,
    kept_tags: usize,
    scanned_tags: usize,
    stop_offset: usize,
}

/// Scans UTF-8 bytes (invalid sequences decode to U+FFFD).
#[inline(never)]
pub(crate) fn scan_utf8(bytes: &[u8], input: &PageInput<'_>, lim: &Limits) -> Extracted {
    Scanner::new(bytes, Utf8, input, lim).into_result()
}

/// The signature of [`scan_single_byte`].
pub(crate) type ScanSingleByte =
    fn(&[u8], &'static [u16; 256], &PageInput<'_>, &Limits) -> Extracted;

/// Scans the bytes of an ASCII-compatible single-byte codec.
#[inline(never)]
pub(crate) fn scan_single_byte(
    bytes: &[u8],
    table: &'static [u16; 256],
    input: &PageInput<'_>,
    lim: &Limits,
) -> Extracted {
    Scanner::new(bytes, SingleByte(table), input, lim).into_result()
}

impl<'a, E: Enc> Scanner<'a, E> {
    fn new(b: &'a [u8], enc: E, input: &PageInput<'_>, lim: &Limits) -> Self {
        let mut short_names = U64Map::new(7);
        for (i, &(name, _)) in KNOWN.iter().enumerate() {
            let id = u32::try_from(i).unwrap_or(u32::MAX);
            if let Some(key) = short_key(name) {
                short_names.insert(key, id);
            }
        }
        let join = BaseJoin::new(input.final_url);
        Scanner {
            b,
            enc,
            end_mode: false,
            cdata: None,
            last_semicolon: memrchr(b';', b),
            stop: None,
            tag_attrs: TagAttrs::default(),
            lim: *lim,
            long_names: ByteMap::new(),
            short_names,
            name_buf: Vec::with_capacity(32),
            info: KNOWN
                .iter()
                .map(|&(n, flags)| NameInfo {
                    key: short_key(n).unwrap_or(0),
                    open: 0,
                    flags,
                })
                .collect(),
            void_closed: [0; KNOWN.len()],
            stack: Vec::with_capacity(256),
            drop_at: NO_DROP,
            containers: 0,
            string_containers: 0,
            noise: super::is_linkedin(input.final_url),
            text: TextSink::new(lim.max_text_chars),
            node: Node::Idle,
            node_range: None,
            node_buf: String::new(),
            scratch: String::new(),
            anchors: Vec::new(),
            collecting: 0,
            anchor_order: 0,
            job_rule: links::JoinedJobRule::new(&join, &links::site_host(input.source_url)),
            join,
            href_cache: HrefCache {
                slots: U64Map::with_capacity(lim.max_hrefs),
                entries: Vec::new(),
                owned: Vec::new(),
            },
            hrefs_resolved: 0,
            links: StrSet::with_capacity(lim.max_links.saturating_mul(2)),
            labels: Vec::new(),
            extra_preferred: 0,
            link_bytes: 0,
            links_capped: false,
            preferred_skipped: false,
            hrefs_capped: false,
            kept_tags: 0,
            scanned_tags: 0,
            stop_offset: b.len(),
        }
    }

    fn into_result(mut self) -> Extracted {
        self.run();
        let mut out = Extracted {
            links: std::mem::replace(&mut self.links, StrSet::with_capacity(0)).into_strings(),
            labels: std::mem::take(&mut self.labels)
                .into_iter()
                .map(|l| l.map(|(_, s)| s))
                .collect(),
            kept_tags: self.kept_tags,
            scanned_tags: self.scanned_tags,
            stop: self.stop,
            stop_offset: self.stop_offset,
            input_len: self.b.len(),
            links_capped: self.links_capped,
            preferred_skipped: self.preferred_skipped,
            hrefs_capped: self.hrefs_capped,
            ..Extracted::default()
        };
        let text = std::mem::replace(&mut self.text, TextSink::new(0));
        text.finish(&mut out);
        out
    }

    #[inline]
    fn in_drop(&self) -> bool {
        self.drop_at != NO_DROP
    }

    /// The lowercased name (`.lower()`), interned.
    #[inline(always)]
    pub(crate) fn intern_name(&mut self, start: usize, end: usize) -> u32 {
        let key = short_key_at(self.b, start, end);
        if let Some(id) = key.and_then(|k| self.short_names.get(k)) {
            return id;
        }
        self.intern_new_name(start, end, key)
    }

    /// [`Self::intern_name`] for a name that is long, not ASCII or not seen yet. Every known name
    /// is short ASCII, so a name lowercases to one only through a non-ASCII spelling (the Kelvin
    /// sign `\u{212A}` lowercases to `k`), which the packed key of the lowercased name finds.
    #[inline(never)]
    fn intern_new_name(&mut self, start: usize, end: usize, key: Option<u64>) -> u32 {
        let raw = self.b.get(start..end).unwrap_or(&[]);
        self.name_buf.clear();
        if raw.is_ascii() {
            self.name_buf.extend(raw.iter().map(u8::to_ascii_lowercase));
        } else {
            let mut s = String::new();
            self.enc.push_decoded(raw, &mut s);
            self.name_buf.extend_from_slice(pystr::lower(&s).as_bytes());
        }
        let lower_key = short_key(&self.name_buf);
        let known = match lower_key {
            Some(k) => self.short_names.get(k),
            None => self.long_names.get(&self.name_buf),
        };
        if let Some(id) = known {
            return id;
        }
        let id = u32::try_from(self.info.len()).unwrap_or(u32::MAX);
        match lower_key {
            Some(k) => {
                self.short_names.insert(k, id);
            }
            None => self.long_names.insert(&self.name_buf, id),
        }
        if let Some(k) = key {
            self.short_names.insert(k, id);
        }
        self.info.push(NameInfo {
            key: lower_key.unwrap_or(0),
            open: 0,
            flags: 0,
        });
        id
    }

    /// [`Self::intern_name`] for an end tag: most end tags close the current element, whose
    /// packed name is compared first.
    #[inline(always)]
    pub(crate) fn intern_end_name(&mut self, start: usize, end: usize) -> u32 {
        if let (Some(k), Some(top)) = (short_key_at(self.b, start, end), self.stack.last()) {
            if top.key == k {
                return top.id;
            }
        }
        self.intern_name(start, end)
    }

    pub(crate) fn raw_text_kind(&self, id: u32) -> Option<RawText> {
        match id {
            ID_SCRIPT => Some(RawText::Script),
            ID_STYLE => Some(RawText::Style),
            _ => None,
        }
    }

    pub(crate) fn attr_interest(&self, id: u32) -> Interest {
        let live = !self.in_drop();
        Interest {
            anchor: live && id == ID_A,
            class: live && self.noise,
        }
    }

    /// Keeps the value of an attribute that matters (names compared as `attrname.lower()`: no
    /// non-ASCII character lowercases into these names).
    #[inline(always)]
    pub(crate) fn record_attr(
        &mut self,
        interest: Interest,
        name_start: usize,
        name_end: usize,
        value: Option<Val>,
    ) {
        let b: &'a [u8] = self.b;
        let name = b.get(name_start..name_end).unwrap_or(&[]);
        let slot = match name.len() {
            4 if interest.anchor && name.eq_ignore_ascii_case(b"href") => &mut self.tag_attrs.href,
            5 if interest.anchor && name.eq_ignore_ascii_case(b"title") => {
                &mut self.tag_attrs.title
            }
            10 if interest.anchor && name.eq_ignore_ascii_case(b"aria-label") => {
                &mut self.tag_attrs.aria
            }
            5 if interest.class && name.eq_ignore_ascii_case(b"class") => &mut self.tag_attrs.class,
            _ => return,
        };
        *slot = Some(value.unwrap_or(Val {
            start: name_end,
            end: name_end,
            quoted: false,
        }));
    }

    /// An attribute's value as bs4 stores it: decoded, then `html.unescape`d. Borrowed from the
    /// page when no decoding is needed.
    fn attr_text(&self, v: Val) -> Cow<'a, str> {
        let (s, e) = v.inner();
        let b: &'a [u8] = self.b;
        let raw = b.get(s..e).unwrap_or(&[]);
        let has_ref = find1(b'&', raw).is_some();
        if !has_ref {
            if let Some(text) = ascii_or_utf8::<E>(raw) {
                return Cow::Borrowed(text);
            }
        }
        let mut decoded = String::with_capacity(raw.len());
        self.enc.push_decoded(raw, &mut decoded);
        if has_ref {
            Cow::Owned(entities::unescape(&decoded))
        } else {
            Cow::Owned(decoded)
        }
    }

    /// Whether the current tag's class tokens include `related-posts`.
    fn has_related_posts(&self) -> bool {
        let Some(v) = self.tag_attrs.class else {
            return false;
        };
        let (s, e) = v.inner();
        let raw = self.b.get(s..e).unwrap_or(&[]);
        if find1(b'&', raw).is_some() {
            return pystr::split_whitespace(&self.attr_text(v)).any(|t| t == "related-posts");
        }
        if !contains(raw, b"related-posts") {
            return false;
        }
        let mut i = s;
        let mut token_start = s;
        while i < e {
            let ws = self.enc.space_len(self.b, i);
            if ws > 0 {
                if self.b.get(token_start..i) == Some(b"related-posts") {
                    return true;
                }
                i += ws;
                token_start = i;
            } else {
                i += 1;
            }
        }
        self.b.get(token_start..e) == Some(b"related-posts")
    }

    // ---- events from the tokenizer -------------------------------------------------------

    /// `handle_starttag` / `handle_startendtag`.
    pub(crate) fn on_start_tag(&mut self, id: u32, startend: bool, endpos: usize) {
        self.end_data();
        self.scanned_tags += 1;
        if self.stack.len() >= self.lim.max_depth {
            self.stop_at(Stop::Depth, endpos);
            return;
        }
        let (flags, key) = match self.info.get_mut(id as usize) {
            Some(n) => {
                n.open += 1;
                (n.flags, n.key)
            }
            None => (0, 0),
        };
        let idx = self.stack.len();
        let mut anchor = false;
        if !self.in_drop() {
            let dropped = flags & F_DROP != 0
                || (flags & F_CHROME != 0 && self.containers == 0)
                || (self.noise && self.has_related_posts());
            if dropped {
                self.drop_at = idx;
            } else {
                self.kept_tags += 1;
                if id == ID_A {
                    anchor = self.open_anchor();
                }
            }
        }
        if flags & F_CONTAINER != 0 {
            self.containers += 1;
        }
        if flags & F_STRING != 0 {
            self.string_containers += 1;
        }
        self.stack.push(Open {
            id,
            flags,
            anchor,
            key,
        });
        let void = flags & F_VOID != 0;
        if void && !startend {
            self.pop_to(id);
            if let Some(c) = self.void_closed.get_mut(id as usize) {
                *c += 1;
            }
        } else if startend {
            let swallowed = void && self.void_closed.get(id as usize).is_some_and(|&c| c > 0);
            if swallowed {
                if let Some(c) = self.void_closed.get_mut(id as usize) {
                    *c -= 1;
                }
            } else {
                self.end_data();
                self.pop_to(id);
            }
        }
        self.check_tag_caps(endpos);
    }

    /// `handle_endtag`.
    pub(crate) fn on_end_tag(&mut self, id: u32, endpos: usize) {
        self.scanned_tags += 1;
        if !self.in_drop() {
            self.kept_tags += 1;
        }
        // Only void names are ever counted in `void_closed`.
        let swallowed = self.void_closed.get(id as usize).is_some_and(|&c| c > 0);
        if swallowed {
            if let Some(c) = self.void_closed.get_mut(id as usize) {
                *c -= 1;
            }
        } else {
            self.end_data();
            self.pop_to(id);
        }
        self.check_tag_caps(endpos);
    }

    fn check_tag_caps(&mut self, endpos: usize) {
        if self.stop.is_some() {
            return;
        }
        if self.kept_tags >= self.lim.max_kept_tags {
            self.stop_at(Stop::KeptTags, endpos);
        } else if self.scanned_tags >= self.lim.max_scanned_tags {
            self.stop_at(Stop::ScannedTags, endpos);
        }
    }

    fn stop_at(&mut self, why: Stop, pos: usize) {
        self.stop = Some(why);
        self.stop_offset = pos;
    }

    #[inline(always)]
    fn pop_to(&mut self, id: u32) {
        if self.stack.last().is_some_and(|top| top.id == id) {
            self.pop_one();
            return;
        }
        if self.info.get(id as usize).is_none_or(|n| n.open == 0) {
            return;
        }
        while let Some(top) = self.pop_one() {
            if top == id {
                break;
            }
        }
    }

    #[inline(always)]
    fn pop_one(&mut self) -> Option<u32> {
        let top = self.stack.pop()?;
        let idx = self.stack.len();
        if let Some(n) = self.info.get_mut(top.id as usize) {
            n.open = n.open.saturating_sub(1);
        }
        if top.flags & F_CONTAINER != 0 {
            self.containers = self.containers.saturating_sub(1);
        }
        if top.flags & F_STRING != 0 {
            self.string_containers = self.string_containers.saturating_sub(1);
        }
        if top.anchor {
            self.close_anchor();
        }
        if idx == self.drop_at {
            self.drop_at = NO_DROP;
        }
        Some(top.id)
    }

    /// Comments, doctype, declarations, processing instructions: they only end the current string.
    pub(crate) fn on_markup_decl(&mut self) {
        self.end_data();
    }

    /// A `<![CDATA[...]]>` section: its own `CData` string, text even inside string containers.
    pub(crate) fn on_cdata(&mut self, start: usize, end: usize) {
        self.end_data();
        if self.in_drop() || !(self.text.wants_more() || self.collecting > 0) {
            return;
        }
        let b: &'a [u8] = self.b;
        let raw = b.get(start..end).unwrap_or(&[]);
        let mut s = std::mem::take(&mut self.scratch);
        s.clear();
        self.enc.push_decoded(raw, &mut s);
        self.process_node(&s);
        self.scratch = s;
    }

    /// `handle_data` with raw bytes `start..end`.
    #[inline]
    pub(crate) fn data_raw(&mut self, start: usize, end: usize) {
        if self.cdata.is_some() || !self.begin_piece() {
            return;
        }
        if self.node_range.is_none() && self.node_buf.is_empty() {
            self.node_range = Some((start, end));
            return;
        }
        self.flush_range();
        let b: &'a [u8] = self.b;
        self.enc
            .push_decoded(b.get(start..end).unwrap_or(&[]), &mut self.node_buf);
    }

    /// `handle_data` with decoded text (`<`, `&`, `&#`).
    pub(crate) fn data_str(&mut self, s: &str) {
        if !self.begin_piece() {
            return;
        }
        self.flush_range();
        self.node_buf.push_str(s);
    }

    /// `handle_charref`.
    pub(crate) fn data_charref(&mut self, number: Option<u32>) {
        if !self.begin_piece() {
            return;
        }
        self.flush_range();
        self.node_buf.push(entities::charref_text(number));
    }

    /// `handle_entityref` for the ASCII name at `start..end`.
    pub(crate) fn data_entity(&mut self, start: usize, end: usize) {
        if !self.begin_piece() {
            return;
        }
        self.flush_range();
        let b: &'a [u8] = self.b;
        let name = b
            .get(start..end)
            .and_then(|n| std::str::from_utf8(n).ok())
            .unwrap_or("");
        entities::push_entityref(name, &mut self.node_buf);
    }

    #[inline]
    fn begin_piece(&mut self) -> bool {
        match self.node {
            Node::Collect => true,
            Node::Skip => false,
            Node::Idle => {
                let want = !self.in_drop()
                    && self.string_containers == 0
                    && (self.text.wants_more() || self.collecting > 0);
                self.node = if want { Node::Collect } else { Node::Skip };
                want
            }
        }
    }

    fn flush_range(&mut self) {
        if let Some((s, e)) = self.node_range.take() {
            let b: &'a [u8] = self.b;
            self.enc
                .push_decoded(b.get(s..e).unwrap_or(&[]), &mut self.node_buf);
        }
    }

    /// `endData`: the current string is complete.
    #[inline(always)]
    fn end_data(&mut self) {
        if self.node == Node::Collect {
            self.end_collected_data();
        } else {
            self.node = Node::Idle;
        }
    }

    /// [`Self::end_data`] for a string that is collected.
    fn end_collected_data(&mut self) {
        self.node = Node::Idle;
        if let Some((s, e)) = self.node_range.take() {
            let b: &'a [u8] = self.b;
            let raw = b.get(s..e).unwrap_or(&[]);
            if is_ascii_blank(raw) {
                return;
            }
            if let Some(text) = ascii_or_utf8::<E>(raw) {
                self.process_node(text);
            } else {
                let mut buf = std::mem::take(&mut self.scratch);
                buf.clear();
                self.enc.push_decoded(raw, &mut buf);
                self.process_node(&buf);
                self.scratch = buf;
            }
        } else if !self.node_buf.is_empty() {
            let buf = std::mem::take(&mut self.node_buf);
            self.process_node(&buf);
            self.node_buf = buf;
            self.node_buf.clear();
        }
    }

    /// One complete text string: page text and the labels of the open anchors.
    fn process_node(&mut self, s: &str) {
        if self.text.wants_more() {
            self.text.push_node(s);
        }
        if self.collecting > 0 {
            for a in self.anchors.iter_mut().filter(|a| !a.full) {
                append_words(a, s);
                if a.full {
                    self.collecting = self.collecting.saturating_sub(1);
                }
            }
        }
    }

    pub(crate) fn finish(&mut self) {
        self.end_data();
        while self.pop_one().is_some() {}
    }

    // ---- anchors and links -------------------------------------------------------------

    fn open_anchor(&mut self) -> bool {
        let Some(href) = self.tag_attrs.href else {
            return false;
        };
        let (s, e) = href.inner();
        let b: &'a [u8] = self.b;
        let raw = b.get(s..e).unwrap_or(&[]);
        // The usual href is ASCII without `&` or surrounding whitespace: its bytes are its
        // stripped text, hashed while they are checked.
        let plain = match (raw.first(), raw.last()) {
            (Some(&first), Some(&last))
                if !pystr::is_ascii_space(first) && !pystr::is_ascii_space(last) =>
            {
                hash_plain_ascii(raw)
            }
            _ => None,
        };
        let registered = match plain {
            Some(hash) => self.register_href(hash, raw),
            None => {
                let text = self.attr_text(href);
                let h = pystr::strip(&text);
                if h.is_empty() {
                    return false;
                }
                self.register_href(hash_bytes(h.as_bytes()), h.as_bytes())
            }
        };
        let Some(link) = registered else {
            return false;
        };
        if self.labels.get(link).is_some_and(Option::is_some) {
            return false;
        }
        let order = self.anchor_order;
        self.anchor_order = self.anchor_order.saturating_add(1);
        self.anchors.push(Anchor {
            link,
            order,
            label: String::new(),
            chars: 0,
            full: false,
            title: self.tag_attrs.title,
            aria: self.tag_attrs.aria,
        });
        self.collecting += 1;
        true
    }

    fn close_anchor(&mut self) {
        let Some(a) = self.anchors.pop() else { return };
        if !a.full {
            self.collecting = self.collecting.saturating_sub(1);
        }
        let mut label = a.label;
        if label.is_empty() {
            for v in [a.title, a.aria].into_iter().flatten() {
                let text = self.attr_text(v);
                if !pystr::strip(&text).is_empty() {
                    let mut chars = 0;
                    append_words_to(&mut label, &mut chars, &text);
                    break;
                }
            }
        }
        if label.is_empty() {
            return;
        }
        if let Some(slot) = self.labels.get_mut(a.link) {
            let wins = match slot {
                None => true,
                Some((owner, _)) => *owner > a.order,
            };
            if wins {
                *slot = Some((a.order, label));
            }
        }
    }

    /// The link index of a stripped, non-empty href `h` (UTF-8 text) whose [`hash_bytes`] is
    /// `hash`, under the link caps.
    fn register_href(&mut self, hash: u64, h: &[u8]) -> Option<usize> {
        let body: &'a [u8] = self.b;
        if let Some(cached) = self.href_cache.get(hash, h, body) {
            return cached;
        }
        if self.hrefs_resolved >= self.lim.max_hrefs {
            self.hrefs_capped = true;
            return None;
        }
        self.hrefs_resolved += 1;
        let outcome = std::str::from_utf8(h)
            .ok()
            .and_then(|text| self.resolve_new(text));
        self.href_cache.insert(hash, h, body, outcome);
        outcome
    }

    /// Resolves a new href. The link is built (allocated) only when it is kept.
    fn resolve_new(&mut self, h: &str) -> Option<usize> {
        let joined = self.join.join(h)?;
        let (prefix, slice) = self.join.parts(&joined);
        let len = prefix.len() + slice.len();
        if len > self.lim.max_link_chars
            && pystr::char_len(prefix) + pystr::char_len(slice) > self.lim.max_link_chars
        {
            return None;
        }
        let hash = hash_parts(prefix.as_bytes(), slice.as_bytes());
        if let Some(i) = self.links.find_parts(hash, prefix, slice) {
            return Some(i);
        }
        let general = self.links.len() < self.lim.max_links;
        if !general {
            if !self.job_rule.looks_like_job_link(&self.join, &joined) {
                self.links_capped = true;
                return None;
            }
            if self.extra_preferred >= self.lim.max_links {
                self.preferred_skipped = true;
                return None;
            }
        }
        if self.link_bytes + len > self.lim.max_link_bytes {
            if !general || self.job_rule.looks_like_job_link(&self.join, &joined) {
                self.preferred_skipped = true;
            } else {
                self.links_capped = true;
            }
            return None;
        }
        if !general {
            self.extra_preferred += 1;
        }
        self.link_bytes += len;
        self.labels.push(None);
        let link = self.join.into_link(joined);
        Some(self.links.push(hash, link.into_boxed_str()))
    }
}

/// `str` view of raw bytes when no decoding is needed.
#[inline]
fn ascii_or_utf8<E: Enc>(raw: &[u8]) -> Option<&str> {
    if E::IS_UTF8 || raw.is_ascii() {
        std::str::from_utf8(raw).ok()
    } else {
        None
    }
}

/// Appends the words of a string to an anchor's label (`" ".join(text.split())[:80]`).
fn append_words(a: &mut Anchor, s: &str) {
    append_words_to(&mut a.label, &mut a.chars, s);
    if a.chars >= MAX_LINK_LABEL_CHARS {
        a.full = true;
    }
}

fn append_words_to(label: &mut String, chars: &mut usize, s: &str) {
    for word in pystr::split_whitespace(s) {
        if *chars >= MAX_LINK_LABEL_CHARS {
            return;
        }
        if !label.is_empty() {
            label.push(' ');
            *chars += 1;
            if *chars >= MAX_LINK_LABEL_CHARS {
                return;
            }
        }
        for c in word.chars() {
            if *chars >= MAX_LINK_LABEL_CHARS {
                return;
            }
            label.push(c);
            *chars += 1;
        }
    }
}

/// `name` packed in a `u64` when it is ASCII and at most 8 bytes long, lowercased.
#[inline]
fn short_key(name: &[u8]) -> Option<u64> {
    if name.is_empty() || name.len() > 8 {
        return None;
    }
    let mut buf = [0u8; 8];
    for (d, s) in buf.iter_mut().zip(name) {
        *d = *s;
    }
    pack_lower(u64::from_le_bytes(buf))
}

/// [`short_key`] of `b[start..end]`, with one 8-byte load when the page has 8 bytes from `start`.
#[inline]
fn short_key_at(b: &[u8], start: usize, end: usize) -> Option<u64> {
    let len = end.checked_sub(start)?;
    if len == 0 || len > 8 {
        return None;
    }
    match b.get(start..start + 8) {
        Some(w) => {
            let x = u64::from_le_bytes(<[u8; 8]>::try_from(w).ok()?);
            pack_lower(x & (u64::MAX >> (64 - 8 * len)))
        }
        None => short_key(b.get(start..end)?),
    }
}

/// Lowercases a packed ASCII name; `None` when a byte is not ASCII.
#[inline]
fn pack_lower(x: u64) -> Option<u64> {
    const HI: u64 = 0x8080_8080_8080_8080;
    if x & HI != 0 {
        return None;
    }
    // ASCII lowercase of all 8 bytes at once: add 0x20 to the bytes in 'A'..='Z'.
    let ge_a = x.wrapping_add(0x3F3F_3F3F_3F3F_3F3F);
    let gt_z = x.wrapping_add(0x2525_2525_2525_2525);
    Some(x | (((ge_a & !gt_z) & HI) >> 2))
}

/// Whether a string is only ASCII whitespace (such a string adds nothing to text or labels).
#[inline]
fn is_ascii_blank(bytes: &[u8]) -> bool {
    bytes.iter().all(|&c| pystr::is_ascii_space(c))
}

/// The distinct hrefs seen so far and what each resolved to. A key is a byte range of the page
/// when the href is borrowed from it, so most entries allocate nothing.
struct HrefCache {
    /// Hash of an href → index of the newest entry with that hash.
    slots: U64Map,
    entries: Vec<HrefEntry>,
    owned: Vec<Box<[u8]>>,
}

#[derive(Clone, Copy)]
struct HrefEntry {
    /// Byte offset in the page, or index in `owned`.
    start: u32,
    len: u32,
    owned: bool,
    outcome: Option<usize>,
    /// Previous entry with the same hash.
    next: u32,
}

impl HrefCache {
    fn key<'k>(&'k self, e: &HrefEntry, body: &'k [u8]) -> &'k [u8] {
        let start = e.start as usize;
        if e.owned {
            self.owned.get(start).map_or(&[][..], |s| &s[..])
        } else {
            body.get(start..start + e.len as usize).unwrap_or(&[])
        }
    }

    fn get(&self, hash: u64, h: &[u8], body: &[u8]) -> Option<Option<usize>> {
        let mut i = self.slots.get(hash)?;
        while let Some(e) = self.entries.get(i as usize) {
            if self.key(e, body) == h {
                return Some(e.outcome);
            }
            i = e.next;
        }
        None
    }

    fn insert(&mut self, hash: u64, h: &[u8], body: &[u8], outcome: Option<usize>) {
        let body_start = body.as_ptr() as usize;
        let at = (h.as_ptr() as usize).wrapping_sub(body_start);
        let in_body = (h.as_ptr() as usize) >= body_start && at + h.len() <= body.len();
        let range = (u32::try_from(at).ok(), u32::try_from(h.len()).ok());
        let (start, len, owned) = match range {
            (Some(start), Some(len)) if in_body => (start, len, false),
            _ => {
                self.owned.push(h.into());
                (
                    u32::try_from(self.owned.len() - 1).unwrap_or(u32::MAX),
                    0,
                    true,
                )
            }
        };
        let idx = u32::try_from(self.entries.len()).unwrap_or(u32::MAX);
        let next = self.slots.insert(hash, idx).unwrap_or(u32::MAX);
        self.entries.push(HrefEntry {
            start,
            len,
            owned,
            outcome,
            next,
        });
    }
}
