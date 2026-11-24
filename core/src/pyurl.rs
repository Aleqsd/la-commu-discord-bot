//! Port of CPython 3.13 `urllib.parse`: `urlsplit`, `urlparse`, `urlunsplit`, `urlunparse`,
//! `urljoin`, `urldefrag`, `hostname`, `port`, `parse_qsl`, `unquote`, `quote_plus` and `urlencode`.
//!
//! Python raises `ValueError` for some inputs; here that is `Err(UrlError)` with Python's message.
//! These functions follow Python, not WHATWG: history keys and page links must match the
//! Python bot byte for byte (spec §7.6, §11.1). [`BaseJoin`] adds exact fast paths for the
//! common href shapes, checked against the full port by a differential test.

use std::borrow::Cow;
use std::fmt;

use crate::bytesearch::{byte_table, find1, find3, in_table};
use crate::pystr;
use crate::unicode_tables::NFKC_NETLOC;

const USES_RELATIVE: &[&str] = &[
    "", "ftp", "http", "gopher", "nntp", "imap", "wais", "file", "https", "shttp", "mms",
    "prospero", "rtsp", "rtsps", "rtspu", "sftp", "svn", "svn+ssh", "ws", "wss",
];
const USES_NETLOC: &[&str] = &[
    "",
    "ftp",
    "http",
    "gopher",
    "nntp",
    "telnet",
    "imap",
    "wais",
    "file",
    "mms",
    "https",
    "shttp",
    "snews",
    "prospero",
    "rtsp",
    "rtsps",
    "rtspu",
    "rsync",
    "svn",
    "svn+ssh",
    "sftp",
    "nfs",
    "git",
    "git+ssh",
    "ws",
    "wss",
    "itms-services",
];
const USES_PARAMS: &[&str] = &[
    "", "ftp", "hdl", "prospero", "http", "imap", "https", "shttp", "rtsp", "rtsps", "rtspu",
    "sip", "sips", "mms", "sftp", "tel",
];

/// Python's `ValueError` from `urllib.parse` (or `ipaddress`), with its message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UrlError(pub String);

impl fmt::Display for UrlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for UrlError {}

fn err<T>(msg: impl Into<String>) -> Result<T, UrlError> {
    Err(UrlError(msg.into()))
}

/// `urlsplit` result.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SplitResult {
    pub scheme: String,
    pub netloc: String,
    pub path: String,
    pub query: String,
    pub fragment: String,
}

/// `urlparse` result.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParseResult {
    pub scheme: String,
    pub netloc: String,
    pub path: String,
    pub params: String,
    pub query: String,
    pub fragment: String,
}

fn is_scheme_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'+' || b == b'-' || b == b'.'
}

/// `str.partition(sep)`: `(head, true, tail)` when found, `(s, false, "")` otherwise.
fn partition(s: &str, sep: char) -> (&str, bool, &str) {
    match s.split_once(sep) {
        Some((a, b)) => (a, true, b),
        None => (s, false, ""),
    }
}

/// `str.rpartition(sep)`.
fn rpartition(s: &str, sep: char) -> (&str, bool, &str) {
    match s.rsplit_once(sep) {
        Some((a, b)) => (a, true, b),
        None => ("", false, s),
    }
}

fn remove_tab_cr_lf(s: &str) -> Cow<'_, str> {
    if s.contains(['\t', '\r', '\n']) {
        Cow::Owned(
            s.chars()
                .filter(|c| !matches!(c, '\t' | '\r' | '\n'))
                .collect(),
        )
    } else {
        Cow::Borrowed(s)
    }
}

fn is_c0_or_space(c: char) -> bool {
    c <= ' '
}

/// `urllib.parse.urlsplit(url, scheme)` (fragments allowed).
pub fn urlsplit(url: &str, default_scheme: &str) -> Result<SplitResult, UrlError> {
    let url = remove_tab_cr_lf(url.trim_start_matches(is_c0_or_space));
    let scheme_default = remove_tab_cr_lf(default_scheme.trim_matches(is_c0_or_space));
    let url: &str = &url;
    let mut scheme = scheme_default.into_owned();
    let mut rest = url;
    if let Some(i) = url.find(':') {
        if i > 0 {
            if let (Some(head), Some(tail)) = (url.get(..i), url.get(i + 1..)) {
                let first_ok = head.as_bytes().first().is_some_and(u8::is_ascii_alphabetic);
                if first_ok && head.bytes().all(is_scheme_byte) {
                    scheme = head.to_ascii_lowercase();
                    rest = tail;
                }
            }
        }
    }
    let mut netloc = "";
    if let Some(body) = rest.strip_prefix("//") {
        let end = body.find(['/', '?', '#']).unwrap_or(body.len());
        let (n, r) = body.split_at_checked(end).unwrap_or((body, ""));
        netloc = n;
        rest = r;
        let (open, close) = (netloc.contains('['), netloc.contains(']'));
        if open != close {
            return err("Invalid IPv6 URL");
        }
        if open && close {
            check_bracketed_netloc(netloc)?;
        }
    }
    let (rest, fragment) = match rest.split_once('#') {
        Some((a, b)) => (a, b),
        None => (rest, ""),
    };
    let (path, query) = match rest.split_once('?') {
        Some((a, b)) => (a, b),
        None => (rest, ""),
    };
    check_netloc(netloc)?;
    Ok(SplitResult {
        scheme,
        netloc: netloc.to_string(),
        path: path.to_string(),
        query: query.to_string(),
        fragment: fragment.to_string(),
    })
}

fn check_bracketed_netloc(netloc: &str) -> Result<(), UrlError> {
    let (_, _, host_and_port) = rpartition(netloc, '@');
    let (before, open, bracketed) = partition(host_and_port, '[');
    let hostname = if open {
        if !before.is_empty() {
            return err("Invalid IPv6 URL");
        }
        let (hostname, _, port) = partition(bracketed, ']');
        if !port.is_empty() && !port.starts_with(':') {
            return err("Invalid IPv6 URL");
        }
        hostname
    } else {
        partition(host_and_port, ':').0
    };
    check_bracketed_host(hostname)
}

fn check_bracketed_host(hostname: &str) -> Result<(), UrlError> {
    if let Some(rest) = hostname.strip_prefix('v') {
        // \Av[a-fA-F0-9]+\..+\Z
        let hex = rest.bytes().take_while(u8::is_ascii_hexdigit).count();
        let ok = hex > 0
            && rest
                .get(hex..)
                .and_then(|r| r.strip_prefix('.'))
                .is_some_and(|r| !r.is_empty());
        if !ok {
            return err("IPvFuture address is invalid");
        }
        return Ok(());
    }
    if parse_ipv4(hostname).is_some() {
        return err("An IPv4 address cannot be in brackets");
    }
    if parse_ipv6_scoped(hostname).is_some() {
        return Ok(());
    }
    err(format!(
        "{hostname:?} does not appear to be an IPv4 or IPv6 address"
    ))
}

fn check_netloc(netloc: &str) -> Result<(), UrlError> {
    if netloc.is_ascii() {
        return Ok(());
    }
    let bad = netloc.chars().any(|c| {
        let cp = c as u32;
        !c.is_ascii()
            && NFKC_NETLOC
                .binary_search_by(|&(lo, hi)| {
                    if hi < cp {
                        std::cmp::Ordering::Less
                    } else if lo > cp {
                        std::cmp::Ordering::Greater
                    } else {
                        std::cmp::Ordering::Equal
                    }
                })
                .is_ok()
    });
    if bad {
        return err(format!(
            "netloc '{netloc}' contains invalid characters under NFKC normalization"
        ));
    }
    Ok(())
}

/// Python `ipaddress.IPv4Address(s)`: four decimal octets, no leading zeros.
pub fn parse_ipv4(s: &str) -> Option<u32> {
    if s.is_empty() || s.contains('/') {
        return None;
    }
    let mut value: u32 = 0;
    let mut count = 0;
    for octet in s.split('.') {
        count += 1;
        if count > 4
            || octet.is_empty()
            || octet.len() > 3
            || !octet.bytes().all(|b| b.is_ascii_digit())
        {
            return None;
        }
        if octet != "0" && octet.starts_with('0') {
            return None;
        }
        let n: u32 = octet.parse().ok()?;
        if n > 255 {
            return None;
        }
        value = (value << 8) | n;
    }
    (count == 4).then_some(value)
}

/// Python `ipaddress.IPv6Address(s)`, scope id (`%zone`) allowed.
pub fn parse_ipv6_scoped(s: &str) -> Option<u128> {
    if s.contains('/') {
        return None;
    }
    let (addr, has_scope, scope) = partition(s, '%');
    if has_scope && (scope.is_empty() || scope.contains('%')) {
        return None;
    }
    parse_ipv6(addr)
}

/// Python `IPv6Address._ip_int_from_string` (no scope id).
pub fn parse_ipv6(s: &str) -> Option<u128> {
    if s.is_empty() {
        return None;
    }
    let mut parts: Vec<Cow<'_, str>> = s.split(':').map(Cow::Borrowed).collect();
    if parts.len() < 3 {
        return None;
    }
    if parts.last().is_some_and(|p| p.contains('.')) {
        let v4 = parse_ipv4(parts.pop().as_deref()?)?;
        parts.push(Cow::Owned(format!("{:x}", (v4 >> 16) & 0xFFFF)));
        parts.push(Cow::Owned(format!("{:x}", v4 & 0xFFFF)));
    }
    if parts.len() > 9 {
        return None;
    }
    let n = parts.len();
    let mut skip_index = None;
    for i in 1..n.saturating_sub(1) {
        if parts.get(i).is_some_and(|p| p.is_empty()) {
            if skip_index.is_some() {
                return None;
            }
            skip_index = Some(i);
        }
    }
    let first_empty = parts.first().is_some_and(|p| p.is_empty());
    let last_empty = parts.last().is_some_and(|p| p.is_empty());
    let (parts_hi, parts_lo, parts_skipped) = if let Some(skip) = skip_index {
        let mut hi = skip;
        let mut lo = n - skip - 1;
        if first_empty {
            hi -= 1;
            if hi > 0 {
                return None;
            }
        }
        if last_empty {
            lo -= 1;
            if lo > 0 {
                return None;
            }
        }
        let skipped = 8usize.checked_sub(hi + lo)?;
        if skipped < 1 {
            return None;
        }
        (hi, lo, skipped)
    } else {
        if n != 8 || first_empty || last_empty {
            return None;
        }
        (n, 0, 0)
    };
    let hextet = |p: &str| -> Option<u128> {
        if p.is_empty() || p.len() > 4 || !p.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        u128::from_str_radix(p, 16).ok()
    };
    let mut value: u128 = 0;
    for p in parts.iter().take(parts_hi) {
        value = (value << 16) | hextet(p)?;
    }
    value <<= 16 * parts_skipped;
    for p in parts.iter().skip(n - parts_lo) {
        value = (value << 16) | hextet(p)?;
    }
    Some(value)
}

/// `urllib.parse.urlparse(url, scheme)`.
pub fn urlparse(url: &str, default_scheme: &str) -> Result<ParseResult, UrlError> {
    let s = urlsplit(url, default_scheme)?;
    let (path, params) = if USES_PARAMS.contains(&s.scheme.as_str()) && s.path.contains(';') {
        let (p, a) = split_params(&s.path);
        (p.to_string(), a.to_string())
    } else {
        (s.path, String::new())
    };
    Ok(ParseResult {
        scheme: s.scheme,
        netloc: s.netloc,
        path,
        params,
        query: s.query,
        fragment: s.fragment,
    })
}

fn split_params(url: &str) -> (&str, &str) {
    let i = if let Some(slash) = url.rfind('/') {
        match url.get(slash..).and_then(|t| t.find(';')) {
            Some(j) => slash + j,
            None => return (url, ""),
        }
    } else {
        match url.find(';') {
            Some(j) => j,
            None => return (url, ""),
        }
    };
    (url.get(..i).unwrap_or(url), url.get(i + 1..).unwrap_or(""))
}

/// `urllib.parse.urlunsplit`.
pub fn urlunsplit(scheme: &str, netloc: &str, path: &str, query: &str, fragment: &str) -> String {
    let mut url = String::with_capacity(
        scheme.len() + netloc.len() + path.len() + query.len() + fragment.len() + 8,
    );
    if !netloc.is_empty() {
        url.push_str("//");
        url.push_str(netloc);
        if !path.is_empty() && !path.starts_with('/') {
            url.push('/');
        }
        url.push_str(path);
    } else if path.starts_with("//")
        || (!scheme.is_empty()
            && USES_NETLOC.contains(&scheme)
            && (path.is_empty() || path.starts_with('/')))
    {
        url.push_str("//");
        url.push_str(path);
    } else {
        url.push_str(path);
    }
    if !scheme.is_empty() {
        url.insert(0, ':');
        url.insert_str(0, scheme);
    }
    if !query.is_empty() {
        url.push('?');
        url.push_str(query);
    }
    if !fragment.is_empty() {
        url.push('#');
        url.push_str(fragment);
    }
    url
}

/// `urllib.parse.urlunparse`.
pub fn urlunparse(p: &ParseResult) -> String {
    if p.params.is_empty() {
        urlunsplit(&p.scheme, &p.netloc, &p.path, &p.query, &p.fragment)
    } else {
        let path = format!("{};{}", p.path, p.params);
        urlunsplit(&p.scheme, &p.netloc, &path, &p.query, &p.fragment)
    }
}

/// `urllib.parse.urljoin(base, url)`.
pub fn urljoin(base: &str, url: &str) -> Result<String, UrlError> {
    if base.is_empty() {
        return Ok(url.to_string());
    }
    if url.is_empty() {
        return Ok(base.to_string());
    }
    let b = urlparse(base, "")?;
    let mut u = urlparse(url, &b.scheme)?;
    if u.scheme != b.scheme || !USES_RELATIVE.contains(&u.scheme.as_str()) {
        return Ok(url.to_string());
    }
    if USES_NETLOC.contains(&u.scheme.as_str()) {
        if !u.netloc.is_empty() {
            return Ok(urlunparse(&u));
        }
        u.netloc = b.netloc.clone();
    }
    if u.path.is_empty() && u.params.is_empty() {
        u.path = b.path;
        u.params = b.params;
        if u.query.is_empty() {
            u.query = b.query;
        }
        return Ok(urlunparse(&u));
    }
    let mut base_parts: Vec<&str> = b.path.split('/').collect();
    if base_parts.last().is_some_and(|s| !s.is_empty()) {
        base_parts.pop();
    }
    let segments: Vec<&str> = if u.path.starts_with('/') {
        u.path.split('/').collect()
    } else {
        let mut segs = base_parts;
        segs.extend(u.path.split('/'));
        // segments[1:-1] = filter(None, segments[1:-1])
        if segs.len() > 2 {
            let last = segs.len() - 1;
            let mut kept = Vec::with_capacity(segs.len());
            for (i, seg) in segs.iter().enumerate() {
                if i == 0 || i == last || !seg.is_empty() {
                    kept.push(*seg);
                }
            }
            segs = kept;
        }
        segs
    };
    let mut resolved: Vec<&str> = Vec::with_capacity(segments.len());
    for seg in &segments {
        match *seg {
            ".." => {
                resolved.pop();
            }
            "." => {}
            s => resolved.push(s),
        }
    }
    if matches!(segments.last(), Some(&".") | Some(&"..")) {
        resolved.push("");
    }
    let joined = resolved.join("/");
    u.path = if joined.is_empty() {
        "/".to_string()
    } else {
        joined
    };
    Ok(urlunparse(&u))
}

/// `urllib.parse.urldefrag(url)`: `(url without fragment, fragment)`.
pub fn urldefrag(url: &str) -> Result<(String, String), UrlError> {
    if !url.contains('#') {
        return Ok((url.to_string(), String::new()));
    }
    let mut p = urlparse(url, "")?;
    let frag = std::mem::take(&mut p.fragment);
    Ok((urlunparse(&p), frag))
}

/// `(hostname, port)` text of a netloc, as `_NetlocResultMixinStr._hostinfo`.
fn hostinfo(netloc: &str) -> (&str, Option<&str>) {
    let (_, _, hostinfo) = rpartition(netloc, '@');
    let (_, open, bracketed) = partition(hostinfo, '[');
    let (hostname, port) = if open {
        let (hostname, _, rest) = partition(bracketed, ']');
        let (_, _, port) = partition(rest, ':');
        (hostname, port)
    } else {
        let (hostname, _, port) = partition(hostinfo, ':');
        (hostname, port)
    };
    (hostname, (!port.is_empty()).then_some(port))
}

impl SplitResult {
    /// The `hostname` property: lowercased except the IPv6 `%zone`; `None` when empty.
    pub fn hostname(&self) -> Option<String> {
        netloc_hostname(&self.netloc)
    }

    /// The `port` property.
    pub fn port(&self) -> Result<Option<u16>, UrlError> {
        netloc_port(&self.netloc)
    }
}

impl ParseResult {
    /// The `hostname` property.
    pub fn hostname(&self) -> Option<String> {
        netloc_hostname(&self.netloc)
    }

    /// The `port` property.
    pub fn port(&self) -> Result<Option<u16>, UrlError> {
        netloc_port(&self.netloc)
    }
}

fn netloc_hostname(netloc: &str) -> Option<String> {
    let (hostname, _) = hostinfo(netloc);
    if hostname.is_empty() {
        return None;
    }
    let (host, has_zone, zone) = partition(hostname, '%');
    let mut out = pystr::lower(host);
    if has_zone {
        out.push('%');
        out.push_str(zone);
    }
    Some(out)
}

fn netloc_port(netloc: &str) -> Result<Option<u16>, UrlError> {
    let (_, port) = hostinfo(netloc);
    let Some(port) = port else { return Ok(None) };
    if !port.bytes().all(|b| b.is_ascii_digit()) {
        return err(format!(
            "Port could not be cast to integer value as {}",
            py_repr(port)
        ));
    }
    let digits = port.trim_start_matches('0');
    if digits.len() > 5 {
        return err("Port out of range 0-65535");
    }
    let value: u32 = if digits.is_empty() {
        0
    } else {
        digits.parse().unwrap_or(u32::MAX)
    };
    match u16::try_from(value) {
        Ok(v) => Ok(Some(v)),
        Err(_) => err("Port out of range 0-65535"),
    }
}

/// Python `repr(str)` for messages (single quotes unless the text contains one).
fn py_repr(s: &str) -> String {
    if s.contains('\'') && !s.contains('"') {
        format!("\"{s}\"")
    } else {
        format!("'{}'", s.replace('\\', "\\\\").replace('\'', "\\'"))
    }
}

/// `urlsplit(url).hostname`, then `.lower()`; `""` when absent or on `ValueError`.
pub fn hostname_lower(url: &str) -> String {
    match urlsplit(url, "") {
        Ok(s) => s.hostname().map(|h| pystr::lower(&h)).unwrap_or_default(),
        Err(_) => String::new(),
    }
}

fn hex_value(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// `urllib.parse._unquote_impl`: percent-decodes two hex digits after each `%`.
fn unquote_bytes(s: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len());
    let mut i = 0;
    while let Some(&b) = s.get(i) {
        if b == b'%' {
            if let (Some(h), Some(l)) = (
                s.get(i + 1).copied().and_then(hex_value),
                s.get(i + 2).copied().and_then(hex_value),
            ) {
                out.push((h << 4) | l);
                i += 3;
                continue;
            }
        }
        out.push(b);
        i += 1;
    }
    out
}

/// `urllib.parse.unquote(s)` (UTF-8, `errors="replace"`): each maximal ASCII run is decoded on its own.
pub fn unquote(s: &str) -> String {
    if !s.contains('%') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let ascii = bytes
            .get(i..)
            .map_or(0, |rest| rest.iter().take_while(|b| b.is_ascii()).count());
        if ascii > 0 {
            let run = bytes.get(i..i + ascii).unwrap_or(&[]);
            out.push_str(&String::from_utf8_lossy(&unquote_bytes(run)));
            i += ascii;
        } else {
            let other = bytes
                .get(i..)
                .map_or(0, |rest| rest.iter().take_while(|b| !b.is_ascii()).count());
            out.push_str(s.get(i..i + other).unwrap_or(""));
            i += other;
        }
    }
    out
}

/// `urllib.parse.unquote_plus(s)`.
pub fn unquote_plus(s: &str) -> String {
    unquote(&s.replace('+', " "))
}

/// `urllib.parse.parse_qsl(qs, keep_blank_values)` (separator `&`).
pub fn parse_qsl(qs: &str, keep_blank_values: bool) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for piece in qs.split('&') {
        if piece.is_empty() {
            continue;
        }
        let (name, _, value) = partition(piece, '=');
        if !value.is_empty() || keep_blank_values {
            out.push((unquote_plus(name), unquote_plus(value)));
        }
    }
    out
}

/// `urllib.parse.quote_plus(s, safe="")`: UTF-8, `A-Za-z0-9_.-~` kept, space as `+`, `%XX` upper case.
pub fn quote_plus(s: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(s.len());
    for &b in s.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'_' | b'.' | b'-' | b'~' => {
                out.push(char::from(b))
            }
            b' ' => out.push('+'),
            _ => {
                out.push('%');
                out.push(char::from(
                    HEX.get(usize::from(b >> 4)).copied().unwrap_or(b'0'),
                ));
                out.push(char::from(
                    HEX.get(usize::from(b & 15)).copied().unwrap_or(b'0'),
                ));
            }
        }
    }
    out
}

/// `urllib.parse.urlencode(pairs)` with `quote_plus`.
pub fn urlencode<'a>(pairs: impl IntoIterator<Item = (&'a str, &'a str)>) -> String {
    let mut out = String::new();
    for (k, v) in pairs {
        if !out.is_empty() {
            out.push('&');
        }
        out.push_str(&quote_plus(k));
        out.push('=');
        out.push_str(&quote_plus(v));
    }
    out
}

fn starts_with_http(s: &str) -> bool {
    let b = s.as_bytes();
    b.get(..7)
        .is_some_and(|p| p.eq_ignore_ascii_case(b"http://"))
        || b.get(..8)
            .is_some_and(|p| p.eq_ignore_ascii_case(b"https://"))
}

/// `scraping._absolute_link(href, base)`: `urldefrag(urljoin(base, href.strip())).url`, kept only
/// when it starts with `http://` or `https://` (any case); `None` for a blank href or `ValueError`.
pub fn absolute_link(base: &str, href: &str) -> Option<String> {
    let h = pystr::strip(href);
    if h.is_empty() {
        return None;
    }
    absolute_link_stripped(base, h)
}

fn absolute_link_stripped(base: &str, h: &str) -> Option<String> {
    let joined = urljoin(base, h).ok()?;
    let (link, _) = urldefrag(&joined).ok()?;
    starts_with_http(&link).then_some(link)
}

/// A page's base URL, parsed once, with exact fast paths for the common href shapes.
/// Every fast path returns what [`absolute_link`] returns (differential test in `tests/`).
pub struct BaseJoin {
    base: String,
    fast: Option<FastBase>,
}

/// The base-derived string that starts a link [`BaseJoin::join`] builds.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Prefix {
    /// None: the link is the href slice alone.
    Empty,
    /// `scheme://netloc` of the base.
    Origin,
    /// The base's directory, `urljoin(base, "X")` minus the `X`.
    Dir,
    /// The base without its fragment (the link of a `#...` href, whose slice is empty).
    SelfLink,
    /// `scheme:` of the base (scheme-relative hrefs).
    Scheme,
}

/// A link from [`BaseJoin::join`]: a base-derived prefix followed by a slice of the href, or a
/// link built by the full port. Links that are not kept are never concatenated.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Joined<'h> {
    Parts(Prefix, &'h str),
    Owned(String),
}

struct FastBase {
    /// `http` or `https`.
    scheme: String,
    /// `http:` or `https:`.
    scheme_colon: String,
    /// `scheme://netloc`.
    origin: String,
    /// Result for any href made only of a fragment (`#...`).
    self_link: Option<String>,
    /// `urljoin(base, "X")` minus the final `X`: the directory that simple relative paths join.
    dir_prefix: String,
}

impl BaseJoin {
    pub fn new(base: &str) -> Self {
        let fast = urlparse(base, "").ok().and_then(|p| {
            let ok = (p.scheme == "http" || p.scheme == "https")
                && !p.netloc.is_empty()
                && p.netloc.is_ascii()
                && !p.netloc.contains(['[', ']'])
                && base.is_ascii();
            if !ok {
                return None;
            }
            let dir = urljoin(base, "X").ok()?;
            let dir_prefix = dir.strip_suffix('X')?.to_string();
            Some(FastBase {
                origin: concat(&[&p.scheme, "://", &p.netloc]),
                scheme_colon: concat(&[&p.scheme, ":"]),
                scheme: p.scheme,
                self_link: absolute_link_stripped(base, "#"),
                dir_prefix,
            })
        });
        Self {
            base: base.to_string(),
            fast,
        }
    }

    /// The base URL.
    pub fn base(&self) -> &str {
        &self.base
    }

    /// [`absolute_link`] for an href that is already Python-stripped and non-empty.
    pub fn absolute_link(&self, href: &str) -> Option<String> {
        self.join(href).map(|j| self.into_link(j))
    }

    /// [`Self::absolute_link`] as a prefix and an href slice (see [`Joined`]).
    pub fn join<'h>(&self, href: &'h str) -> Option<Joined<'h>> {
        if let Some(fast) = &self.fast {
            if let Some(result) = fast.try_join(href) {
                return result;
            }
        }
        absolute_link_stripped(&self.base, href).map(Joined::Owned)
    }

    /// The text of a prefix (`""` when the base has no fast path).
    pub fn prefix(&self, p: Prefix) -> &str {
        match (&self.fast, p) {
            (Some(f), Prefix::Origin) => &f.origin,
            (Some(f), Prefix::Dir) => &f.dir_prefix,
            (Some(f), Prefix::SelfLink) => f.self_link.as_deref().unwrap_or(""),
            (Some(f), Prefix::Scheme) => &f.scheme_colon,
            _ => "",
        }
    }

    /// The two pieces of a joined link.
    pub fn parts<'s>(&'s self, joined: &'s Joined<'_>) -> (&'s str, &'s str) {
        match joined {
            Joined::Parts(p, s) => (self.prefix(*p), s),
            Joined::Owned(s) => ("", s),
        }
    }

    /// The joined link as one string.
    pub fn into_link(&self, joined: Joined<'_>) -> String {
        match joined {
            Joined::Parts(p, s) => concat(&[self.prefix(p), s]),
            Joined::Owned(s) => s,
        }
    }
}

fn split_fragment(h: &str) -> &str {
    match find1(b'#', h.as_bytes()) {
        Some(i) => h.get(..i).unwrap_or(h),
        None => h,
    }
}

/// `x?` becomes `x`: `urlunsplit` drops an empty query.
fn drop_empty_query(path_query: &str) -> &str {
    match find1(b'?', path_query.as_bytes()) {
        Some(i) if i + 1 == path_query.len() => path_query.get(..i).unwrap_or(path_query),
        _ => path_query,
    }
}

/// Whether `path.split('/')` has a `.` or `..` segment: only a dot that starts a segment can.
fn has_dot_segment(path: &str) -> bool {
    let b = path.as_bytes();
    let mut from = 0;
    while let Some(off) = b.get(from..).and_then(|r| find1(b'.', r)) {
        let p = from + off;
        if p == 0 || b.get(p - 1) == Some(&b'/') {
            let after = if b.get(p + 1) == Some(&b'.') {
                p + 2
            } else {
                p + 1
            };
            if matches!(b.get(after), None | Some(b'/')) {
                return true;
            }
        }
        from = p + 1;
    }
    false
}

/// Concatenation with one allocation.
fn concat(parts: &[&str]) -> String {
    let mut out = String::with_capacity(parts.iter().map(|p| p.len()).sum());
    for p in parts {
        out.push_str(p);
    }
    out
}

/// Bytes that send an href to the full port: C0 controls (urlsplit removes tabs and newlines),
/// DEL, `;` (params), `[` and `]` (IPv6 hosts) and `\`.
static UNUSUAL_HREF: [bool; 256] =
    byte_table!(|c| matches!(c, 0..=0x1f | 0x7f | b';' | b'[' | b']' | b'\\'));

#[inline]
fn has_unusual_byte(b: &[u8]) -> bool {
    b.iter().any(|&c| in_table(&UNUSUAL_HREF, c))
}

/// Byte classes for [`PathShape::of`]: 0 is any other byte.
const C_UNUSUAL: u8 = 1;
const C_HASH: u8 = 2;
const C_QUERY: u8 = 3;
const C_DOT: u8 = 4;
const C_SLASH: u8 = 5;
static HREF_CLASS: [u8; 256] = {
    let mut table = [0u8; 256];
    let mut rest: &mut [u8] = &mut table;
    let mut c: u8 = 0;
    while let [first, tail @ ..] = rest {
        *first = match c {
            0..=0x1f | 0x7f | b';' | b'[' | b']' | b'\\' => C_UNUSUAL,
            b'#' => C_HASH,
            b'?' => C_QUERY,
            b'.' => C_DOT,
            b'/' => C_SLASH,
            _ => 0,
        };
        rest = tail;
        c = c.wrapping_add(1);
    }
    table
};

/// Where the path, query and fragment of a relative or root-relative href end, found in one
/// pass (what `split_fragment`, `path_of`, `has_dot_segment` and `//` searches compute).
struct PathShape {
    /// Start of the fragment (`#`), or the length.
    fragment: usize,
    /// The `?` that starts the query, when it comes before the fragment.
    query: Option<usize>,
    /// The path has a `.`.
    dot: bool,
    /// The path has `//`.
    double_slash: bool,
}

impl PathShape {
    /// `None` when the href has an unusual byte (see [`UNUSUAL_HREF`]).
    #[inline]
    fn of(b: &[u8]) -> Option<PathShape> {
        let mut shape = PathShape {
            fragment: b.len(),
            query: None,
            dot: false,
            double_slash: false,
        };
        let mut in_path = true;
        let mut prev = 0u8;
        for (i, &c) in b.iter().enumerate() {
            let class = HREF_CLASS.get(usize::from(c)).copied().unwrap_or(0);
            if class != 0 {
                match class {
                    C_UNUSUAL => return None,
                    C_HASH if shape.fragment == b.len() => {
                        shape.fragment = i;
                        in_path = false;
                    }
                    C_QUERY if in_path => {
                        shape.query = Some(i);
                        in_path = false;
                    }
                    C_DOT if in_path => shape.dot = true,
                    C_SLASH if in_path && prev == b'/' => shape.double_slash = true,
                    _ => {}
                }
            }
            prev = c;
        }
        Some(shape)
    }

    /// The path (before the query and the fragment).
    fn path<'h>(&self, h: &'h str) -> Option<&'h str> {
        h.get(..self.query.unwrap_or(self.fragment))
    }

    /// The path and query without the fragment, minus an empty query's `?` (`urlunsplit` drops
    /// it).
    fn path_query<'h>(&self, h: &'h str) -> Option<&'h str> {
        match self.query {
            Some(q) if q + 1 == self.fragment => h.get(..q),
            _ => h.get(..self.fragment),
        }
    }
}

impl FastBase {
    /// `Some(result)` when a fast path applies, `None` to use the full port.
    fn try_join<'h>(&self, h: &'h str) -> Option<Option<Joined<'h>>> {
        let b = h.as_bytes();
        let first = *b.first()?;
        match first {
            b'#' => {
                if has_unusual_byte(b) {
                    return None;
                }
                Some(
                    self.self_link
                        .as_ref()
                        .map(|_| Joined::Parts(Prefix::SelfLink, "")),
                )
            }
            b'/' if b.get(1) == Some(&b'/') => {
                if has_unusual_byte(b) {
                    return None;
                }
                // Scheme-relative `//netloc/...`: the base scheme, the href's netloc.
                let rest = h.get(2..)?;
                let end = find3(b'/', b'?', b'#', rest.as_bytes()).unwrap_or(rest.len());
                let netloc = rest.get(..end)?;
                if netloc.is_empty() || !netloc.is_ascii() {
                    return None;
                }
                let tail = drop_empty_query(split_fragment(rest.get(end..)?));
                // `scheme:` + `//netloc` + tail, the last two being the start of the href.
                Some(Some(Joined::Parts(
                    Prefix::Scheme,
                    h.get(..2 + end + tail.len())?,
                )))
            }
            b'/' => {
                let shape = PathShape::of(b)?;
                if shape.dot && has_dot_segment(shape.path(h)?) {
                    return None;
                }
                Some(Some(Joined::Parts(Prefix::Origin, shape.path_query(h)?)))
            }
            b'?' => None,
            c if c.is_ascii_alphabetic() => {
                // A scheme needs its `:` before the first `/`, `?` or `#`.
                let first_delim = find3(b'/', b'?', b'#', b).unwrap_or(b.len());
                let head = b.get(..first_delim)?;
                match find1(b':', head) {
                    Some(i)
                        if head
                            .get(..i)
                            .is_some_and(|s| s.iter().all(|&x| is_scheme_byte(x))) =>
                    {
                        let scheme = h.get(..i)?;
                        if scheme.bytes().any(|x| x.is_ascii_uppercase()) {
                            return None;
                        }
                        if scheme != "http" && scheme != "https" {
                            // mailto:, javascript:, tel:, ftp:... never give an http(s) link:
                            // `urljoin` returns such an href unchanged, and removing tabs and
                            // newlines elsewhere cannot change its clean scheme.
                            return Some(None);
                        }
                        self.absolute(h, i, scheme == self.scheme)
                    }
                    Some(_) => None,
                    None => self.relative(h),
                }
            }
            _ => self.relative(h),
        }
    }

    /// An absolute `http(s)://netloc...` href whose lowercase scheme ends at `colon`, in one pass
    /// over its bytes: no unusual byte anywhere, a non-empty ASCII netloc, then the fragment and
    /// the query. With the base's scheme the link drops its fragment and an empty query;
    /// otherwise `urljoin` keeps the href as it is, which the fast path takes only without a
    /// fragment.
    fn absolute<'h>(
        &self,
        h: &'h str,
        colon: usize,
        same_scheme: bool,
    ) -> Option<Option<Joined<'h>>> {
        let b = h.as_bytes();
        let start = colon + 3;
        if b.get(colon + 1..start) != Some(b"//") {
            return None;
        }
        let class = |c: u8| HREF_CLASS.get(usize::from(c)).copied().unwrap_or(0);
        let mut k = start;
        while let Some(&c) = b.get(k) {
            match class(c) {
                C_UNUSUAL => return None,
                C_HASH | C_QUERY | C_SLASH => break,
                _ if c >= 0x80 => return None,
                _ => k += 1,
            }
        }
        if k == start {
            return None;
        }
        let mut fragment = b.len();
        let mut query = None;
        while let Some(&c) = b.get(k) {
            match class(c) {
                C_UNUSUAL => return None,
                C_HASH if fragment == b.len() => fragment = k,
                C_QUERY if query.is_none() && fragment == b.len() => query = Some(k),
                _ => {}
            }
            k += 1;
        }
        if same_scheme {
            let end = match query {
                Some(q) if q + 1 == fragment => q,
                _ => fragment,
            };
            Some(Some(Joined::Parts(Prefix::Empty, h.get(..end)?)))
        } else if fragment < b.len() {
            None
        } else {
            Some(Some(Joined::Parts(Prefix::Empty, h)))
        }
    }

    fn relative<'h>(&self, h: &'h str) -> Option<Option<Joined<'h>>> {
        let shape = PathShape::of(h.as_bytes())?;
        let path = shape.path(h)?;
        if path.is_empty()
            || path.starts_with('.')
            || shape.double_slash
            || (shape.dot && has_dot_segment(path))
        {
            return None;
        }
        Some(Some(Joined::Parts(Prefix::Dir, shape.path_query(h)?)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urlsplit_basics_and_errors() {
        let s = urlsplit("HTTP://user@WWW.Example.COM:8080/a/b?x=1#frag", "").unwrap();
        assert_eq!(s.scheme, "http");
        assert_eq!(s.netloc, "user@WWW.Example.COM:8080");
        assert_eq!(s.path, "/a/b");
        assert_eq!(s.query, "x=1");
        assert_eq!(s.fragment, "frag");
        assert_eq!(s.hostname().as_deref(), Some("www.example.com"));
        assert_eq!(s.port(), Ok(Some(8080)));
        assert!(urlsplit("https://[::1/x", "").is_err());
        assert!(urlsplit("https://[zz]/x", "").is_err());
        assert!(urlsplit("https://[1.2.3.4]/x", "").is_err());
        assert!(urlsplit("https://[v1.x]/x", "").is_ok());
        assert!(urlsplit("https://[fe80::1%eth0]/x", "").is_ok());
        assert!(urlsplit("https://a\u{ff0f}b.com/x", "").is_err());
        assert!(urlsplit("https://ex\u{e4}mple.com/\u{c4}", "").is_ok());
        assert!(urlsplit("https://example.com:99999/x", "")
            .unwrap()
            .port()
            .is_err());
        assert_eq!(
            urlsplit("https://example.com:/x", "").unwrap().port(),
            Ok(None)
        );
        assert_eq!(urlsplit("mailto:x@y.com", "").unwrap().hostname(), None);
        assert_eq!(urlsplit("  \thttps://a.com/x\ny", "").unwrap().path, "/xy");
    }

    #[test]
    fn urljoin_matches_python_examples() {
        let base = "https://www.studio.example.com/careers/";
        assert_eq!(
            urljoin(base, "  /rel/path?x=1  ".trim()).unwrap(),
            "https://www.studio.example.com/rel/path?x=1"
        );
        assert_eq!(
            urljoin(base, "HTTPS://Upper.example.com/A").unwrap(),
            "https://Upper.example.com/A"
        );
        assert_eq!(
            urljoin(base, "#top").unwrap(),
            "https://www.studio.example.com/careers/#top"
        );
        assert_eq!(
            urljoin(base, "?page=2").unwrap(),
            "https://www.studio.example.com/careers/?page=2"
        );
        assert_eq!(
            urljoin(base, "../x/./y/..").unwrap(),
            "https://www.studio.example.com/x/"
        );
        assert_eq!(
            urljoin(base, "//cdn.x.com/a").unwrap(),
            "https://cdn.x.com/a"
        );
        assert_eq!(urljoin("http://a.com/b/c", "https:x").unwrap(), "https:x");
        assert_eq!(
            urljoin("https://a.com/b/c", "https:x").unwrap(),
            "https://a.com/b/x"
        );
        assert_eq!(
            urljoin("https://a.com/a//b/c", "x").unwrap(),
            "https://a.com/a/b/x"
        );
        assert_eq!(
            absolute_link(base, "#top").as_deref(),
            Some("https://www.studio.example.com/careers/")
        );
        assert_eq!(absolute_link(base, "ftp://x/y"), None);
        assert_eq!(absolute_link(base, "   "), None);
    }

    #[test]
    fn query_helpers_match_python() {
        assert_eq!(
            parse_qsl("a=1&&b=&;c=%e2%9c%93&d=a+b&e=%zz&f=%E9", true),
            vec![
                ("a".to_string(), "1".to_string()),
                ("b".to_string(), String::new()),
                (";c".to_string(), "\u{2713}".to_string()),
                ("d".to_string(), "a b".to_string()),
                ("e".to_string(), "%zz".to_string()),
                ("f".to_string(), "\u{fffd}".to_string()),
            ]
        );
        assert_eq!(parse_qsl("a&b=", false), vec![]);
        assert_eq!(quote_plus("a b/~*é"), "a+b%2F~%2A%C3%A9");
        assert_eq!(urlencode([("q", "a b"), ("z", "~._-*")]), "q=a+b&z=~._-%2A");
        assert_eq!(unquote("%C3%A9t%C3"), "\u{e9}t\u{fffd}");
    }

    #[test]
    fn ip_parsers_follow_ipaddress() {
        assert_eq!(parse_ipv4("127.0.0.1"), Some(0x7f00_0001));
        assert_eq!(parse_ipv4("01.2.3.4"), None);
        assert_eq!(parse_ipv4("1.2.3"), None);
        assert_eq!(parse_ipv4("256.1.1.1"), None);
        assert_eq!(parse_ipv6("::1"), Some(1));
        assert_eq!(parse_ipv6("::ffff:1.2.3.4"), Some(0xffff_0102_0304));
        assert_eq!(
            parse_ipv6("1:2:3:4:5:6:7:8"),
            Some(0x0001_0002_0003_0004_0005_0006_0007_0008)
        );
        assert_eq!(parse_ipv6("1::2::3"), None);
        assert_eq!(parse_ipv6(":1:2:3:4:5:6:7"), None);
        assert_eq!(
            parse_ipv6("1:2:3:4:5:6:7::"),
            Some(0x0001_0002_0003_0004_0005_0006_0007_0000)
        );
        assert_eq!(parse_ipv6("12345::"), None);
        assert_eq!(
            parse_ipv6_scoped("fe80::1%eth0"),
            Some(0xfe80_0000_0000_0000_0000_0000_0000_0001)
        );
        assert_eq!(parse_ipv6_scoped("fe80::1%"), None);
    }
}
