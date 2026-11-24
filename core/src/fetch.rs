//! Page fetching (design 5.1, spec §7.1-7.4 and §7.8): manual redirects with the SSRF checks on
//! every hop, a per-fetch cookie jar, the status, media-type and Content-Length rules, a capped
//! streamed body and a total deadline, over the `PageClient` and `Timer` ports.

use futures_util::future::{select, Either};
use futures_util::pin_mut;

use crate::config::AcceptEncoding;
use crate::extract::charset;
use crate::io::{Logger, PageBody, PageClient, PageHead, PageRequest, Timer};
use crate::{httpdate, pystr, ssrf};

/// The `User-Agent` of page fetches (verbatim).
pub const USER_AGENT: &str = "la-commu-discord-bot/1.0 (+https://github.com/la-commu)";
/// `MAX_REDIRECTS`: at most 6 requests.
pub const MAX_REDIRECTS: usize = 5;
/// The media types a page may have.
pub const ALLOWED_PAGE_CONTENT_TYPES: [&str; 3] =
    ["text/html", "application/xhtml+xml", "text/plain"];
/// Initial body buffer when there is no usable `Content-Length`.
pub const INITIAL_BODY_CAPACITY: usize = 256 * 1024;

/// What one fetch may do.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FetchSettings {
    /// `REQUEST_TIMEOUT` in seconds (printed as a Python float in the timeout WARNING).
    pub timeout_s: f64,
    /// The body cap (`MAX_SCRAPE_BYTES`, possibly degraded, F4 step 2).
    pub max_bytes: usize,
    /// The configured `MAX_SCRAPE_BYTES`, for the Content-Length refusal.
    pub declared_max: usize,
    pub accept_encoding: AcceptEncoding,
}

/// A downloaded page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchedPage {
    pub body: Vec<u8>,
    pub media_type: String,
    /// The `charset` parameter of `Content-Type`, if any.
    pub charset: Option<String>,
    /// WHATWG serialization of the last hop.
    pub final_url: String,
    /// The body cap truncated the body.
    pub truncated: bool,
    /// Body chunks read, each one a crossing from the runtime's stream into wasm (the edge gate
    /// weighs the streaming cost per chunk, design 5.1 and M1).
    pub chunks: usize,
}

/// Why a fetch failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FetchError {
    /// `UnsafeURLError`: the hop was never sent.
    Unsafe(String),
    /// Any other failure (status, content type, size, redirects, network).
    Failed(String),
}

// ---------------------------------------------------------------------------------------------
// Cookies (between hops of one fetch)
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
struct Cookie {
    name: String,
    value: String,
    domain: String,
    host_only: bool,
    path: String,
    secure: bool,
}

/// A cookie jar for one fetch: host-only or Domain match, Path prefix, `Secure` on https only,
/// `Max-Age ≤ 0` or a past `Expires` deletes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CookieJar {
    cookies: Vec<Cookie>,
}

fn default_path(url: &url::Url) -> String {
    let path = url.path();
    match path.rfind('/') {
        Some(0) | None => "/".to_string(),
        Some(i) => path.get(..i).unwrap_or("/").to_string(),
    }
}

fn domain_matches(host: &str, domain: &str) -> bool {
    host == domain
        || (host.len() > domain.len()
            && host.ends_with(domain)
            && host.as_bytes().get(host.len() - domain.len() - 1) == Some(&b'.'))
}

fn path_matches(request_path: &str, cookie_path: &str) -> bool {
    request_path == cookie_path
        || (request_path.starts_with(cookie_path)
            && (cookie_path.ends_with('/')
                || request_path.as_bytes().get(cookie_path.len()) == Some(&b'/')))
}

impl CookieJar {
    pub fn new() -> Self {
        CookieJar::default()
    }

    /// Stores the `Set-Cookie` headers of a response to `url`.
    pub fn store(&mut self, url: &url::Url, headers: &[String], now_ms: u64) {
        let host = url.host_str().unwrap_or("").to_ascii_lowercase();
        if host.is_empty() {
            return;
        }
        for header in headers {
            self.store_one(&host, url, header, now_ms);
        }
    }

    fn store_one(&mut self, host: &str, url: &url::Url, header: &str, now_ms: u64) {
        let mut parts = header.split(';');
        let Some((name, value)) = parts.next().and_then(|nv| nv.split_once('=')) else {
            return;
        };
        let name = name.trim();
        if name.is_empty() {
            return;
        }
        let mut cookie = Cookie {
            name: name.to_string(),
            value: value.trim().to_string(),
            domain: host.to_string(),
            host_only: true,
            path: default_path(url),
            secure: false,
        };
        let mut expired = false;
        let mut max_age_seen = false;
        for attr in parts {
            let (k, v) = attr.split_once('=').unwrap_or((attr, ""));
            let k = k.trim().to_ascii_lowercase();
            let v = v.trim();
            match k.as_str() {
                "domain" => {
                    let d = v.trim_start_matches('.').to_ascii_lowercase();
                    if !d.is_empty() {
                        if !domain_matches(host, &d) {
                            return; // a cookie for another site is rejected
                        }
                        cookie.domain = d;
                        cookie.host_only = false;
                    }
                }
                "path" => {
                    if v.starts_with('/') {
                        cookie.path = v.to_string();
                    }
                }
                "secure" => cookie.secure = true,
                "max-age" => {
                    if let Ok(n) = v.parse::<i64>() {
                        max_age_seen = true;
                        expired = n <= 0;
                    }
                }
                "expires" if !max_age_seen => {
                    if let Some(t) = httpdate::parse(v) {
                        expired = t * 1000 <= i64::try_from(now_ms).unwrap_or(i64::MAX);
                    }
                }
                _ => {}
            }
        }
        self.cookies.retain(|c| {
            !(c.name == cookie.name && c.domain == cookie.domain && c.path == cookie.path)
        });
        if !expired {
            self.cookies.push(cookie);
        }
    }

    /// The `Cookie` header for a request to `url`, longer paths first.
    pub fn header_for(&self, url: &url::Url) -> Option<String> {
        let host = url.host_str().unwrap_or("").to_ascii_lowercase();
        let https = url.scheme() == "https";
        let path = url.path();
        let mut matching: Vec<&Cookie> = self
            .cookies
            .iter()
            .filter(|c| {
                (if c.host_only {
                    c.domain == host
                } else {
                    domain_matches(&host, &c.domain)
                }) && path_matches(path, &c.path)
                    && (!c.secure || https)
            })
            .collect();
        if matching.is_empty() {
            return None;
        }
        matching.sort_by_key(|c| std::cmp::Reverse(c.path.len()));
        Some(
            matching
                .iter()
                .map(|c| format!("{}={}", c.name, c.value))
                .collect::<Vec<_>>()
                .join("; "),
        )
    }
}

// ---------------------------------------------------------------------------------------------
// The algorithm
// ---------------------------------------------------------------------------------------------

/// `Response.is_redirect`: 301, 302, 303, 307 or 308 with a `Location`.
fn redirect_location(head: &PageHead) -> Option<&str> {
    if matches!(head.status, 301 | 302 | 303 | 307 | 308) {
        head.location.as_deref()
    } else {
        None
    }
}

/// httpx's `raise_for_status` message.
pub fn status_error(head: &PageHead, url: &str) -> String {
    let reason = if head.status_text.is_empty() {
        crate::discord_http::reason_phrase(head.status).to_string()
    } else {
        head.status_text.clone()
    };
    let error_type = match head.status / 100 {
        1 => "Informational response",
        3 => "Redirect response",
        4 => "Client error",
        5 => "Server error",
        _ => "Invalid status code",
    };
    let mut out = format!("{error_type} '{} {reason}' for url '{url}'\n", head.status);
    if let Some(location) = head
        .location
        .as_deref()
        .filter(|_| (300..400).contains(&head.status))
    {
        out.push_str(&format!("Redirect location: '{location}'\n"));
    }
    out.push_str(&format!(
        "For more information check: https://developer.mozilla.org/en-US/docs/Web/HTTP/Status/{}",
        head.status
    ));
    out
}

async fn download<C, T, L>(
    client: &C,
    timer: &T,
    log: &L,
    url: &str,
    settings: &FetchSettings,
) -> Result<FetchedPage, FetchError>
where
    C: PageClient,
    T: Timer,
    L: Logger,
{
    let mut current = url::Url::parse(pystr::strip(url))
        .map_err(|e| FetchError::Failed(format!("Invalid URL '{url}': {e}")))?;
    let mut jar = CookieJar::new();
    for _ in 0..=MAX_REDIRECTS {
        ssrf::check_url(&current).map_err(|r| FetchError::Unsafe(r.to_string()))?;
        let request = PageRequest {
            url: current.as_str().to_string(),
            user_agent: USER_AGENT,
            cookie: jar.header_for(&current),
            identity_encoding: settings.accept_encoding == AcceptEncoding::Identity,
        };
        let (head, mut body) = client
            .get(&request)
            .await
            .map_err(|e| FetchError::Failed(e.message))?;
        jar.store(&current, &head.set_cookie, timer.now_ms());
        if let Some(location) = redirect_location(&head) {
            let next = current.join(location).map_err(|e| {
                FetchError::Failed(format!("Invalid redirect location '{location}': {e}"))
            })?;
            body.cancel();
            current = next;
            log.info(&format!("↪️ Redirected to {current}"));
            continue;
        }
        if !(200..300).contains(&head.status) {
            body.cancel();
            return Err(FetchError::Failed(status_error(&head, current.as_str())));
        }
        let media_type = charset::media_type(head.content_type.as_deref());
        if !ALLOWED_PAGE_CONTENT_TYPES.contains(&media_type.as_str()) {
            body.cancel();
            let shown = if media_type.is_empty() {
                "missing"
            } else {
                media_type.as_str()
            };
            return Err(FetchError::Failed(format!(
                "unsupported content type '{shown}'"
            )));
        }
        let declared = head
            .content_length
            .as_deref()
            .filter(|v| !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()));
        let declared_len = declared.map(|v| v.parse::<u128>().unwrap_or(u128::MAX));
        if settings.accept_encoding == AcceptEncoding::Default {
            if let (Some(text), Some(n)) = (declared, declared_len) {
                if n > settings.declared_max as u128 {
                    body.cancel();
                    return Err(FetchError::Failed(format!(
                        "page is {text} bytes (limit {})",
                        settings.declared_max
                    )));
                }
            }
        }
        let cap = settings.max_bytes;
        let capacity = declared_len
            .map(|n| usize::try_from(n).unwrap_or(usize::MAX))
            .unwrap_or(INITIAL_BODY_CAPACITY)
            .min(cap);
        let mut buf: Vec<u8> = Vec::with_capacity(capacity);
        let mut truncated = false;
        let mut chunks = 0usize;
        loop {
            let chunk = body
                .next_chunk()
                .await
                .map_err(|e| FetchError::Failed(e.message))?;
            let Some(chunk) = chunk else { break };
            chunks += 1;
            if buf.is_empty() && chunk.len() >= buf.capacity() {
                buf = chunk;
            } else {
                buf.extend_from_slice(&chunk);
            }
            if buf.len() >= cap {
                buf.truncate(cap);
                truncated = true;
                log.info(&format!("✂️ Stopped reading {url} at {cap} bytes"));
                body.cancel();
                break;
            }
        }
        let charset = head
            .content_type
            .as_deref()
            .and_then(charset::content_type_charset);
        return Ok(FetchedPage {
            body: buf,
            media_type,
            charset,
            final_url: current.to_string(),
            truncated,
            chunks,
        });
    }
    Err(FetchError::Failed(format!(
        "more than {MAX_REDIRECTS} redirects"
    )))
}

/// `fetch_page_text`'s download part: `None` on any failure, with the spec §7.8 log line.
pub async fn fetch_page<C, T, L>(
    client: &C,
    timer: &T,
    log: &L,
    url: &str,
    settings: &FetchSettings,
) -> Option<FetchedPage>
where
    C: PageClient,
    T: Timer,
    L: Logger,
{
    log.info(&format!("🕸️ Fetching page: {url}"));
    let timeout_ms = crate::config::Config::seconds_to_ms(settings.timeout_s);
    let work = download(client, timer, log, url, settings);
    let deadline = timer.sleep(timeout_ms);
    pin_mut!(work);
    pin_mut!(deadline);
    let result = match select(work, deadline).await {
        Either::Left((result, _)) => result,
        Either::Right(((), _)) => {
            client.abort();
            log.warn(&format!(
                "⚠️ Timed out fetching {url} after {}s",
                pystr::float_repr(settings.timeout_s)
            ));
            return None;
        }
    };
    match result {
        Ok(page) => Some(page),
        Err(FetchError::Unsafe(reason)) => {
            log.warn(&format!("🚫 Refused to fetch {url}: {reason}"));
            None
        }
        Err(FetchError::Failed(reason)) => {
            log.warn(&format!("⚠️ Failed to fetch {url}: {reason}"));
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn u(s: &str) -> url::Url {
        url::Url::parse(s).unwrap()
    }

    #[test]
    fn cookie_rules() {
        let mut jar = CookieJar::new();
        let a = u("https://a.example.com/login/step");
        jar.store(
            &a,
            &[
                "sid=abc; Path=/; HttpOnly".into(),
                "pref=1".into(),
                "wide=w; Domain=.example.com; Secure; Path=/".into(),
                "evil=x; Domain=other.com".into(),
                "gone=1; Max-Age=0".into(),
                "old=1; Expires=Sun, 06 Nov 1994 08:49:37 GMT".into(),
            ],
            1_000_000_000_000,
        );
        assert_eq!(
            jar.header_for(&u("https://a.example.com/login/next"))
                .as_deref(),
            Some("pref=1; sid=abc; wide=w")
        );
        assert_eq!(
            jar.header_for(&u("https://b.example.com/")).as_deref(),
            Some("wide=w")
        );
        assert_eq!(jar.header_for(&u("http://b.example.com/")), None);
        assert_eq!(
            jar.header_for(&u("https://a.example.com/other")).as_deref(),
            Some("sid=abc; wide=w")
        );
        // Max-Age ≤ 0 deletes an existing cookie.
        jar.store(&a, &["sid=; Max-Age=0; Path=/".into()], 0);
        assert_eq!(
            jar.header_for(&u("https://a.example.com/other")).as_deref(),
            Some("wide=w")
        );
    }

    #[test]
    fn httpx_status_message() {
        let head = PageHead {
            status: 404,
            ..PageHead::default()
        };
        assert_eq!(
            status_error(&head, "https://x.com/a"),
            "Client error '404 Not Found' for url 'https://x.com/a'\nFor more information check: https://developer.mozilla.org/en-US/docs/Web/HTTP/Status/404"
        );
    }
}
