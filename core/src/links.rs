//! The links section appended to the page prompt (`openai_client.build_links_section`, spec §8.4)
//! and the "job-looking link" rule it shares with the extractor's link caps (design 5.3.6).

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

/// Whether `haystack` contains `needle` (ASCII), ignoring ASCII case. Python lowercases the
/// whole path first; no non-ASCII character lowercases into these ASCII hints (no hint has a
/// `k`, and `İ` lowercases to `i` + U+0307), so this is exact.
fn contains_ascii_ci(haystack: &str, needle: &str) -> bool {
    let h = haystack.as_bytes();
    let n = needle.as_bytes();
    if n.is_empty() {
        return true;
    }
    h.windows(n.len()).any(|w| w.eq_ignore_ascii_case(n))
}

/// Whether the lowercased path of `url` contains a job hint.
pub fn path_has_job_hint(url: &str) -> bool {
    match pyurl::urlsplit(url, "") {
        Ok(parts) => JOB_LINK_HINTS
            .iter()
            .any(|hint| contains_ascii_ci(&parts.path, hint)),
        Err(_) => false,
    }
}

/// `_looks_like_job_link(link, source_host)`: another host than the source (`www.` ignored), or a
/// path that mentions jobs, careers, positions...
pub fn looks_like_job_link(link: &str, source_host: &str) -> bool {
    site_host(link) != source_host || path_has_job_hint(link)
}

/// `build_links_section(links, source_url, labels)`: the page's http(s) links, job-looking ones
/// first, each with its label; `""` when no line qualifies.
pub fn build_links_section<'a, I, F>(links: I, source_url: &str, label_of: F) -> String
where
    I: IntoIterator<Item = &'a str>,
    F: Fn(&str) -> Option<&'a str>,
{
    let source_host = site_host(source_url);
    let mut candidates: Vec<&'a str> = Vec::new();
    let mut seen: rustc_hash::FxHashSet<&'a str> = rustc_hash::FxHashSet::default();
    for link in links {
        let link = pystr::strip(link);
        if link.is_empty() || seen.contains(link) || pystr::char_len(link) > MAX_LINK_CHARS {
            continue;
        }
        let b = link.as_bytes();
        let http = b
            .get(..7)
            .is_some_and(|p| p.eq_ignore_ascii_case(b"http://"))
            || b.get(..8)
                .is_some_and(|p| p.eq_ignore_ascii_case(b"https://"));
        if !http || site_host(link).is_empty() {
            continue;
        }
        seen.insert(link);
        candidates.push(link);
    }
    let preferred: Vec<bool> = candidates
        .iter()
        .map(|l| looks_like_job_link(l, &source_host))
        .collect();
    let ordered = candidates
        .iter()
        .zip(&preferred)
        .filter(|(_, &p)| p)
        .chain(candidates.iter().zip(&preferred).filter(|(_, &p)| !p))
        .map(|(l, _)| *l);

    let mut out = String::new();
    let mut lines = 0usize;
    let mut size = pystr::char_len(LINKS_SECTION_HEADER);
    for link in ordered {
        let label = label_of(link)
            .map(pystr::collapse_whitespace)
            .unwrap_or_default();
        let line = if label.is_empty() {
            format!("- {link}\n")
        } else {
            format!("- {link}{LINK_LABEL_SEPARATOR}{label}\n")
        };
        let len = pystr::char_len(&line);
        if lines >= MAX_PROMPT_LINKS || size + len > MAX_LINKS_SECTION_CHARS {
            break;
        }
        out.push_str(&line);
        lines += 1;
        size += len;
    }
    if lines == 0 {
        return String::new();
    }
    out.insert_str(0, LINKS_SECTION_HEADER);
    out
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
