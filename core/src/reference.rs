//! Reference parsing (`bot/utils.py`, spec §6.1-6.2): the URLs in a `/jobbot` reference, the
//! `image:` markers, the per-request URL cap and the processing plan (pages, then images).
//!
//! The regexes are hand-written matchers with Python semantics:
//! - `URL_REGEX = https?://[^\s<>]+` and `IMAGE_REF_REGEX = image\s*:\s*(https?://[^\s<>]+)`,
//!   both `re.IGNORECASE`, `\s` being Python whitespace;
//! - matches are non-overlapping, left to right, then de-duplicated by exact string.
//!
//! ASCII case-insensitivity only: Python's `re.I` also folds `ſ`, `K` and `İ` (design 8.4.12).

use crate::pystr;

/// STR-04, the note added when a reference has more URLs than the cap.
pub fn url_cap_note(max_urls: usize, ignored: usize) -> String {
    format!("Only the first {max_urls} URLs were processed; {ignored} extra URL(s) were ignored.")
}

/// Byte length of `https?://[^\s<>]+` matched at `i` (ASCII case-insensitive), or 0.
fn match_url_at(text: &str, i: usize) -> usize {
    let b = text.as_bytes();
    let Some(rest) = b.get(i..) else { return 0 };
    if !rest
        .get(..4)
        .is_some_and(|p| p.eq_ignore_ascii_case(b"http"))
    {
        return 0;
    }
    // Greedy `s?`, then `://`; backtrack to no `s` when `://` does not follow.
    let with_s = rest.get(4).is_some_and(|c| c.eq_ignore_ascii_case(&b's'))
        && rest.get(5..8) == Some(b"://");
    let head = if with_s {
        8
    } else if rest.get(4..7) == Some(b"://") {
        7
    } else {
        return 0;
    };
    let mut j = i + head;
    while j < b.len() {
        let c = b.get(j).copied().unwrap_or(0);
        if c == b'<' || c == b'>' {
            break;
        }
        let ws = pystr::utf8_space_len(b, j);
        if ws > 0 {
            break;
        }
        j += 1;
    }
    if j == i + head {
        0
    } else {
        j - i
    }
}

fn dedup_in_order(items: Vec<String>) -> Vec<String> {
    let mut seen = rustc_hash::FxHashSet::default();
    items
        .into_iter()
        .filter(|s| seen.insert(s.clone()))
        .collect()
}

fn is_char_boundary_start(text: &str, i: usize) -> bool {
    text.is_char_boundary(i)
}

/// `extract_urls(text)`: every `https?://[^\s<>]+` match, exact-string de-duplicated in order.
pub fn extract_urls(text: &str) -> Vec<String> {
    let b = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        if is_char_boundary_start(text, i) {
            let n = match_url_at(text, i);
            if n > 0 {
                out.push(text.get(i..i + n).unwrap_or("").to_string());
                i += n;
                continue;
            }
        }
        i += 1;
    }
    dedup_in_order(out)
}

/// `extract_image_urls(text)`: the URL after every `image\s*:\s*` marker, de-duplicated in order.
pub fn extract_image_urls(text: &str) -> Vec<String> {
    let b = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        if is_char_boundary_start(text, i)
            && b.get(i..i + 5)
                .is_some_and(|p| p.eq_ignore_ascii_case(b"image"))
        {
            let mut j = i + 5;
            loop {
                let ws = pystr::utf8_space_len(b, j);
                if ws == 0 {
                    break;
                }
                j += ws;
            }
            if b.get(j) == Some(&b':') {
                j += 1;
                loop {
                    let ws = pystr::utf8_space_len(b, j);
                    if ws == 0 {
                        break;
                    }
                    j += ws;
                }
                let n = match_url_at(text, j);
                if n > 0 {
                    out.push(text.get(j..j + n).unwrap_or("").to_string());
                    i = j + n;
                    continue;
                }
            }
        }
        i += 1;
    }
    dedup_in_order(out)
}

/// Kind of a planned source.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceKind {
    Page,
    Image,
}

impl SourceKind {
    pub fn as_str(self) -> &'static str {
        match self {
            SourceKind::Page => "page",
            SourceKind::Image => "image",
        }
    }
}

/// One URL to process, in processing order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedSource {
    /// Processing order: all pages, then all images (spec §6.2).
    pub idx: u32,
    pub url: String,
    pub kind: SourceKind,
    /// Lowercased WHATWG host of a page URL (the raw URL when it does not parse); `""` for images.
    pub host_key: String,
}

/// The URL cap that applied to a reference.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UrlCap {
    pub max_urls: usize,
    pub ignored: usize,
}

impl UrlCap {
    /// STR-04.
    pub fn note(&self) -> String {
        url_cap_note(self.max_urls, self.ignored)
    }
}

/// The admission plan of one `post` or `preview` reference.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    pub sources: Vec<PlannedSource>,
    pub cap: Option<UrlCap>,
}

impl Plan {
    /// Issues known before any source runs (STR-04 when the cap applied).
    pub fn pre_issues(&self) -> Vec<String> {
        self.cap.iter().map(UrlCap::note).collect()
    }
}

/// `host_key` of a page URL (design 2.4).
pub fn host_key(url: &str) -> String {
    match url::Url::parse(url) {
        Ok(u) => match u.host_str() {
            Some(h) if !h.is_empty() => h.to_lowercase(),
            _ => url.to_string(),
        },
        Err(_) => url.to_string(),
    }
}

/// `_collect_jobs` planning (spec §6.2): image URLs win over the same plain URL, the cap keeps the
/// first `max_urls` URLs in text order, then pages come before images.
pub fn plan(reference: &str, max_urls: usize) -> Plan {
    let text = pystr::strip(reference);
    let image_urls = extract_image_urls(text);
    let mut all = extract_urls(text);
    all.extend(image_urls.iter().cloned());
    let mut all = dedup_in_order(all);
    let mut cap = None;
    if all.len() > max_urls {
        cap = Some(UrlCap {
            max_urls,
            ignored: all.len() - max_urls,
        });
        all.truncate(max_urls);
    }
    let kept: rustc_hash::FxHashSet<&str> = all.iter().map(String::as_str).collect();
    let images: Vec<&String> = image_urls
        .iter()
        .filter(|u| kept.contains(u.as_str()))
        .collect();
    let image_set: rustc_hash::FxHashSet<&str> = images.iter().map(|s| s.as_str()).collect();
    let mut sources = Vec::new();
    for url in all.iter().filter(|u| !image_set.contains(u.as_str())) {
        let idx = u32::try_from(sources.len()).unwrap_or(u32::MAX);
        sources.push(PlannedSource {
            idx,
            url: url.clone(),
            kind: SourceKind::Page,
            host_key: host_key(url),
        });
    }
    for url in images {
        let idx = u32::try_from(sources.len()).unwrap_or(u32::MAX);
        sources.push(PlannedSource {
            idx,
            url: url.clone(),
            kind: SourceKind::Image,
            host_key: String::new(),
        });
    }
    Plan { sources, cap }
}

/// The logged summary of a reference: `reference.strip().splitlines()[0][:200]`, or `""` for a
/// blank reference (Python raised `IndexError` there, Q1).
pub fn summary_line(reference: &str) -> String {
    let stripped = pystr::strip(reference);
    match pystr::splitlines(stripped).next() {
        Some(line) => pystr::prefix_chars(line, 200).to_string(),
        None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utl_01_and_02() {
        assert_eq!(
            extract_urls("Visit https://jobs.example.com and http://careers.example.org today!"),
            ["https://jobs.example.com", "http://careers.example.org"]
        );
        assert_eq!(
            extract_image_urls(
                "image: https://cdn.example.com/offer.png and IMAGE: https://foo.bar/poster.jpg"
            ),
            [
                "https://cdn.example.com/offer.png",
                "https://foo.bar/poster.jpg"
            ]
        );
    }

    #[test]
    fn plan_orders_pages_before_images_and_caps() {
        let p = plan(
            "image: https://c.com/p.png https://a.com/1 https://c.com/p.png https://b.com/2",
            20,
        );
        let urls: Vec<_> = p.sources.iter().map(|s| (s.url.as_str(), s.kind)).collect();
        assert_eq!(
            urls,
            [
                ("https://a.com/1", SourceKind::Page),
                ("https://b.com/2", SourceKind::Page),
                ("https://c.com/p.png", SourceKind::Image)
            ]
        );
        let p = plan(
            "image: https://c.com/1.png https://a.com/1 https://a.com/2",
            2,
        );
        assert_eq!(
            p.pre_issues(),
            ["Only the first 2 URLs were processed; 1 extra URL(s) were ignored."]
        );
        assert_eq!(p.sources.len(), 2);
        assert_eq!(p.sources[0].host_key, "a.com");
        assert_eq!(p.sources[1].kind, SourceKind::Image);
    }

    #[test]
    fn summary_line_is_python_semantics() {
        assert_eq!(
            summary_line("  \n  https://a.com/x\r\nmore"),
            "https://a.com/x"
        );
        assert_eq!(summary_line("   "), "");
        assert_eq!(pystr::char_len(&summary_line(&"é".repeat(300))), 200);
    }
}
