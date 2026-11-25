//! Page fetching (design 5.1, spec §7) over the fake `PageClient` and the virtual clock:
//! SCR-01..12, 14, 16, 20..23, the SSRF literal checks on every hop, cookies between hops, the
//! Content-Length rule in both encodings (Q14), and the body read in one piece through
//! `PageBody::read` (the cap, cancellation, errors and aborts mid-body).

mod common;

use common::world::*;
use la_commu_core::config::AcceptEncoding;
use la_commu_core::extract::{self, Extracted, Limits, PageInput};
use la_commu_core::fetch::{fetch_page, FetchSettings, FetchedPage};
use la_commu_core::io::{Level, PageHead, TransportError};

fn settings(max: usize) -> FetchSettings {
    FetchSettings {
        timeout_s: 30.0,
        max_bytes: max,
        declared_max: max,
        accept_encoding: AcceptEncoding::Default,
    }
}

fn fetch_with(w: &World, url: &str, s: FetchSettings) -> Option<FetchedPage> {
    run(&w.clock, fetch_page(&w.pages, &w.clock, &w.logs, url, &s))
}

fn fetch(w: &World, url: &str) -> Option<FetchedPage> {
    fetch_with(w, url, settings(3_000_000))
}

fn extracted(w: &World, url: &str) -> Option<Extracted> {
    let page = fetch(w, url)?;
    Some(extract::extract(
        &PageInput {
            body: &page.body,
            media_type: &page.media_type,
            charset: page.charset.as_deref(),
            final_url: &page.final_url,
            source_url: url,
        },
        &Limits::DEFAULT,
    ))
}

fn head(status: u16, content_type: Option<&str>) -> PageHead {
    PageHead {
        status,
        content_type: content_type.map(str::to_string),
        ..PageHead::default()
    }
}

/// An HTML page served in chunks of `size` bytes.
fn chunked(body: &[u8], size: usize) -> FakePage {
    FakePage {
        chunks: body.chunks(size).map(<[u8]>::to_vec).collect(),
        ..page("text/html", b"")
    }
}

#[test]
fn strips_scripts_and_page_chrome() {
    // SCR-01.
    let w = World::new();
    w.serve_html(
        "https://studio.example.com/job",
        "<html><head><style>.x{}</style><script>var a=1;</script></head><body>\
         <header>Site header</header><nav>Menu</nav><noscript>Enable JS</noscript>\
         <main><article><header><h1>Producer</h1></header><p>Remote role</p></article></main>\
         <footer>Copyright</footer></body></html>",
    );
    let e = extracted(&w, "https://studio.example.com/job").unwrap();
    assert_eq!(e.text, "Producer\nRemote role");
    assert!(w
        .logs
        .contains("🕸️ Fetching page: https://studio.example.com/job"));
}

#[test]
fn refuses_non_public_literals() {
    // SCR-02 (the portable cases), m3 own hostnames: refused, no request sent.
    let w = World::new();
    for (url, reason) in [
        (
            "http://127.0.0.1/x",
            "host '127.0.0.1' resolves to non-public address 127.0.0.1",
        ),
        ("http://localhost/x", "host 'localhost' is not allowed"),
        (
            "http://app.localhost./x",
            "host 'app.localhost.' is not allowed",
        ),
        (
            "http://10.0.0.5/x",
            "host '10.0.0.5' resolves to non-public address 10.0.0.5",
        ),
        (
            "http://192.168.1.10/x",
            "host '192.168.1.10' resolves to non-public address 192.168.1.10",
        ),
        (
            "http://169.254.169.254/latest",
            "host '169.254.169.254' resolves to non-public address 169.254.169.254",
        ),
        (
            "http://[::1]/x",
            "host '[::1]' resolves to non-public address ::1",
        ),
        (
            "http://[fe80::1]/x",
            "host '[fe80::1]' resolves to non-public address fe80::1",
        ),
        (
            "http://2130706433/x",
            "host '127.0.0.1' resolves to non-public address 127.0.0.1",
        ),
        (
            "http://0x7f000001/x",
            "host '127.0.0.1' resolves to non-public address 127.0.0.1",
        ),
        (
            "http://[::ffff:127.0.0.1]/x",
            "host '[::ffff:7f00:1]' resolves to non-public address 127.0.0.1",
        ),
        ("https://zqsdev.com/x", "host 'zqsdev.com' is not allowed"),
        (
            "https://api.zqsdev.com/x",
            "host 'api.zqsdev.com' is not allowed",
        ),
        (
            "https://girls.aleqsd.workers.dev/x",
            "host 'girls.aleqsd.workers.dev' is not allowed",
        ),
    ] {
        assert!(fetch(&w, url).is_none(), "{url}");
        assert!(
            w.logs
                .contains(&format!("🚫 Refused to fetch {url}: {reason}")),
            "{url}: {:?}",
            w.logs.lines()
        );
    }
    assert!(w.pages.urls().is_empty());
}

#[test]
fn refuses_other_schemes() {
    // SCR-03.
    let w = World::new();
    for (url, scheme) in [
        ("ftp://example.com/x", "ftp"),
        ("file:///etc/passwd", "file"),
        ("gopher://example.com/", "gopher"),
    ] {
        assert!(fetch(&w, url).is_none());
        assert!(w.logs.contains(&format!(
            "🚫 Refused to fetch {url}: scheme '{scheme}' is not allowed"
        )));
    }
    assert!(w.pages.urls().is_empty());
}

#[test]
fn redirect_to_private_literal_refused_per_hop() {
    // SCR-04 (and the per-hop replacement of SCR-15/17/18): only the first request is sent.
    let w = World::new();
    w.pages.serve(
        "https://jobs.example.com/a",
        redirect(302, "http://127.0.0.1:27865/admin"),
    );
    assert!(fetch(&w, "https://jobs.example.com/a").is_none());
    assert_eq!(w.pages.urls(), ["https://jobs.example.com/a"]);
    assert!(w.logs.contains("🚫 Refused to fetch https://jobs.example.com/a: host '127.0.0.1' resolves to non-public address 127.0.0.1"));
}

#[test]
fn relative_redirect_is_followed_and_validated() {
    // SCR-05: 301 relative, 302 to another host, 200; exact request URLs.
    let w = World::new();
    w.pages
        .serve("https://jobs.example.com/start", redirect(301, "/careers"));
    w.pages.serve(
        "https://jobs.example.com/careers",
        redirect(302, "https://careers.example.org/level"),
    );
    w.serve_html("https://careers.example.org/level", "<p>Level Designer</p>");
    let e = extracted(&w, "https://jobs.example.com/start").unwrap();
    assert_eq!(e.text, "Level Designer");
    assert_eq!(
        w.pages.urls(),
        [
            "https://jobs.example.com/start",
            "https://jobs.example.com/careers",
            "https://careers.example.org/level"
        ]
    );
    assert!(w
        .logs
        .contains("↪️ Redirected to https://jobs.example.com/careers"));
    assert!(w
        .logs
        .contains("↪️ Redirected to https://careers.example.org/level"));
}

#[test]
fn too_many_redirects() {
    // SCR-06: exactly 6 requests.
    let w = World::new();
    w.pages
        .serve("https://loop.example.com/", redirect(302, "/"));
    assert!(fetch(&w, "https://loop.example.com/").is_none());
    assert_eq!(w.pages.urls().len(), 6);
    assert!(w
        .logs
        .contains("⚠️ Failed to fetch https://loop.example.com/: more than 5 redirects"));
}

#[test]
fn non_html_content_is_rejected() {
    // SCR-07.
    for (ct, shown) in [
        (Some("application/pdf"), "application/pdf"),
        (Some("image/png"), "image/png"),
        (Some("application/json; charset=utf-8"), "application/json"),
        (None, "missing"),
    ] {
        let w = World::new();
        w.pages.serve(
            "https://e.com/x",
            FakePage {
                head: head(200, ct),
                chunks: vec![b"x".to_vec()],
                ..FakePage::default()
            },
        );
        assert!(fetch(&w, "https://e.com/x").is_none());
        assert!(w.logs.contains(&format!(
            "⚠️ Failed to fetch https://e.com/x: unsupported content type '{shown}'"
        )));
    }
}

#[test]
fn text_plain_and_xhtml_are_accepted() {
    // SCR-08.
    let w = World::new();
    w.pages.serve(
        "https://e.com/t",
        page("text/plain", "  Gameplay Programmer \n\n Lyon ".as_bytes()),
    );
    let e = extracted(&w, "https://e.com/t").unwrap();
    assert_eq!(e.text, "Gameplay Programmer\nLyon");
    assert!(e.links.is_empty());
    w.pages.serve(
        "https://e.com/x",
        page(
            "Application/XHTML+XML; charset=UTF-8",
            b"<html><body><p>Tech Artist</p></body></html>",
        ),
    );
    assert_eq!(
        extracted(&w, "https://e.com/x").unwrap().text,
        "Tech Artist"
    );
}

#[test]
fn declared_content_length_over_limit_is_rejected_without_reading() {
    // SCR-09; Q14: in identity mode the page is truncated instead.
    let w = World::new();
    let mut p = html("<p>big</p>");
    p.head.content_length = Some("5000000".into());
    w.pages.serve("https://e.com/big", p);
    assert!(fetch_with(&w, "https://e.com/big", settings(10_000)).is_none());
    assert_eq!(w.pages.chunks_pulled.get(), 0);
    // The body is never read: its stream is cancelled at once.
    assert!(w.pages.body_reads.borrow().is_empty());
    assert_eq!(w.pages.cancelled.get(), 1);
    assert!(w
        .logs
        .contains("⚠️ Failed to fetch https://e.com/big: page is 5000000 bytes (limit 10000)"));
    let mut s = settings(10_000);
    s.accept_encoding = AcceptEncoding::Identity;
    let page = fetch_with(&w, "https://e.com/big", s).unwrap();
    assert_eq!(page.body, b"<p>big</p>");
    assert!(w.pages.requests.borrow().last().unwrap().identity_encoding);
    // The declared length sizes the reader's first buffer, within the cap.
    assert_eq!(
        *w.pages.body_reads.borrow(),
        [BodyRead {
            limit: 10_000,
            size_hint: 10_000
        }]
    );
    // A non-numeric Content-Length is ignored.
    let mut p = html("<p>ok</p>");
    p.head.content_length = Some("12, 12".into());
    w.pages.serve("https://e.com/odd", p);
    assert!(fetch_with(&w, "https://e.com/odd", settings(5)).is_some());
}

#[test]
fn reading_stops_at_max_bytes() {
    // SCR-10: an endless body is cut at the cap and still used.
    let w = World::new();
    w.pages.serve(
        "https://e.com/endless",
        FakePage {
            head: head(200, Some("text/html")),
            endless: Some(b"<p>a</p>".repeat(125)),
            ..FakePage::default()
        },
    );
    let page = fetch_with(&w, "https://e.com/endless", settings(5000)).unwrap();
    assert_eq!(page.body.len(), 5000);
    assert!(page.truncated);
    assert!(w.pages.chunks_pulled.get() <= 6);
    // Every read of the stream is counted (the edge gate's `chunks`, design 5.1).
    assert_eq!(page.chunks, 5);
    assert_eq!(page.chunks, w.pages.chunks_pulled.get());
    // One read, limited to the cap; the rest of the endless body is cancelled unread.
    assert_eq!(
        *w.pages.body_reads.borrow(),
        [BodyRead {
            limit: 5000,
            size_hint: 5000
        }]
    );
    assert_eq!(w.pages.cancelled.get(), 1);
    assert!(w
        .logs
        .contains("✂️ Stopped reading https://e.com/endless at 5000 bytes"));
}

#[test]
fn the_body_is_read_in_one_piece_up_to_the_cap() {
    // SCR-10 at the boundary. The read stops at the cap, where Python stops (spec §7.4: once
    // the bytes read reach the cap), so a body of exactly the cap is cut and logged too, and a
    // longer one is never read past it.
    let cap = 5_000;
    for (len, truncated) in [(cap - 1, false), (cap, true), (cap + 1, true)] {
        let w = World::new();
        let body: Vec<u8> = b"<p>abcdefghijklm</p>"
            .iter()
            .copied()
            .cycle()
            .take(len)
            .collect();
        w.pages.serve("https://e.com/p", chunked(&body, 1_000));
        let page = fetch_with(&w, "https://e.com/p", settings(cap)).unwrap();
        assert_eq!(page.truncated, truncated, "{len}");
        assert_eq!(page.body, body[..len.min(cap)], "{len}");
        assert_eq!(
            *w.pages.body_reads.borrow(),
            [BodyRead {
                limit: cap,
                size_hint: cap
            }],
            "{len}"
        );
        // Five chunks of 1,000 bytes reach the cap; the read made one read per chunk.
        assert_eq!((page.chunks, w.pages.chunks_pulled.get()), (5, 5), "{len}");
        assert_eq!(
            w.logs.contains(&format!(
                "✂️ Stopped reading https://e.com/p at {cap} bytes"
            )),
            truncated,
            "{len}"
        );
        // Reaching the cap cancels the rest of the stream; a shorter body just ends.
        assert_eq!(w.pages.cancelled.get(), usize::from(truncated), "{len}");
    }
}

#[test]
fn a_cap_of_zero_cuts_only_a_non_empty_body() {
    // MAX_SCRAPE_BYTES=0: Python cuts (and logs) once a chunk arrives, and an empty body is not
    // cut. Reading one byte tells the two apart.
    let w = World::new();
    w.serve_html("https://e.com/x", "<p>x</p>");
    let fetched = fetch_with(&w, "https://e.com/x", settings(0)).unwrap();
    assert!(fetched.body.is_empty() && fetched.truncated);
    assert!(w
        .logs
        .contains("✂️ Stopped reading https://e.com/x at 0 bytes"));
    assert_eq!(
        *w.pages.body_reads.borrow(),
        [BodyRead {
            limit: 1,
            size_hint: 0
        }]
    );
    let w = World::new();
    w.pages.serve(
        "https://e.com/empty",
        FakePage {
            head: head(200, Some("text/html")),
            ..FakePage::default()
        },
    );
    let fetched = fetch_with(&w, "https://e.com/empty", settings(0)).unwrap();
    assert!(fetched.body.is_empty() && !fetched.truncated);
    assert_eq!(fetched.chunks, 0);
    assert!(!w.logs.contains("✂️"));
}

#[test]
fn an_error_mid_body_fails_the_fetch() {
    // The connection is lost after five chunks: the bytes read so far are not used (httpx
    // raises as well), and the transport's message is logged.
    let w = World::new();
    w.pages.serve(
        "https://e.com/cut",
        FakePage {
            fail: Some(TransportError::connection(
                "Error: Network connection lost.",
            )),
            ..chunked(&b"<p>Level designer</p>".repeat(100), 500)
        },
    );
    assert!(fetch(&w, "https://e.com/cut").is_none());
    assert_eq!(w.pages.chunks_pulled.get(), 5);
    assert_eq!(
        w.logs.at(Level::Warning),
        ["⚠️ Failed to fetch https://e.com/cut: Error: Network connection lost."]
    );
    assert!(!w.logs.contains("✂️"));
}

#[test]
fn a_body_cut_short_by_an_abort_is_an_error() {
    // The port trusts a short body only when the fetch was not aborted. When it was, the read
    // fails and core fails the fetch with the port's message instead of using a partial page.
    let w = World::new();
    w.pages.serve(
        "https://e.com/abort",
        FakePage {
            fail: Some(TransportError::aborted("the download was aborted")),
            ..chunked(b"<p>Partial</p>", 4)
        },
    );
    assert!(fetch(&w, "https://e.com/abort").is_none());
    assert_eq!(
        w.logs.at(Level::Warning),
        ["⚠️ Failed to fetch https://e.com/abort: the download was aborted"]
    );
}

#[test]
fn the_deadline_aborts_a_read_in_progress() {
    // The total deadline fires while the body is being read (two of four chunks arrived): the
    // fetch is aborted, the read is dropped, and only the timeout is logged.
    let w = World::new();
    w.pages.serve(
        "https://e.com/slow",
        FakePage {
            chunk_delay_ms: 400,
            ..chunked(&b"<p>x</p>".repeat(4), 8)
        },
    );
    let mut s = settings(3_000_000);
    s.timeout_s = 1.0;
    assert!(fetch_with(&w, "https://e.com/slow", s).is_none());
    assert_eq!(w.pages.body_reads.borrow().len(), 1);
    assert_eq!(w.pages.chunks_pulled.get(), 2);
    assert!(w.pages.aborted.get());
    assert_eq!(
        w.logs.at(Level::Warning),
        ["⚠️ Timed out fetching https://e.com/slow after 1.0s"]
    );
    assert!(!w.logs.contains("✂️"));
}

#[test]
fn the_size_hint_is_the_declared_length() {
    // The reader's first buffer: the Content-Length when declared, else 256 KB, within the cap.
    let w = World::new();
    let mut sized = html("<p>Sized</p>");
    sized.head.content_length = Some("12".into());
    w.pages.serve("https://e.com/sized", sized);
    w.serve_html("https://e.com/plain", "<p>Plain</p>");
    assert!(fetch(&w, "https://e.com/sized").is_some());
    assert!(fetch(&w, "https://e.com/plain").is_some());
    assert!(fetch_with(&w, "https://e.com/plain", settings(1_000)).is_some());
    assert_eq!(
        *w.pages.body_reads.borrow(),
        [
            BodyRead {
                limit: 3_000_000,
                size_hint: 12
            },
            BodyRead {
                limit: 3_000_000,
                size_hint: 256 * 1024
            },
            BodyRead {
                limit: 1_000,
                size_hint: 1_000
            },
        ]
    );
}

#[test]
fn bodies_left_unread_are_cancelled() {
    // A redirect's body and a refused status or media type are never read: each stream is
    // cancelled at once (a body over its declared limit too, above).
    let w = World::new();
    w.pages.serve("https://e.com/r", redirect(302, "/ok"));
    w.serve_html("https://e.com/ok", "<p>ok</p>");
    w.pages.serve(
        "https://e.com/404",
        FakePage {
            head: head(404, Some("text/html")),
            ..FakePage::default()
        },
    );
    w.pages
        .serve("https://e.com/pdf", page("application/pdf", b"%PDF-1.7"));
    assert!(fetch(&w, "https://e.com/r").is_some());
    assert!(fetch(&w, "https://e.com/404").is_none());
    assert!(fetch(&w, "https://e.com/pdf").is_none());
    assert_eq!(w.pages.cancelled.get(), 3);
    // Only the page at the end of the redirect was read.
    assert_eq!(w.pages.body_reads.borrow().len(), 1);
    assert_eq!(w.pages.chunks_pulled.get(), 1);
}

#[test]
fn whole_fetch_is_bounded_by_timeout() {
    // SCR-11: a trickling body with a 0.2 s total deadline; the request is aborted.
    let w = World::new();
    w.pages.serve(
        "https://e.com/slow",
        FakePage {
            head: head(200, Some("text/html")),
            endless: Some(b"<p>x</p>".to_vec()),
            chunk_delay_ms: 50,
            ..FakePage::default()
        },
    );
    let mut s = settings(3_000_000);
    s.timeout_s = 0.2;
    let started = w.clock.now();
    assert!(fetch_with(&w, "https://e.com/slow", s).is_none());
    assert!(w.clock.now() - started <= 2_000);
    assert!(w.pages.aborted.get());
    assert!(w
        .logs
        .at(Level::Warning)
        .contains(&"⚠️ Timed out fetching https://e.com/slow after 0.2s".to_string()));
    let mut s = settings(3_000_000);
    s.timeout_s = 30.0;
    w.pages.serve(
        "https://e.com/never",
        FakePage {
            head: head(200, Some("text/html")),
            endless: Some(b"x".to_vec()),
            chunk_delay_ms: 1_000,
            ..FakePage::default()
        },
    );
    assert!(fetch_with(&w, "https://e.com/never", s).is_none());
    assert!(w
        .logs
        .contains("⚠️ Timed out fetching https://e.com/never after 30.0s"));
}

#[test]
fn charset_from_headers_is_used() {
    // SCR-12, Q15: the header charset wins; a <meta> is ignored.
    let w = World::new();
    w.pages.serve(
        "https://e.com/fr",
        page(
            "text/html; charset=iso-8859-1",
            b"<meta charset=\"utf-8\"><p>Concepteur de niveaux, Montr\xe9al</p>",
        ),
    );
    assert_eq!(
        extracted(&w, "https://e.com/fr").unwrap().text,
        "Concepteur de niveaux, Montréal"
    );
    w.pages.serve(
        "https://e.com/meta",
        page(
            "text/html",
            "<meta charset=\"iso-8859-1\"><p>Montréal</p>".as_bytes(),
        ),
    );
    assert_eq!(
        extracted(&w, "https://e.com/meta").unwrap().text,
        "Montréal"
    );
}

#[test]
fn unusable_charset_falls_back_to_utf8() {
    // SCR-14.
    let w = World::new();
    w.pages.serve(
        "https://e.com/idna",
        page(
            "text/html; charset=idna",
            "<p>Développeur gameplay</p>".as_bytes(),
        ),
    );
    assert_eq!(
        extracted(&w, "https://e.com/idna").unwrap().text,
        "Développeur gameplay"
    );
    w.pages.serve(
        "https://e.com/unknown",
        page("text/html; charset=x-nope", "<p>Développeur</p>".as_bytes()),
    );
    assert_eq!(
        extracted(&w, "https://e.com/unknown").unwrap().text,
        "Développeur"
    );
}

#[test]
fn public_ipv6_literal_is_accepted() {
    // SCR-16 (literal form).
    let w = World::new();
    w.serve_html(
        "https://[2001:4860:4860::8888]/jobs",
        "<p>Sound Designer</p>",
    );
    assert_eq!(
        extracted(&w, "https://[2001:4860:4860::8888]/jobs")
            .unwrap()
            .text,
        "Sound Designer"
    );
}

#[test]
fn page_links_are_resolved_against_the_final_url() {
    // SCR-20, Q25, 8.4.13: links use the post-redirect URL (WHATWG serialization).
    let w = World::new();
    w.pages.serve(
        "https://studio.example.com/careers",
        redirect(301, "/en/careers/"),
    );
    w.serve_html(
        "https://studio.example.com/en/careers/",
        "<nav><a href=\"/home\">Home</a></nav>\
         <a href=\"https://jobs.lever.co/studio/123\">Lever</a>\
         <a href=\"456#apply\">Relative</a>\
         <a href=\"https://boards.greenhouse.io/studio/jobs/789\">GH</a>\
         <a href=\"https://jobs.lever.co/studio/123\">Again</a>\
         <a href=\"mailto:jobs@studio.example.com\">Mail</a><a>no href</a>",
    );
    let page = fetch(&w, "https://studio.example.com/careers").unwrap();
    assert_eq!(page.final_url, "https://studio.example.com/en/careers/");
    let e = extracted(&w, "https://studio.example.com/careers").unwrap();
    assert_eq!(
        e.links,
        [
            "https://jobs.lever.co/studio/123",
            "https://studio.example.com/en/careers/456",
            "https://boards.greenhouse.io/studio/jobs/789"
        ]
    );
    let w = World::new();
    w.serve_html("https://example.com/a%20b", "<p>x</p>");
    assert_eq!(
        fetch(&w, "HTTPS://Example.COM/a b").unwrap().final_url,
        "https://example.com/a%20b"
    );
}

#[test]
fn page_links_keep_the_text_of_their_first_named_anchor() {
    // SCR-21.
    let w = World::new();
    let long = "T".repeat(100);
    w.serve_html(
        "https://studio.example.com/jobs",
        &format!(
            "<p>Jobs</p><a href=\"https://x.com/follow\"></a><a href=\"https://x.com/follow\">Follow us</a>\
             <a href=\"/jobs/1\">  Senior \n Game   Designer </a>\
             <a href=\"/jobs/2\" title=\"Level Designer\"></a>\
             <a href=\"/jobs/3\" aria-label=\"Narrative Designer\"> </a>\
             <a href=\"/jobs/4\" title=\"{long}\"></a><a href=\"/jobs/5\"></a>"
        ),
    );
    let e = extracted(&w, "https://studio.example.com/jobs").unwrap();
    assert_eq!(e.label("https://x.com/follow"), Some("Follow us"));
    assert_eq!(
        e.label("https://studio.example.com/jobs/1"),
        Some("Senior Game Designer")
    );
    assert_eq!(
        e.label("https://studio.example.com/jobs/2"),
        Some("Level Designer")
    );
    assert_eq!(
        e.label("https://studio.example.com/jobs/3"),
        Some("Narrative Designer")
    );
    assert_eq!(
        e.label("https://studio.example.com/jobs/4")
            .map(|l| l.chars().count()),
        Some(80)
    );
    assert_eq!(e.label("https://studio.example.com/jobs/5"), None);
    assert!(e
        .links
        .contains(&"https://studio.example.com/jobs/5".to_string()));
}

#[test]
fn linkedin_related_posts_are_dropped() {
    // SCR-22 on www and fr; SCR-23 kept elsewhere.
    let body = "<article><p>Our post: hiring a level designer</p><a href=\"https://lnkd.in/level-designer\">Apply</a>\
                <div class=\"comments\">A comment</div></article>\
                <section class=\"feed related-posts\"><p>Squanch</p><h2>More Relevant Posts</h2>\
                <a href=\"https://www.linkedin.com/posts/other\">Other</a></section>";
    for host in ["www.linkedin.com", "fr.linkedin.com"] {
        let w = World::new();
        let url = format!("https://{host}/posts/studio_hiring");
        w.serve_html(&url, body);
        let e = extracted(&w, &url).unwrap();
        assert!(e.text.contains("Our post"));
        assert!(e.text.contains("A comment"));
        assert!(!e.text.contains("Squanch"));
        assert!(!e.text.contains("More Relevant Posts"));
        assert_eq!(e.links, ["https://lnkd.in/level-designer"]);
    }
    let w = World::new();
    w.serve_html("https://notlinkedin.com/p", body);
    assert!(extracted(&w, "https://notlinkedin.com/p")
        .unwrap()
        .text
        .contains("Squanch"));
}

#[test]
fn cookies_are_replayed_between_hops() {
    // spec §7.1 (probed): a Set-Cookie on a 302 is sent back on the next hop, only there.
    let w = World::new();
    let mut r = redirect(302, "/next");
    r.head.set_cookie = vec!["sid=abc; Path=/".into(), "gone=1; Max-Age=0".into()];
    w.pages.serve("https://e.com/start", r);
    w.serve_html("https://e.com/next", "<p>ok</p>");
    assert!(fetch(&w, "https://e.com/start").is_some());
    let requests = w.pages.requests.borrow();
    assert_eq!(requests[0].cookie, None);
    assert_eq!(requests[1].cookie.as_deref(), Some("sid=abc"));
    assert_eq!(
        requests[1].user_agent,
        "la-commu-discord-bot/1.0 (+https://github.com/la-commu)"
    );
    drop(requests);
    // Nothing persists between fetches.
    assert!(fetch(&w, "https://e.com/next").is_some());
    assert_eq!(w.pages.requests.borrow().last().unwrap().cookie, None);
}

#[test]
fn any_non_2xx_fails() {
    // `raise_for_status` parity, including 304 and 300.
    for (status, line) in [
        (
            404,
            "Client error '404 Not Found' for url 'https://e.com/x'",
        ),
        (
            500,
            "Server error '500 Internal Server Error' for url 'https://e.com/x'",
        ),
        (
            304,
            "Redirect response '304 Not Modified' for url 'https://e.com/x'",
        ),
        (
            300,
            "Redirect response '300 Multiple Choices' for url 'https://e.com/x'",
        ),
    ] {
        let w = World::new();
        w.pages.serve(
            "https://e.com/x",
            FakePage {
                head: head(status, Some("text/html")),
                ..FakePage::default()
            },
        );
        assert!(fetch(&w, "https://e.com/x").is_none());
        assert!(
            w.logs
                .contains(&format!("⚠️ Failed to fetch https://e.com/x: {line}")),
            "{status}"
        );
    }
    // A redirect status without Location is an error too.
    let w = World::new();
    w.pages.serve(
        "https://e.com/x",
        FakePage {
            head: head(302, Some("text/html")),
            ..FakePage::default()
        },
    );
    assert!(fetch(&w, "https://e.com/x").is_none());
    // Network errors are logged with their message.
    assert!(fetch(&w, "https://unrouted.example/x").is_none());
    assert!(w.logs.contains(
        "⚠️ Failed to fetch https://unrouted.example/x: no route to https://unrouted.example/x"
    ));
}
