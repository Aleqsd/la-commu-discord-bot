//! The links section appended to the page prompt (`openai_client.build_links_section`, spec §8.4)
//! and the "job-looking link" rule it shares with the extractor's link caps (design 5.3.6).

use crate::bytesearch::{byte_table, find1, find2, find3, in_table};
use crate::pyurl::{BaseJoin, Joined, Prefix};
use crate::{pystr, pyurl};

/// Header of the links section (verbatim, starts and ends with `\n`).
pub const LINKS_SECTION_HEADER: &str = "\nLinks found on the page, each followed by its link text when it has one. For each job, set job_url to the exact link from this list whose text or address shows that it is that specific posting. Never give the same job_url to two different jobs, and never use links to other offers (similar or recommended jobs), social profiles or generic pages: omit job_url if no link clearly matches.\n";
/// Separator between a link and its label.
pub const LINK_LABEL_SEPARATOR: &str = " | link text: ";
/// At most this many links in the section.
pub const MAX_PROMPT_LINKS: usize = 60;
/// Longer links (in code points) are skipped, not cut.
pub const MAX_LINK_CHARS: usize = 200;
/// Size cap of the whole section, header included (code points).
pub const MAX_LINKS_SECTION_CHARS: usize = 9000;
/// A path containing one of these (lowercased) makes a link job-looking.
pub const JOB_LINK_HINTS: [&str; 6] = ["job", "career", "position", "apply", "opening", "vacanc"];

/// `_site_host(url)`: the lowercased hostname without one leading `www.`; `""` on `ValueError`.
pub fn site_host(url: &str) -> String {
    let host = pyurl::hostname_lower(url);
    match host.strip_prefix("www.") {
        Some(rest) => rest.to_string(),
        None => host,
    }
}

/// Whether `path`, lowercased, contains one of [`JOB_LINK_HINTS`]. Python lowercases the whole
/// path first; no non-ASCII character lowercases into these ASCII hints (no hint has a `k`, and
/// `İ` lowercases to `i` + U+0307), so an ASCII case-insensitive search is exact.
pub fn has_job_hint(path: &str) -> bool {
    has_job_hint_bytes(path.as_bytes())
}

/// Bytes that can start a hint (`j`, `c`, `p`, `a`, `o`, `v`, either case).
static HINT_START: [bool; 256] =
    byte_table!(|c| matches!(c | 0x20, b'j' | b'c' | b'p' | b'a' | b'o' | b'v'));

fn has_job_hint_bytes(b: &[u8]) -> bool {
    let rest_is = |i: usize, tail: &[u8]| {
        b.get(i + 1..i + 1 + tail.len())
            .is_some_and(|w| w.eq_ignore_ascii_case(tail))
    };
    b.iter().enumerate().any(|(i, &c)| {
        in_table(&HINT_START, c)
            && match c | 0x20 {
                b'j' => rest_is(i, b"ob"),
                b'c' => rest_is(i, b"areer"),
                b'p' => rest_is(i, b"osition"),
                b'a' => rest_is(i, b"pply"),
                b'o' => rest_is(i, b"pening"),
                b'v' => rest_is(i, b"acanc"),
                _ => false,
            }
    })
}

/// Whether the lowercased path of `url` contains a job hint.
pub fn path_has_job_hint(url: &str) -> bool {
    match pyurl::urlsplit(url, "") {
        Ok(parts) => has_job_hint(&parts.path),
        Err(_) => false,
    }
}

/// `_looks_like_job_link(link, source_host)`: another host than the source (`www.` ignored), or a
/// path that mentions jobs, careers, positions...
pub fn looks_like_job_link(link: &str, source_host: &str) -> bool {
    site_host(link) != source_host || path_has_job_hint(link)
}

/// The site host (lowercase ASCII bytes still to be compared case-insensitively) and the path of
/// a plain link, split the way `urlsplit` does: `http(s)://` with an ASCII netloc and no IPv6
/// brackets, tabs or newlines (`urlsplit` removes those). `None` for any other link.
fn plain_host_and_path(link: &str) -> Option<(&[u8], &[u8])> {
    let b = link.as_bytes();
    let after_scheme = if b
        .get(..7)
        .is_some_and(|p| p.eq_ignore_ascii_case(b"http://"))
    {
        7
    } else if b
        .get(..8)
        .is_some_and(|p| p.eq_ignore_ascii_case(b"https://"))
    {
        8
    } else {
        return None;
    };
    if find3(b'\t', b'\n', b'\r', b).is_some() || find2(b'[', b']', b).is_some() {
        return None;
    }
    split_host_and_path(b, after_scheme)
}

/// The site host and the path of `b`, a link whose `scheme://` ends at `after_scheme` and that
/// has no tab, newline or bracket (see [`plain_host_and_path`]).
fn split_host_and_path(b: &[u8], after_scheme: usize) -> Option<(&[u8], &[u8])> {
    let rest = b.get(after_scheme..)?;
    let netloc_end = find3(b'/', b'?', b'#', rest).unwrap_or(rest.len());
    let netloc = rest.get(..netloc_end)?;
    if !netloc.is_ascii() {
        // A non-ASCII netloc needs urlsplit's NFKC check and Unicode lowercasing.
        return None;
    }
    let host_info = match netloc.iter().rposition(|&c| c == b'@') {
        Some(at) => netloc.get(at + 1..)?,
        None => netloc,
    };
    let host = match find1(b':', host_info) {
        Some(colon) => host_info.get(..colon)?,
        None => host_info,
    };
    let host = match host.get(..4) {
        Some(p) if p.eq_ignore_ascii_case(b"www.") => host.get(4..)?,
        _ => host,
    };
    let tail = rest.get(netloc_end..)?;
    let path = match find2(b'?', b'#', tail) {
        Some(end) => tail.get(..end)?,
        None => tail,
    };
    Some((host, path))
}

/// [`looks_like_job_link`] without allocating for plain links (see `plain_host_and_path`); any
/// other link goes through [`looks_like_job_link`]. `source_host` is a [`site_host`] value.
pub fn looks_like_job_link_fast(link: &str, source_host: &str) -> bool {
    match plain_host_and_path(link) {
        Some((host, path)) => {
            !host.eq_ignore_ascii_case(source_host.as_bytes()) || has_job_hint_bytes(path)
        }
        None => looks_like_job_link(link, source_host),
    }
}

/// `(host differs from the source, the path has a job hint)` for a plain `scheme://netloc[/dir/]`
/// prefix; `None` when the prefix is not plain.
fn prefix_flags(prefix: &str, source_host: &str) -> Option<(bool, bool)> {
    let (host, path) = plain_host_and_path(prefix)?;
    Some((
        !host.eq_ignore_ascii_case(source_host.as_bytes()),
        has_job_hint_bytes(path),
    ))
}

/// The path part of an href slice that follows an origin or a directory prefix.
fn slice_path(slice: &str) -> &[u8] {
    let b = slice.as_bytes();
    match find2(b'?', b'#', b) {
        Some(end) => b.get(..end).unwrap_or(b),
        None => b,
    }
}

/// [`looks_like_job_link`] for the links a [`BaseJoin`] builds, decided from the prefix and the
/// href slice: the base's host is compared once, and only the slice's path is searched.
pub struct JoinedJobRule {
    source_host: String,
    origin: Option<(bool, bool)>,
    dir: Option<(bool, bool)>,
    self_link: bool,
}

impl JoinedJobRule {
    /// `source_host` is a [`site_host`] value.
    pub fn new(join: &BaseJoin, source_host: &str) -> Self {
        JoinedJobRule {
            source_host: source_host.to_string(),
            origin: prefix_flags(join.prefix(Prefix::Origin), source_host),
            dir: prefix_flags(join.prefix(Prefix::Dir), source_host),
            self_link: looks_like_job_link_fast(join.prefix(Prefix::SelfLink), source_host),
        }
    }

    /// `looks_like_job_link(join.into_link(joined), source_host)`.
    pub fn looks_like_job_link(&self, join: &BaseJoin, joined: &Joined<'_>) -> bool {
        // A prefix ending the netloc (origin) or ending with `/` (directory, without query or
        // fragment) keeps the base's host, and no hint can span the `/`.
        let flags = match joined {
            Joined::Parts(Prefix::Origin, _) => self.origin,
            Joined::Parts(Prefix::Dir, _) => self.dir,
            _ => None,
        };
        match (flags, joined) {
            (Some((host_differs, prefix_hint)), Joined::Parts(_, slice)) => {
                host_differs || prefix_hint || has_job_hint_bytes(slice_path(slice))
            }
            (_, Joined::Parts(Prefix::Empty, link)) => {
                // An absolute href that `BaseJoin` keeps as it is: lowercase `http://` or
                // `https://`, an ASCII netloc, and no control character or bracket.
                let b = link.as_bytes();
                let after_scheme = if b.starts_with(b"https://") {
                    Some(8)
                } else if b.starts_with(b"http://") {
                    Some(7)
                } else {
                    None
                };
                match after_scheme.and_then(|a| split_host_and_path(b, a)) {
                    Some((host, path)) => {
                        !host.eq_ignore_ascii_case(self.source_host.as_bytes())
                            || has_job_hint_bytes(path)
                    }
                    None => looks_like_job_link_fast(link, &self.source_host),
                }
            }
            (_, Joined::Parts(Prefix::SelfLink, _)) => self.self_link,
            (_, Joined::Owned(link)) => looks_like_job_link_fast(link, &self.source_host),
            (_, Joined::Parts(prefix, slice)) => {
                let mut link = String::with_capacity(join.prefix(*prefix).len() + slice.len());
                link.push_str(join.prefix(*prefix));
                link.push_str(slice);
                looks_like_job_link_fast(&link, &self.source_host)
            }
        }
    }
}

/// Where a link goes in the links section.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Slot {
    /// Not listed: empty, too long, not http(s) or without a host.
    Skip,
    /// Job-looking: listed first.
    Preferred,
    /// Listed after the job-looking links.
    Other,
}

/// The filters and the job-looking test of `build_links_section` for one stripped link.
fn classify(link: &str, source_host: &str) -> Slot {
    if link.is_empty() || (link.len() > MAX_LINK_CHARS && pystr::char_len(link) > MAX_LINK_CHARS) {
        return Slot::Skip;
    }
    let b = link.as_bytes();
    let http = b
        .get(..7)
        .is_some_and(|p| p.eq_ignore_ascii_case(b"http://"))
        || b.get(..8)
            .is_some_and(|p| p.eq_ignore_ascii_case(b"https://"));
    if !http {
        return Slot::Skip;
    }
    let preferred = match plain_host_and_path(link) {
        Some(([], _)) => return Slot::Skip,
        Some((host, path)) => {
            !host.eq_ignore_ascii_case(source_host.as_bytes()) || has_job_hint_bytes(path)
        }
        None => {
            let host = site_host(link);
            if host.is_empty() {
                return Slot::Skip;
            }
            host != source_host || path_has_job_hint(link)
        }
    };
    if preferred {
        Slot::Preferred
    } else {
        Slot::Other
    }
}

/// The section's lines, with Python's stop rule: the first line that does not fit ends it.
struct SectionWriter {
    out: String,
    lines: usize,
    size: usize,
}

impl SectionWriter {
    fn new() -> Self {
        SectionWriter {
            out: String::new(),
            lines: 0,
            size: pystr::char_len(LINKS_SECTION_HEADER),
        }
    }

    /// Adds `- {link}` (and ` | link text: {label}` for a non-blank label); `false` once full.
    fn push(&mut self, link: &str, label: Option<&str>) -> bool {
        let label = label.map(pystr::collapse_whitespace).unwrap_or_default();
        let mut len = 3 + pystr::char_len(link);
        if !label.is_empty() {
            len += pystr::char_len(LINK_LABEL_SEPARATOR) + pystr::char_len(&label);
        }
        if self.lines >= MAX_PROMPT_LINKS || self.size + len > MAX_LINKS_SECTION_CHARS {
            return false;
        }
        self.out.push_str("- ");
        self.out.push_str(link);
        if !label.is_empty() {
            self.out.push_str(LINK_LABEL_SEPARATOR);
            self.out.push_str(&label);
        }
        self.out.push('\n');
        self.lines += 1;
        self.size += len;
        true
    }

    fn finish(self) -> String {
        if self.lines == 0 {
            return String::new();
        }
        let mut s = String::with_capacity(LINKS_SECTION_HEADER.len() + self.out.len());
        s.push_str(LINKS_SECTION_HEADER);
        s.push_str(&self.out);
        s
    }
}

/// `build_links_section(links, source_url, labels)`: the page's http(s) links, job-looking ones
/// first, each with its label; `""` when no line qualifies.
pub fn build_links_section<'a, I, F>(links: I, source_url: &str, label_of: F) -> String
where
    I: IntoIterator<Item = &'a str>,
    F: Fn(&str) -> Option<&'a str>,
{
    let source_host = site_host(source_url);
    let mut candidates: Vec<(&'a str, Slot)> = Vec::new();
    let mut seen: rustc_hash::FxHashSet<&'a str> = rustc_hash::FxHashSet::default();
    for link in links {
        let link = pystr::strip(link);
        if seen.contains(link) {
            continue;
        }
        let slot = classify(link, &source_host);
        if slot == Slot::Skip {
            continue;
        }
        seen.insert(link);
        candidates.push((link, slot));
    }
    let mut w = SectionWriter::new();
    for want in [Slot::Preferred, Slot::Other] {
        for &(link, slot) in &candidates {
            if slot == want && !w.push(link, label_of(link)) {
                return w.finish();
            }
        }
    }
    w.finish()
}

/// [`build_links_section`] for distinct links with their labels by index (the extractor's
/// output). When no link changes under `strip` (the usual case), the labels are read by index and
/// no deduplication is needed: the same text without the hash map and set.
pub fn build_links_section_indexed<S, L>(
    links: &[S],
    labels: &[Option<L>],
    source_url: &str,
) -> String
where
    S: AsRef<str>,
    L: AsRef<str>,
{
    let label_at = |i: usize| labels.get(i).and_then(|l| l.as_ref()).map(AsRef::as_ref);
    if links
        .iter()
        .any(|l| pystr::strip(l.as_ref()).len() != l.as_ref().len())
    {
        let map: rustc_hash::FxHashMap<&str, &str> = links
            .iter()
            .enumerate()
            .filter_map(|(i, l)| label_at(i).map(|lab| (l.as_ref(), lab)))
            .collect();
        return build_links_section(links.iter().map(AsRef::as_ref), source_url, |l| {
            map.get(l).copied()
        });
    }
    let source_host = site_host(source_url);
    let slots: Vec<Slot> = links
        .iter()
        .map(|l| classify(l.as_ref(), &source_host))
        .collect();
    let mut w = SectionWriter::new();
    for want in [Slot::Preferred, Slot::Other] {
        for (i, (link, &slot)) in links.iter().zip(&slots).enumerate() {
            if slot == want && !w.push(link.as_ref(), label_at(i)) {
                return w.finish();
            }
        }
    }
    w.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probed_example_from_the_spec() {
        let links = [
            "https://jobs.lever.co/studio/42",
            "https://studio.example.com/about",
        ];
        let out = build_links_section(links, "https://studio.example.com/careers", |l| {
            (l == "https://jobs.lever.co/studio/42").then_some("Senior Game Designer")
        });
        assert_eq!(
            out,
            format!(
                "{LINKS_SECTION_HEADER}- https://jobs.lever.co/studio/42 | link text: Senior Game Designer\n- https://studio.example.com/about\n"
            )
        );
    }

    #[test]
    fn site_host_and_hints() {
        assert_eq!(site_host("https://WWW.Example.com:443/x"), "example.com");
        assert_eq!(site_host("https://[::1/x"), "");
        assert!(!looks_like_job_link(
            "https://studio.example.com/x?job=1",
            "studio.example.com"
        ));
        assert!(looks_like_job_link(
            "https://studio.example.com/Careers/1",
            "studio.example.com"
        ));
        assert!(looks_like_job_link(
            "https://www.other.com/",
            "studio.example.com"
        ));
        assert!(!looks_like_job_link(
            "https://www.studio.example.com/",
            "studio.example.com"
        ));
    }
}
