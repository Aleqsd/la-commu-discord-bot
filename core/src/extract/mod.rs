//! Page text and link extraction (design 5.2-5.4, spec §7.5-7.7): one pass over the page bytes
//! that reproduces `scraping._extract_page`, i.e. CPython 3.13.2 `html.parser` driving the
//! bs4 4.13.5 tree builder, the subtree removals, `get_text("\n")` with line cleaning, and the
//! anchor links and labels, under the caps of design 5.4.
//!
//! - [`charset`]: label resolution and decoding (Python codecs).
//! - `tokenizer`: the `html.parser` state machine (`goahead` with its `feed`/`close` passes).
//! - `tree`: bs4's open-element stack, removals, text nodes, anchors and caps.
//! - [`entities`]: character references (bs4 in text, `html.unescape` in attributes).
//! - [`synthetic`]: generated pages for the warm-up, the benchmarks and the edge probes.

pub mod charset;
#[rustfmt::skip]
mod charsets_table;
pub mod entities;
#[rustfmt::skip]
mod entities_table;
pub mod synthetic;
mod table;
mod tokenizer;
mod tree;

use crate::bytesearch::find_control_or_non_ascii;
use crate::{links, pystr, pyurl};
use charset::Kind;

/// Extraction caps (design 5.4). The text cap is exact (it equals `MAX_PROMPT_CHARS`); the others
/// bound CPU and memory and add the STR-N10 note when they cut something that matters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// Cleaned text kept, in code points (the prompt uses `content[:30000]`).
    pub max_text_chars: usize,
    /// Start and end tags outside dropped subtrees (`EXTRACT_MAX_TAGS`).
    pub max_kept_tags: usize,
    /// All start and end tags, dropped subtrees included (`EXTRACT_MAX_SCANNED_TAGS`).
    pub max_scanned_tags: usize,
    /// Links kept in page order; after that, only job-looking links, up to as many again
    /// (`EXTRACT_MAX_LINKS`).
    pub max_links: usize,
    /// Distinct hrefs resolved (`EXTRACT_MAX_HREFS`).
    pub max_hrefs: usize,
    /// Longer links (code points) are skipped.
    pub max_link_chars: usize,
    /// Total bytes of the links kept.
    pub max_link_bytes: usize,
    /// Open elements; deeper markup stops the scan.
    pub max_depth: usize,
}

impl Limits {
    /// The production values.
    pub const DEFAULT: Limits = Limits {
        max_text_chars: MAX_PROMPT_CHARS,
        max_kept_tags: 25_000,
        max_scanned_tags: 60_000,
        max_links: 500,
        max_hrefs: 1_500,
        max_link_chars: 2_048,
        max_link_bytes: 256 * 1024,
        max_depth: 65_536,
    };

    /// The caps after crashed fetch deliveries (F4 step 2): halved after 1, quartered after 2 or
    /// more. The text cap never changes.
    pub fn degraded(self, level: u8) -> Limits {
        let div = match level {
            0 => 1,
            1 => 2,
            _ => 4,
        };
        Limits {
            max_kept_tags: (self.max_kept_tags / div).max(1),
            max_scanned_tags: (self.max_scanned_tags / div).max(1),
            max_links: self.max_links / div,
            max_hrefs: self.max_hrefs / div,
            ..self
        }
    }
}

impl Default for Limits {
    fn default() -> Self {
        Limits::DEFAULT
    }
}

/// `MAX_PROMPT_CHARS`: the page text sent to OpenAI is `content[:30000]`.
pub const MAX_PROMPT_CHARS: usize = 30_000;
/// `MAX_LINK_LABEL_CHARS`.
pub const MAX_LINK_LABEL_CHARS: usize = 80;

/// Why the scan stopped before the end of the page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stop {
    /// `max_kept_tags` reached.
    KeptTags,
    /// `max_scanned_tags` reached.
    ScannedTags,
    /// `max_depth` open elements.
    Depth,
}

impl Stop {
    pub fn as_str(self) -> &'static str {
        match self {
            Stop::KeptTags => "kept_tags",
            Stop::ScannedTags => "scanned_tags",
            Stop::Depth => "depth",
        }
    }
}

/// One fetched page.
#[derive(Debug, Clone, Copy)]
pub struct PageInput<'a> {
    /// The body, possibly truncated at `MAX_SCRAPE_BYTES`.
    pub body: &'a [u8],
    /// The media type (`text/html`, `application/xhtml+xml` or `text/plain`).
    pub media_type: &'a str,
    /// The `charset` parameter of `Content-Type`, if any.
    pub charset: Option<&'a str>,
    /// The URL after redirects: the base for links and for the LinkedIn rule.
    pub final_url: &'a str,
    /// The original reference URL: the host for the job-looking link rule.
    pub source_url: &'a str,
}

/// The extraction result.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Extracted {
    /// Cleaned text (lines stripped, blank lines dropped), at most `max_text_chars` code points.
    pub text: String,
    /// Code points in `text`.
    pub text_chars: usize,
    /// The text cap cut the text.
    pub text_truncated: bool,
    /// Absolute http(s) links without fragments, in page order, de-duplicated.
    pub links: Vec<String>,
    /// The label of each link (same index), when an anchor gave one.
    pub labels: Vec<Option<String>>,
    /// Tags outside dropped subtrees.
    pub kept_tags: usize,
    /// All tags seen.
    pub scanned_tags: usize,
    /// Set when a tag or depth cap stopped the scan.
    pub stop: Option<Stop>,
    /// Byte offset where the scan stopped (the input length otherwise).
    pub stop_offset: usize,
    /// Bytes scanned (the decoded buffer for codecs decoded up front).
    pub input_len: usize,
    /// A link was skipped by a link cap.
    pub links_capped: bool,
    /// A job-looking link was skipped by a link cap.
    pub preferred_skipped: bool,
    /// `max_hrefs` was reached: later hrefs were not resolved.
    pub hrefs_capped: bool,
    /// Python codec module used to decode the body.
    pub codec: &'static str,
}

impl Extracted {
    /// Whether the user gets STR-N10 (design 5.4): a tag or depth cap stopped the scan, a
    /// job-looking link was dropped, or hrefs stopped being resolved.
    pub fn needs_cap_note(&self) -> bool {
        self.stop.is_some() || self.preferred_skipped || self.hrefs_capped
    }

    /// The WARNING lines for the caps that applied (design 9.7), for the page at `url`.
    pub fn cap_warnings(&self, url: &str) -> Vec<String> {
        let mut out = Vec::new();
        if let Some(stop) = self.stop {
            let n = match stop {
                Stop::KeptTags => self.kept_tags,
                Stop::ScannedTags | Stop::Depth => self.scanned_tags,
            };
            out.push(format!(
                "✂️ Stopped parsing {url} after {n} tags at byte {} of {}",
                self.stop_offset, self.input_len
            ));
        }
        if self.links_capped || self.preferred_skipped || self.hrefs_capped {
            out.push(format!("🔗 Kept {} links from {url}", self.links.len()));
        }
        out
    }

    /// The label of `link`, if any.
    pub fn label(&self, link: &str) -> Option<&str> {
        self.links
            .iter()
            .position(|l| l == link)
            .and_then(|i| self.labels.get(i))
            .and_then(|l| l.as_deref())
    }

    /// The prompt's links section (spec §8.4) for this page, with `source_url` the original URL.
    pub fn links_section(&self, source_url: &str) -> String {
        links::build_links_section_indexed(&self.links, &self.labels, source_url)
    }

    /// The links that start with `https://` in any case (the only ones `resolve_page_job_url`
    /// can accept: a link joined against an `http` base keeps an upper-case `HTTPS://`).
    pub fn https_links(&self) -> Vec<&str> {
        self.links
            .iter()
            .map(String::as_str)
            .filter(|l| crate::jobs::is_https_link(l))
            .collect()
    }
}

/// STR-N10, the note for a page that the caps cut (design 8.2).
pub fn cap_note(url: &str) -> String {
    crate::messages::partial_page(url)
}

/// Whether `url`'s host is `linkedin.com` or a subdomain (`_site_noise_selectors`).
pub fn is_linkedin(url: &str) -> bool {
    let host = pyurl::hostname_lower(url);
    host == "linkedin.com" || host.ends_with(".linkedin.com")
}

/// `_extract_page(body, media_type, charset, final_url)` under `limits`.
pub fn extract(input: &PageInput<'_>, limits: &Limits) -> Extracted {
    let codec = charset::codec_for(input.charset);
    if input.media_type == "text/plain" {
        let text = charset::decode(input.body, codec);
        let mut out = Extracted {
            codec: codec.name,
            input_len: input.body.len(),
            ..Extracted::default()
        };
        let mut sink = TextSink::new(limits.max_text_chars);
        sink.push_node(&text);
        out.stop_offset = input.body.len();
        sink.finish(&mut out);
        return out;
    }
    let mut out = match codec.kind {
        Kind::Utf8 | Kind::Fallback => tree::scan_utf8(input.body, input, limits),
        Kind::Utf8Sig => tree::scan_utf8(
            input
                .body
                .strip_prefix(b"\xEF\xBB\xBF")
                .unwrap_or(input.body),
            input,
            limits,
        ),
        Kind::SingleByte { table, ascii: true } => match charset::single_byte_table(table) {
            Some(t) => {
                // An indirect call: wasm-opt inlines any function that has a single caller, and V8
                // compiles a function whole on its first call, so an inlined second scanner would
                // be compiled by every isolate's first (UTF-8) extraction.
                let scan: tree::ScanSingleByte = std::hint::black_box(tree::scan_single_byte);
                scan(input.body, t, input, limits)
            }
            None => tree::scan_utf8(input.body, input, limits),
        },
        _ => {
            let decoded = charset::decode(input.body, codec);
            tree::scan_utf8(decoded.as_bytes(), input, limits)
        }
    };
    out.codec = codec.name;
    out
}

/// Accumulates cleaned text: each node is split at `splitlines` boundaries, each line is stripped,
/// blank lines are dropped, lines are joined with `\n`, and the result is cut at the cap.
pub(crate) struct TextSink {
    text: String,
    chars: usize,
    cap: usize,
    full: bool,
    truncated: bool,
}

impl TextSink {
    pub(crate) fn new(cap: usize) -> Self {
        TextSink {
            text: String::new(),
            chars: 0,
            cap,
            full: cap == 0,
            truncated: false,
        }
    }

    /// Whether another node can still change the result (text, or the truncation flag).
    #[inline]
    pub(crate) fn wants_more(&self) -> bool {
        !(self.full && self.truncated)
    }

    /// Adds one text node.
    pub(crate) fn push_node(&mut self, s: &str) {
        if self.full {
            if !self.truncated && !pystr::strip(s).is_empty() {
                self.truncated = true;
            }
            return;
        }
        let bytes = s.as_bytes();
        let mut start = 0;
        let mut i = 0;
        // Line breaks are control characters or start with a byte above 0x7F.
        while let Some(off) = bytes.get(i..).and_then(find_control_or_non_ascii) {
            i += off;
            let lb = pystr::utf8_line_break_len(bytes, i);
            if lb == 0 {
                i += 1;
                continue;
            }
            self.push_line(s.get(start..i).unwrap_or(""));
            if self.full && self.truncated {
                return;
            }
            i += lb;
            start = i;
        }
        self.push_line(s.get(start..).unwrap_or(""));
    }

    fn push_line(&mut self, line: &str) {
        let t = pystr::strip(line);
        if t.is_empty() {
            return;
        }
        if self.full {
            self.truncated = true;
            return;
        }
        let sep = usize::from(!self.text.is_empty());
        let len = pystr::char_len(t);
        if self.chars + sep + len <= self.cap {
            if sep == 1 {
                self.text.push('\n');
            }
            self.text.push_str(t);
            self.chars += sep + len;
            if self.chars == self.cap {
                // Python cuts `content[:cap]`: whatever comes next is beyond the cap.
                self.full = true;
            }
            return;
        }
        let room = self.cap - self.chars;
        if room >= sep {
            if sep == 1 {
                self.text.push('\n');
            }
            self.text.push_str(pystr::prefix_chars(t, room - sep));
        }
        self.chars = self.cap;
        self.full = true;
        self.truncated = true;
    }

    pub(crate) fn finish(self, out: &mut Extracted) {
        out.text_chars = pystr::char_len(&self.text);
        out.text = self.text;
        out.text_truncated = self.truncated;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn html(body: &str, base: &str) -> Extracted {
        extract(
            &PageInput {
                body: body.as_bytes(),
                media_type: "text/html",
                charset: None,
                final_url: base,
                source_url: base,
            },
            &Limits::DEFAULT,
        )
    }

    #[test]
    fn plain_text_lines() {
        let e = extract(
            &PageInput {
                body: "  Gameplay Programmer \n\n Lyon ".as_bytes(),
                media_type: "text/plain",
                charset: None,
                final_url: "https://x.com",
                source_url: "https://x.com",
            },
            &Limits::DEFAULT,
        );
        assert_eq!(e.text, "Gameplay Programmer\nLyon");
        assert!(e.links.is_empty());
    }

    #[test]
    fn text_cap_is_python_slice() {
        let mut s = TextSink::new(5);
        s.push_node("abc\ndefg");
        let mut out = Extracted::default();
        s.finish(&mut out);
        assert_eq!(out.text, "abc\nd");
        let mut s = TextSink::new(4);
        s.push_node("abc\ndefg");
        let mut out = Extracted::default();
        s.finish(&mut out);
        assert_eq!(out.text, "abc\n");
    }

    #[test]
    fn edge_golden_cases() {
        assert_eq!(
            html(
                "<div><header>H</ header><p>kept?</p></div>",
                "https://x.com/"
            )
            .text,
            "kept?"
        );
        assert_eq!(
            html("<script>x</ script>y</script><p>t</p>", "https://x.com/").text,
            "y\nt"
        );
        assert_eq!(
            html("<p>Job text</p><div class=\"x", "https://x.com/").text,
            "Job text\n<div class=\"x"
        );
    }

    #[test]
    fn degraded_limits() {
        let l = Limits::DEFAULT.degraded(1);
        assert_eq!(l.max_kept_tags, 12_500);
        assert_eq!(l.max_text_chars, MAX_PROMPT_CHARS);
        assert_eq!(Limits::DEFAULT.degraded(5).max_hrefs, 375);
    }
}
