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

use memchr::{memchr, memmem, memrchr};
use rustc_hash::FxHashMap;

use super::tokenizer::{Enc, RawText, SingleByte, Utf8, Val};
use super::{entities, Extracted, Limits, PageInput, Stop, TextSink, MAX_LINK_LABEL_CHARS};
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

#[inline]
fn flags_of(id: u32) -> u8 {
    KNOWN.get(id as usize).map_or(0, |&(_, f)| f)
}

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

#[derive(Clone, Copy)]
struct Open {
    id: u32,
    flags: u8,
    anchor: bool,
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
    names: FxHashMap<Vec<u8>, u32>,
    name_buf: Vec<u8>,
    open_count: Vec<u32>,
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
    source_host: String,
    href_cache: FxHashMap<Box<str>, Option<usize>>,
    hrefs_resolved: usize,
    links: Vec<String>,
    link_index: FxHashMap<String, usize>,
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
pub(crate) fn scan_utf8(bytes: &[u8], input: &PageInput<'_>, lim: &Limits) -> Extracted {
    Scanner::new(bytes, Utf8, input, lim).into_result()
}

/// Scans the bytes of an ASCII-compatible single-byte codec.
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
        let mut names = FxHashMap::default();
        for (i, &(name, _)) in KNOWN.iter().enumerate() {
            names.insert(name.to_vec(), u32::try_from(i).unwrap_or(u32::MAX));
        }
        Scanner {
            b,
            enc,
            end_mode: false,
            cdata: None,
            last_semicolon: memrchr(b';', b),
            stop: None,
            tag_attrs: TagAttrs::default(),
            lim: *lim,
            names,
            name_buf: Vec::with_capacity(32),
            open_count: vec![0; KNOWN.len()],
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
            join: BaseJoin::new(input.final_url),
            source_host: links::site_host(input.source_url),
            href_cache: FxHashMap::default(),
            hrefs_resolved: 0,
            links: Vec::new(),
            link_index: FxHashMap::default(),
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
            links: std::mem::take(&mut self.links),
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
    pub(crate) fn intern_name(&mut self, start: usize, end: usize) -> u32 {
        let raw = self.b.get(start..end).unwrap_or(&[]);
        self.name_buf.clear();
        if raw.is_ascii() {
            self.name_buf.extend(raw.iter().map(u8::to_ascii_lowercase));
        } else {
            let mut s = String::new();
            self.enc.push_decoded(raw, &mut s);
            self.name_buf.extend_from_slice(pystr::lower(&s).as_bytes());
        }
        if let Some(&id) = self.names.get(self.name_buf.as_slice()) {
            return id;
        }
        let id = u32::try_from(self.open_count.len()).unwrap_or(u32::MAX);
        self.names.insert(self.name_buf.clone(), id);
        self.open_count.push(0);
        id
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

    pub(crate) fn record_attr(
        &mut self,
        interest: Interest,
        name_start: usize,
        name_end: usize,
        value: Option<Val>,
    ) {
        let name = self.b.get(name_start..name_end).unwrap_or(&[]);
        let v = value.unwrap_or(Val {
            start: name_end,
            end: name_end,
            quoted: false,
        });
        if interest.anchor {
            if name.eq_ignore_ascii_case(b"href") {
                self.tag_attrs.href = Some(v);
            } else if name.eq_ignore_ascii_case(b"title") {
                self.tag_attrs.title = Some(v);
            } else if name.eq_ignore_ascii_case(b"aria-label") {
                self.tag_attrs.aria = Some(v);
            }
        }
        if interest.class && name.eq_ignore_ascii_case(b"class") {
            self.tag_attrs.class = Some(v);
        }
    }

    /// An attribute's value as bs4 stores it: decoded, then `html.unescape`d.
    fn attr_text(&self, v: Val) -> String {
        let (s, e) = v.inner();
        let raw = self.b.get(s..e).unwrap_or(&[]);
        let mut decoded = String::with_capacity(raw.len());
        self.enc.push_decoded(raw, &mut decoded);
        if memchr(b'&', raw).is_some() {
            entities::unescape(&decoded)
        } else {
            decoded
        }
    }

    /// Whether the current tag's class tokens include `related-posts`.
    fn has_related_posts(&self) -> bool {
        let Some(v) = self.tag_attrs.class else {
            return false;
        };
        let (s, e) = v.inner();
        let raw = self.b.get(s..e).unwrap_or(&[]);
        if memchr(b'&', raw).is_some() {
            return pystr::split_whitespace(&self.attr_text(v)).any(|t| t == "related-posts");
        }
        if memmem::find(raw, b"related-posts").is_none() {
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
        let flags = flags_of(id);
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
        self.stack.push(Open { id, flags, anchor });
        if let Some(c) = self.open_count.get_mut(id as usize) {
            *c += 1;
        }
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
        let swallowed =
            flags_of(id) & F_VOID != 0 && self.void_closed.get(id as usize).is_some_and(|&c| c > 0);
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

    fn pop_to(&mut self, id: u32) {
        if self.open_count.get(id as usize).copied().unwrap_or(0) == 0 {
            return;
        }
        while let Some(top) = self.pop_one() {
            if top == id {
                break;
            }
        }
    }

    fn pop_one(&mut self) -> Option<u32> {
        let top = self.stack.pop()?;
        let idx = self.stack.len();
        if let Some(c) = self.open_count.get_mut(top.id as usize) {
            *c = c.saturating_sub(1);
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
    fn end_data(&mut self) {
        let state = std::mem::replace(&mut self.node, Node::Idle);
        if state != Node::Collect {
            return;
        }
        if let Some((s, e)) = self.node_range.take() {
            let b: &'a [u8] = self.b;
            let raw = b.get(s..e).unwrap_or(&[]);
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
        let h = self.attr_text(href);
        let h = pystr::strip(&h);
        if h.is_empty() {
            return false;
        }
        let Some(link) = self.register_href(h) else {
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

    /// The link index of a stripped href, under the link caps.
    fn register_href(&mut self, h: &str) -> Option<usize> {
        if let Some(&cached) = self.href_cache.get(h) {
            return cached;
        }
        if self.hrefs_resolved >= self.lim.max_hrefs {
            self.hrefs_capped = true;
            return None;
        }
        self.hrefs_resolved += 1;
        let outcome = self.resolve_new(h);
        self.href_cache.insert(h.into(), outcome);
        outcome
    }

    fn resolve_new(&mut self, h: &str) -> Option<usize> {
        let link = self.join.absolute_link(h)?;
        if pystr::char_len(&link) > self.lim.max_link_chars {
            return None;
        }
        if let Some(&i) = self.link_index.get(link.as_str()) {
            return Some(i);
        }
        let general = self.links.len() < self.lim.max_links;
        if !general {
            if !links::looks_like_job_link(&link, &self.source_host) {
                self.links_capped = true;
                return None;
            }
            if self.extra_preferred >= self.lim.max_links {
                self.preferred_skipped = true;
                return None;
            }
        }
        if self.link_bytes + link.len() > self.lim.max_link_bytes {
            if !general || links::looks_like_job_link(&link, &self.source_host) {
                self.preferred_skipped = true;
            } else {
                self.links_capped = true;
            }
            return None;
        }
        if !general {
            self.extra_preferred += 1;
        }
        self.link_bytes += link.len();
        let i = self.links.len();
        self.link_index.insert(link.clone(), i);
        self.links.push(link);
        self.labels.push(None);
        Some(i)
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
