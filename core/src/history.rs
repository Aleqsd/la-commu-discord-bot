//! Duplicate keys (`bot/history.py`, spec §11): `normalize_url`, `legacy_normalize_url`,
//! `_normalize_text`, `build_job_key` and `build_legacy_key`, byte for byte. These use the Python
//! `urllib.parse` port (`core::pyurl`), never the WHATWG `url` crate (spec §11.1).

use crate::jobs::JobPosting;
use crate::{pystr, pyurl};

fn is_tracking_param(name: &str) -> bool {
    let lowered = pystr::lower(name);
    matches!(
        lowered.as_str(),
        "trackingid" | "refid" | "fbclid" | "gclid"
    ) || lowered.starts_with("utm_")
}

/// `legacy_normalize_url(url)`: `strip().lower()`, cut at the first `#`, trailing `/` removed.
pub fn legacy_normalize_url(url: &str) -> String {
    let lowered = pystr::lower(pystr::strip(url));
    let head = lowered.split('#').next().unwrap_or("");
    head.trim_end_matches('/').to_string()
}

/// `normalize_url(url)`: the canonical form of a URL for duplicate detection.
pub fn normalize_url(url: &str) -> String {
    let raw = pystr::strip(url);
    if raw.is_empty() {
        return String::new();
    }
    let parts = match pyurl::urlsplit(raw, "") {
        Ok(p) => p,
        Err(_) => return legacy_normalize_url(raw),
    };
    let port = match parts.port() {
        Ok(p) => p,
        Err(_) => return legacy_normalize_url(raw),
    };
    let scheme = pystr::lower(&parts.scheme);
    let host = parts
        .hostname()
        .map(|h| pystr::lower(&h))
        .unwrap_or_default();
    if scheme.is_empty() || host.is_empty() {
        return legacy_normalize_url(raw);
    }
    let scheme = if scheme == "http" {
        "https".to_string()
    } else {
        scheme
    };
    let host = host.strip_prefix("www.").unwrap_or(&host);
    let host = if host.contains(':') {
        format!("[{host}]")
    } else {
        host.to_string()
    };
    let netloc = match port {
        None | Some(80) | Some(443) => host,
        Some(p) => format!("{host}:{p}"),
    };
    let path = parts.path.trim_end_matches('/');
    let mut pairs: Vec<(String, String)> = pyurl::parse_qsl(&parts.query, true)
        .into_iter()
        .filter(|(k, _)| !is_tracking_param(k))
        .collect();
    // Python sorts the (key, value) tuples by code point; UTF-8 byte order is the same.
    pairs.sort();
    let query = pyurl::urlencode(pairs.iter().map(|(k, v)| (k.as_str(), v.as_str())));
    let mut out = format!("{scheme}://{netloc}{path}");
    if !query.is_empty() {
        out.push('?');
        out.push_str(&query);
    }
    out
}

/// `_normalize_text(value)`: whitespace runs collapsed, then full case folding.
pub fn normalize_text(value: &str) -> String {
    pystr::casefold(&pystr::collapse_whitespace(value))
}

/// `build_job_key(job)`: the normalized URL alone, or `url|company|title` for shared-link jobs
/// (and for jobs without a URL); `""` when all three parts are empty.
pub fn build_job_key(job: &JobPosting) -> String {
    let url = normalize_url(&job.job_url);
    if !url.is_empty() && !job.shared_link {
        return url;
    }
    let company = normalize_text(&job.company_name);
    let title = normalize_text(&job.job_title);
    if url.is_empty() && company.is_empty() && title.is_empty() {
        return String::new();
    }
    format!("{url}|{company}|{title}")
}

/// `build_legacy_key(job)`: the URL-only key of the original format; `""` for shared-link jobs.
pub fn build_legacy_key(job: &JobPosting) -> String {
    if job.shared_link {
        return String::new();
    }
    legacy_normalize_url(&job.job_url)
}

/// The keys `is_posted` checks: the new key first, then the legacy key, without empty ones.
/// The first key, when present, is the one `mark_posted` writes (TEST-HIS-11).
pub fn lookup_keys(job: &JobPosting) -> Vec<String> {
    let mut keys = Vec::with_capacity(2);
    let key = build_job_key(job);
    if !key.is_empty() {
        keys.push(key);
    }
    let legacy = build_legacy_key(job);
    if !legacy.is_empty() && !keys.contains(&legacy) {
        keys.push(legacy);
    }
    keys
}

/// `PostHistory._read_entries` line semantics: split on `\r\n`, `\r` or `\n`, Python-strip each
/// line, skip blank lines.
pub fn history_lines(text: &str) -> impl Iterator<Item = &str> {
    text.split(['\n', '\r'])
        .map(pystr::strip)
        .filter(|l| !l.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn his_01_and_02() {
        assert_eq!(
            normalize_url("HTTP://WWW.Example.COM/Jobs/42/?utm_source=x&b=2&a=1&trackingId=abc&refId=r&fbclid=f&gclid=g#apply"),
            "https://example.com/Jobs/42?a=1&b=2"
        );
        assert_eq!(normalize_url(""), "");
        assert_eq!(
            normalize_url("https://www.linkedin.com/jobs/view/123/?trackingId=abc%3D%3D&refId=xyz"),
            "https://linkedin.com/jobs/view/123"
        );
        assert_eq!(
            normalize_url("http://linkedin.com/jobs/view/123"),
            "https://linkedin.com/jobs/view/123"
        );
        assert_eq!(
            normalize_url("https://example.com:99999/x"),
            "https://example.com:99999/x"
        );
        assert_eq!(normalize_url("mailto:x@y.com"), "mailto:x@y.com");
    }

    #[test]
    fn history_lines_follow_python() {
        let lines: Vec<&str> = history_lines("a\r\n\r\n b \rc\n\n  \nd").collect();
        assert_eq!(lines, ["a", "b", "c", "d"]);
    }
}
